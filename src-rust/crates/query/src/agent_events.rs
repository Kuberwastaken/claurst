//! Per-agent event bus and run lifecycle for sub-agents.
//!
//! Every sub-agent (sync, background, team member) runs through an
//! [`AgentRun`]: it registers the agent in the core
//! [`AgentRegistry`](claurst_core::agent_registry::AgentRegistry), hands the
//! agent's `run_query_loop` a real event sender and a per-agent cost tracker,
//! and marks the agent finished when the loop returns (or is dropped).
//!
//! A forwarder task turns the loop's [`QueryEvent`]s into registry progress
//! (current activity, turns, tool calls) and republishes them, tagged with the
//! agent id, on a process-wide broadcast bus ([`subscribe_agent_events`]).
//! Token usage needs no event: the loop adds it to the per-agent tracker,
//! which forwards it to the session tracker.

use crate::QueryEvent;
use claurst_api::streaming::ContentDelta;
use claurst_api::{AnthropicStreamEvent, ModelRegistry};
use claurst_core::agent_registry::{
    AgentActivity, AgentKind, AgentRegistry, AgentSpec, AgentStatus,
};
use claurst_core::cost::{CostTracker, ModelPricing};
use claurst_core::types::Role;
use once_cell::sync::Lazy;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;

/// Capacity of the agent event bus. A subscriber that falls further behind
/// sees `RecvError::Lagged` and should re-read the registry.
const BUS_CAPACITY: usize = 4096;

/// Longest result preview kept on a finished registry entry.
const RESULT_PREVIEW_CHARS: usize = 200;

/// One event from one agent.
#[derive(Debug, Clone)]
pub struct AgentEvent {
    pub agent_id: String,
    pub kind: AgentEventKind,
}

/// What happened.
#[derive(Debug, Clone)]
pub enum AgentEventKind {
    /// The agent was registered and its loop is about to start.
    Started {
        name: String,
        kind: AgentKind,
        parent_id: Option<String>,
        team_id: Option<String>,
        model: String,
    },
    /// An event from the agent's own query loop.
    Query(QueryEvent),
    /// The agent moved between non-terminal states (running / waiting).
    StatusChanged(AgentStatus),
    /// The agent ended. `result` is its full final text.
    Finished { status: AgentStatus, result: String },
}

static AGENT_EVENTS: Lazy<broadcast::Sender<AgentEvent>> =
    Lazy::new(|| broadcast::channel(BUS_CAPACITY).0);

/// Receive every agent's events from now on.
pub fn subscribe_agent_events() -> broadcast::Receiver<AgentEvent> {
    AGENT_EVENTS.subscribe()
}

/// Publish an event on the bus (dropped when nobody listens).
pub fn publish_agent_event(event: AgentEvent) {
    let _ = AGENT_EVENTS.send(event);
}

/// Build the per-agent cost tracker for an agent running `model`. It forwards
/// usage to `parent` (the session tracker). Pricing: subscription billing
/// (the session's, or a subscription provider) reports zero; otherwise the
/// model catalog, then the curated Claude/free prices, else unknown (zero),
/// matching how the session tracker is priced (issue #499).
pub fn agent_cost_tracker(
    parent: &Arc<CostTracker>,
    model: &str,
    model_registry: Option<&ModelRegistry>,
) -> Arc<CostTracker> {
    let tracker = CostTracker::child_of(parent.clone());
    let (provider, bare) = model.split_once('/').unwrap_or(("anthropic", model));
    let subscription =
        parent.is_subscription() || claurst_core::cost::is_subscription_provider(provider);
    tracker.set_subscription(subscription);
    if subscription {
        tracker.set_pricing(None);
    } else {
        let pricing = claurst_api::catalog_pricing(model_registry, provider, bare)
            .or_else(|| ModelPricing::for_model(bare));
        tracker.set_pricing(pricing);
    }
    tracker
}

/// Registry status for a finished loop.
pub fn status_for_outcome(outcome: &crate::QueryOutcome) -> AgentStatus {
    match outcome {
        crate::QueryOutcome::EndTurn { .. } | crate::QueryOutcome::MaxTokens { .. } => {
            AgentStatus::Done
        }
        crate::QueryOutcome::Cancelled => AgentStatus::Stopped,
        crate::QueryOutcome::Error(e) => AgentStatus::Failed(e.to_string()),
        crate::QueryOutcome::BudgetExceeded { .. } => {
            AgentStatus::Failed("budget exceeded".to_string())
        }
    }
}

/// Last non-empty line of `text`, capped at [`RESULT_PREVIEW_CHARS`].
fn result_preview(text: &str) -> Option<String> {
    let line = text.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
    let mut preview: String = line.chars().take(RESULT_PREVIEW_CHARS).collect();
    if line.chars().count() > RESULT_PREVIEW_CHARS {
        preview.push('…');
    }
    Some(preview)
}

/// Per-agent state the forwarder keeps between events.
#[derive(Debug, Default)]
pub struct ProgressState {
    /// Tools started and not finished yet, oldest first: (tool_id, name).
    running_tools: Vec<(String, String)>,
}

/// Apply one loop event to the agent's registry entry.
pub fn apply_query_event(
    registry: &AgentRegistry,
    agent_id: &str,
    event: &QueryEvent,
    state: &mut ProgressState,
) {
    match event {
        QueryEvent::Stream(AnthropicStreamEvent::MessageStart { .. }) => {
            registry.set_activity(agent_id, AgentActivity::Thinking);
        }
        QueryEvent::Stream(AnthropicStreamEvent::ContentBlockDelta { delta, .. }) => match delta {
            ContentDelta::TextDelta { .. } => {
                registry.set_activity(agent_id, AgentActivity::Responding);
            }
            ContentDelta::ThinkingDelta { .. } => {
                registry.set_activity(agent_id, AgentActivity::Thinking);
            }
            ContentDelta::InputJsonDelta { .. } | ContentDelta::SignatureDelta { .. } => {}
        },
        QueryEvent::ToolStart {
            tool_name, tool_id, ..
        } => {
            state.running_tools.push((tool_id.clone(), tool_name.clone()));
            let name = tool_name.clone();
            registry.update(agent_id, |e| {
                e.tool_calls += 1;
                e.activity = AgentActivity::Tool(name);
            });
        }
        QueryEvent::ToolEnd { tool_id, .. } => {
            if let Some(pos) = state.running_tools.iter().position(|(id, _)| id == tool_id) {
                state.running_tools.remove(pos);
            }
            let next = match state.running_tools.last() {
                Some((_, name)) => AgentActivity::Tool(name.clone()),
                None => AgentActivity::Thinking,
            };
            registry.set_activity(agent_id, next);
        }
        QueryEvent::MessageCommitted(message) if message.role == Role::Assistant => {
            registry.update(agent_id, |e| e.turns += 1);
        }
        QueryEvent::Retry {
            attempt,
            max_attempts,
            ..
        } => {
            registry.set_activity(
                agent_id,
                AgentActivity::Retrying {
                    attempt: *attempt,
                    max_attempts: *max_attempts,
                },
            );
        }
        _ => {}
    }
}

/// What the forwarder publishes after its final drain: `Some` carries the
/// `Finished` event of a run dropped without `finish`, so that event is
/// the last one on the bus for the agent.
type StopSignal = Option<AgentEvent>;

/// Consume `rx` until `stop` fires; then drain what is already queued,
/// publish the signal's `Finished` event (if any) and exit. A clone of the
/// sender kept alive elsewhere cannot keep the forwarder (and so
/// `AgentRun::finish`) waiting forever. If `rx` closes first, the forwarder
/// still waits for `stop`, so a `Finished` event sent on drop is never lost.
async fn forward_events(
    registry: Arc<AgentRegistry>,
    agent_id: String,
    mut rx: mpsc::UnboundedReceiver<QueryEvent>,
    mut stop: oneshot::Receiver<StopSignal>,
) {
    let mut state = ProgressState::default();
    let handle = |event: QueryEvent, state: &mut ProgressState| {
        apply_query_event(&registry, &agent_id, &event, state);
        publish_agent_event(AgentEvent {
            agent_id: agent_id.clone(),
            kind: AgentEventKind::Query(event),
        });
    };
    loop {
        tokio::select! {
            biased;
            event = rx.recv() => match event {
                Some(event) => handle(event, &mut state),
                None => {
                    if let Ok(Some(finished)) = (&mut stop).await {
                        publish_agent_event(finished);
                    }
                    return;
                }
            },
            signal = &mut stop => {
                while let Ok(event) = rx.try_recv() {
                    handle(event, &mut state);
                }
                if let Ok(Some(finished)) = signal {
                    publish_agent_event(finished);
                }
                return;
            }
        }
    }
}

/// One sub-agent's registration, event plumbing and usage tracker for the
/// duration of its loop.
pub struct AgentRun {
    id: String,
    registry: Arc<AgentRegistry>,
    cost_tracker: Arc<CostTracker>,
    event_tx: Option<mpsc::UnboundedSender<QueryEvent>>,
    stop_tx: Option<oneshot::Sender<StopSignal>>,
    forwarder: Option<JoinHandle<()>>,
    /// The end `finish` is recording; used if the run is dropped while
    /// `finish` awaits the forwarder, so a completed run is not recorded
    /// as stopped.
    pending: Option<(AgentStatus, String)>,
    finished: bool,
}

impl AgentRun {
    /// Register the agent in `registry` and start its event forwarder.
    /// Must be called inside a Tokio runtime.
    pub fn start(
        registry: Arc<AgentRegistry>,
        spec: AgentSpec,
        cost_tracker: Arc<CostTracker>,
    ) -> Self {
        let id = spec.id.clone();
        // Register first so a bus subscriber reacting to Started finds the
        // entry in the registry.
        let started = AgentEventKind::Started {
            name: spec.name.clone(),
            kind: spec.kind,
            parent_id: spec.parent_id.clone(),
            team_id: spec.team_id.clone(),
            model: spec.model.clone(),
        };
        registry.register(spec, cost_tracker.clone());
        publish_agent_event(AgentEvent {
            agent_id: id.clone(),
            kind: started,
        });
        let (event_tx, rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let forwarder = tokio::spawn(forward_events(registry.clone(), id.clone(), rx, stop_rx));
        Self {
            id,
            registry,
            cost_tracker,
            event_tx: Some(event_tx),
            stop_tx: Some(stop_tx),
            forwarder: Some(forwarder),
            pending: None,
            finished: false,
        }
    }

    /// The agent's id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The per-agent tracker to pass to `run_query_loop`.
    pub fn cost_tracker(&self) -> Arc<CostTracker> {
        self.cost_tracker.clone()
    }

    /// The event sender to pass to `run_query_loop`.
    pub fn event_sender(&self) -> Option<mpsc::UnboundedSender<QueryEvent>> {
        self.event_tx.clone()
    }

    /// Attach the cancel token that stops this agent.
    pub fn set_cancel_token(&self, token: tokio_util::sync::CancellationToken) {
        self.registry.set_cancel_token(&self.id, token);
    }

    /// Mark the agent ended once every event its loop sent has been applied.
    /// Returns `false` when it had already been marked ended elsewhere (the
    /// first end wins).
    pub async fn finish(mut self, status: AgentStatus, result: &str) -> bool {
        self.pending = Some((status.clone(), result.to_string()));
        self.event_tx = None;
        if let Some(stop) = self.stop_tx.take() {
            let _ = stop.send(None);
        }
        if let Some(forwarder) = self.forwarder.take() {
            let _ = forwarder.await;
        }
        self.finished = true;
        let marked = self
            .registry
            .finish(&self.id, status.clone(), result_preview(result));
        if marked {
            publish_agent_event(AgentEvent {
                agent_id: self.id.clone(),
                kind: AgentEventKind::Finished {
                    status,
                    result: result.to_string(),
                },
            });
        }
        marked
    }
}

impl Drop for AgentRun {
    /// A run dropped without `finish` (its future was cancelled, e.g. by
    /// TeamDelete or a parent cancel) is marked stopped at once so it cannot
    /// stay "running" forever; dropped while `finish` was already recording
    /// an end, that end is kept. The forwarder publishes `Finished` after
    /// its final drain, so it stays the agent's last bus event.
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let (status, result) = self
            .pending
            .take()
            .unwrap_or((AgentStatus::Stopped, String::new()));
        let marked = self
            .registry
            .finish(&self.id, status.clone(), result_preview(&result));
        let finished = marked.then(|| AgentEvent {
            agent_id: self.id.clone(),
            kind: AgentEventKind::Finished { status, result },
        });
        match self.stop_tx.take() {
            Some(stop) => {
                // The forwarder is gone only if its task died; publish here.
                if let Err(Some(event)) = stop.send(finished) {
                    publish_agent_event(event);
                }
            }
            // `finish` already signalled the forwarder and was dropped while
            // waiting for it: publish directly.
            None => {
                if let Some(event) = finished {
                    publish_agent_event(event);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use claurst_core::types::UsageInfo;
    use claurst_core::types::Message;

    fn registry() -> Arc<AgentRegistry> {
        Arc::new(AgentRegistry::default())
    }

    fn tool_start(id: &str, name: &str) -> QueryEvent {
        QueryEvent::ToolStart {
            tool_name: name.into(),
            tool_id: id.into(),
            input_json: "{}".into(),
        }
    }

    fn tool_end(id: &str, name: &str) -> QueryEvent {
        QueryEvent::ToolEnd {
            tool_name: name.into(),
            tool_id: id.into(),
            result: "ok".into(),
            is_error: false,
        }
    }

    #[test]
    fn progress_events_drive_activity_turns_and_tool_calls() {
        let r = registry();
        r.register(AgentSpec::new("a", "x", AgentKind::Sync), CostTracker::new());
        let mut st = ProgressState::default();
        let apply = |ev: QueryEvent, st: &mut ProgressState| apply_query_event(&r, "a", &ev, st);

        apply(
            QueryEvent::Stream(AnthropicStreamEvent::MessageStart {
                id: "m".into(),
                model: "x".into(),
                usage: UsageInfo::default(),
            }),
            &mut st,
        );
        assert_eq!(r.get("a").unwrap().activity, AgentActivity::Thinking);

        apply(
            QueryEvent::Stream(AnthropicStreamEvent::ContentBlockDelta {
                index: 0,
                delta: ContentDelta::TextDelta { text: "hi".into() },
            }),
            &mut st,
        );
        assert_eq!(r.get("a").unwrap().activity, AgentActivity::Responding);

        apply(QueryEvent::MessageCommitted(Message::assistant("hi")), &mut st);
        apply(QueryEvent::MessageCommitted(Message::user("results")), &mut st);
        assert_eq!(r.get("a").unwrap().turns, 1, "only assistant messages are turns");

        // Two tools in parallel: the newest still-running one is shown.
        apply(tool_start("t1", "Read"), &mut st);
        apply(tool_start("t2", "Bash"), &mut st);
        assert_eq!(r.get("a").unwrap().activity, AgentActivity::Tool("Bash".into()));
        apply(tool_end("t2", "Bash"), &mut st);
        assert_eq!(r.get("a").unwrap().activity, AgentActivity::Tool("Read".into()));
        apply(tool_end("t1", "Read"), &mut st);
        assert_eq!(r.get("a").unwrap().activity, AgentActivity::Thinking);
        assert_eq!(r.get("a").unwrap().tool_calls, 2);

        apply(
            QueryEvent::Retry {
                attempt: 2,
                max_attempts: 5,
                delay_ms: 10,
                reason: "529".into(),
            },
            &mut st,
        );
        assert_eq!(r.get("a").unwrap().activity.to_string(), "retrying 2/5");
    }

    #[tokio::test]
    async fn agent_run_tags_events_counts_usage_and_finishes() {
        let r = registry();
        let session = CostTracker::new();
        let mut bus = subscribe_agent_events();
        let tracker = agent_cost_tracker(&session, "anthropic/claude-sonnet-4-5", None);
        let run = AgentRun::start(
            r.clone(),
            AgentSpec::new("run-1", "unit test agent", AgentKind::Background),
            tracker,
        );
        let tx = run.event_sender().unwrap();
        tx.send(tool_start("t1", "Grep")).unwrap();
        tx.send(QueryEvent::MessageCommitted(Message::assistant("done"))).unwrap();
        // The loop adds usage to the tracker it was given.
        run.cost_tracker().add_usage(1_000, 200, 0, 0);
        // A sender clone that outlives the loop must not block finish.
        let _kept_alive = tx.clone();
        drop(tx);

        assert!(run.finish(AgentStatus::Done, "line one\nfinal answer\n").await);

        let e = r.get("run-1").unwrap();
        assert_eq!(e.status, AgentStatus::Done);
        assert_eq!(e.turns, 1, "events queued before finish were applied");
        assert_eq!(e.tool_calls, 1);
        assert_eq!(e.result_preview.as_deref(), Some("final answer"));
        let usage = e.usage();
        assert_eq!((usage.input_tokens, usage.output_tokens), (1_000, 200));
        assert!(usage.cost_usd > 0.0, "sonnet is priced");
        assert_eq!(session.input_tokens(), 1_000, "session total still counts it");

        // Bus: Started, the two loop events tagged with the id, Finished.
        let mut mine = Vec::new();
        while let Ok(ev) = bus.try_recv() {
            if ev.agent_id == "run-1" {
                mine.push(ev.kind);
            }
        }
        assert!(matches!(mine.first(), Some(AgentEventKind::Started { name, .. }) if name == "unit test agent"));
        assert!(mine.iter().any(|k| matches!(k, AgentEventKind::Query(QueryEvent::ToolStart { tool_name, .. }) if tool_name == "Grep")));
        assert!(matches!(
            mine.last(),
            Some(AgentEventKind::Finished { status: AgentStatus::Done, result }) if result.contains("final answer")
        ));
    }

    #[tokio::test]
    async fn dropped_run_is_marked_stopped_and_first_end_wins() {
        let r = registry();
        {
            let _run = AgentRun::start(
                r.clone(),
                AgentSpec::new("dropped", "x", AgentKind::Team).team("t"),
                CostTracker::new(),
            );
        }
        assert_eq!(r.get("dropped").unwrap().status, AgentStatus::Stopped);

        let run = AgentRun::start(r.clone(), AgentSpec::new("ext", "x", AgentKind::Background), CostTracker::new());
        r.finish("ext", AgentStatus::Stopped, None);
        assert!(!run.finish(AgentStatus::Done, "late").await);
        assert_eq!(r.get("ext").unwrap().status, AgentStatus::Stopped);
    }

    /// Collect this agent's bus events until its `Finished` arrives.
    async fn bus_events_until_finished(
        bus: &mut broadcast::Receiver<AgentEvent>,
        id: &str,
    ) -> Vec<AgentEventKind> {
        let mut mine = Vec::new();
        loop {
            let ev = tokio::time::timeout(std::time::Duration::from_secs(5), bus.recv())
                .await
                .expect("Finished must arrive")
                .expect("bus open");
            if ev.agent_id != id {
                continue;
            }
            let done = matches!(ev.kind, AgentEventKind::Finished { .. });
            mine.push(ev.kind);
            if done {
                return mine;
            }
        }
    }

    #[tokio::test]
    async fn dropped_run_publishes_finished_after_its_queued_events() {
        let r = registry();
        let mut bus = subscribe_agent_events();
        let run = AgentRun::start(
            r.clone(),
            AgentSpec::new("drop-order", "x", AgentKind::Team).team("t"),
            CostTracker::new(),
        );
        let tx = run.event_sender().unwrap();
        tx.send(tool_start("t1", "Read")).unwrap();
        tx.send(tool_end("t1", "Read")).unwrap();
        tx.send(QueryEvent::MessageCommitted(Message::assistant("x"))).unwrap();
        drop(run);
        drop(tx);
        // Marked stopped immediately, before the forwarder runs.
        assert_eq!(r.get("drop-order").unwrap().status, AgentStatus::Stopped);
        let mine = bus_events_until_finished(&mut bus, "drop-order").await;
        let names: Vec<&str> = mine
            .iter()
            .map(|k| match k {
                AgentEventKind::Started { .. } => "started",
                AgentEventKind::Query(QueryEvent::ToolStart { .. }) => "tool_start",
                AgentEventKind::Query(QueryEvent::ToolEnd { .. }) => "tool_end",
                AgentEventKind::Query(QueryEvent::MessageCommitted(_)) => "committed",
                AgentEventKind::Finished { status: AgentStatus::Stopped, .. } => "finished",
                _ => "other",
            })
            .collect();
        assert_eq!(names, ["started", "tool_start", "tool_end", "committed", "finished"]);
    }

    /// Dropped while `finish` waits for the forwarder (e.g. a parent cancel
    /// lands during cleanup): the end `finish` was recording is kept.
    #[tokio::test]
    async fn drop_during_finish_keeps_the_recorded_end() {
        use futures::FutureExt;
        let r = registry();
        let mut bus = subscribe_agent_events();
        let run = AgentRun::start(
            r.clone(),
            AgentSpec::new("mid-finish", "x", AgentKind::Sync),
            CostTracker::new(),
        );
        // One poll records the end and signals the forwarder, which has not
        // run yet on this single-threaded runtime; then the future is dropped.
        assert!(run.finish(AgentStatus::Done, "all good").now_or_never().is_none());
        let e = r.get("mid-finish").unwrap();
        assert_eq!(e.status, AgentStatus::Done, "not Stopped");
        assert_eq!(e.result_preview.as_deref(), Some("all good"));
        let mine = bus_events_until_finished(&mut bus, "mid-finish").await;
        assert!(matches!(
            mine.last(),
            Some(AgentEventKind::Finished { status: AgentStatus::Done, result }) if result == "all good"
        ));
    }

    #[test]
    fn subscription_and_unknown_models_cost_zero() {
        let session = CostTracker::new();
        session.set_subscription(true);
        let t = agent_cost_tracker(&session, "anthropic/claude-sonnet-4-5", None);
        t.add_usage(1_000_000, 0, 0, 0);
        assert_eq!(t.total_cost_usd(), 0.0);

        let t = agent_cost_tracker(&CostTracker::new(), "openai/some-unknown-model", None);
        t.add_usage(1_000_000, 0, 0, 0);
        assert_eq!(t.total_cost_usd(), 0.0);

        let t = agent_cost_tracker(&CostTracker::new(), "claude-haiku-4-5", None);
        assert!(t.pricing().is_some(), "bare Claude ids are priced");
    }

    #[test]
    fn outcome_maps_to_status_and_preview_is_bounded() {
        assert_eq!(status_for_outcome(&crate::QueryOutcome::Cancelled), AgentStatus::Stopped);
        assert_eq!(
            status_for_outcome(&crate::QueryOutcome::BudgetExceeded { cost_usd: 2.0, limit_usd: 1.0 }),
            AgentStatus::Failed("budget exceeded".into())
        );
        let long = "x".repeat(500);
        let p = result_preview(&long).unwrap();
        assert_eq!(p.chars().count(), RESULT_PREVIEW_CHARS + 1);
        assert_eq!(result_preview("  \n \n"), None);
    }
}
