//! Run lifecycle for sub-agents.
//!
//! Every sub-agent (sync, background, team member) runs through an
//! [`AgentRun`]: it registers the agent in the core
//! [`AgentRegistry`](claurst_core::agent_registry::AgentRegistry), hands the
//! agent's `run_query_loop` a real event sender and a per-agent cost tracker,
//! and marks the agent finished when the loop returns (or is dropped).
//!
//! A forwarder task turns the loop's [`QueryEvent`]s into registry progress
//! (current activity, turns, tool calls) and appends them to the agent's
//! transcript store ([`AgentTranscript`]) when it has one. Those two are the
//! only consumers: the panel, `/tasks` and the agent view read the registry
//! and the transcript. Token usage needs no event: the loop adds it to the
//! per-agent tracker, which forwards it to the session tracker. The
//! forwarder records the agent's end (registry, transcript) after its final
//! drain, so the end is always recorded after the agent's last event, even
//! when the run is dropped while `finish` waits.
//!
//! The events are also handed to [`publish_agent_event`], tagged with the
//! agent id. In release builds that drops them: an earlier process-wide
//! broadcast bus had no subscriber outside tests and was removed. Test
//! builds keep a broadcast probe ([`subscribe_agent_events`], `cfg(test)`)
//! so the tests can check the forwarder's event order (started first,
//! finished last, a replaced run's leftovers dropped).

use crate::agent_transcript::AgentTranscript;
use crate::QueryEvent;
use claurst_api::streaming::ContentDelta;
use claurst_api::{AnthropicStreamEvent, ModelRegistry};
use claurst_core::agent_registry::{
    AgentActivity, AgentKind, AgentRegistry, AgentSpec, AgentStatus,
};
use claurst_core::cost::{CostTracker, ModelPricing};
use claurst_core::types::Role;
#[cfg(test)]
use once_cell::sync::Lazy;
use std::sync::Arc;
#[cfg(test)]
use tokio::sync::broadcast;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

/// Capacity of the test-only event probe.
#[cfg(test)]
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
    /// A finished agent runs again under the same id (it was messaged).
    Resumed,
    /// An event from the agent's own query loop.
    Query(QueryEvent),
    /// The agent moved between non-terminal states (running / waiting).
    StatusChanged(AgentStatus),
    /// The agent ended. `result` is its full final text.
    Finished { status: AgentStatus, result: String },
}

#[cfg(test)]
static AGENT_EVENTS: Lazy<broadcast::Sender<AgentEvent>> =
    Lazy::new(|| broadcast::channel(BUS_CAPACITY).0);

/// Test probe: receive every agent's events from now on.
#[cfg(test)]
pub fn subscribe_agent_events() -> broadcast::Receiver<AgentEvent> {
    AGENT_EVENTS.subscribe()
}

/// Hand off an agent event. Test builds send it to the probe
/// ([`subscribe_agent_events`]); release builds drop it (no consumer: the
/// registry and the transcript were already updated).
#[inline]
pub fn publish_agent_event(event: AgentEvent) {
    #[cfg(test)]
    {
        let _ = AGENT_EVENTS.send(event);
    }
    #[cfg(not(test))]
    drop(event);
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
        QueryEvent::InputInjected(_) => {
            // The input the agent was waiting with has been delivered.
            if registry.get(agent_id).is_some_and(|e| e.status == AgentStatus::Waiting)
                && registry.set_status(agent_id, AgentStatus::Running)
            {
                publish_agent_event(AgentEvent {
                    agent_id: agent_id.to_string(),
                    kind: AgentEventKind::StatusChanged(AgentStatus::Running),
                });
            }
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

/// How the forwarder ends after its final drain.
enum StopSignal {
    /// `AgentRun::finish`: record this end (registry, transcript) and
    /// publish `Finished` when this end won.
    Finish { status: AgentStatus, result: String },
    /// The run was dropped without `finish`: the registry is already
    /// marked; record the end in the transcript (unless a newer run owns
    /// the entry: `status` is `None`) and publish the `Finished` event
    /// (when the drop's end won).
    Dropped {
        status: Option<AgentStatus>,
        event: Option<AgentEvent>,
    },
}

/// Record an end decided by `finish`: mark the registry, note it in the
/// transcript and publish `Finished` when this end won. Returns whether it
/// won (the first end wins). A run whose entry has since been taken over
/// by a resume (a newer run generation) records nothing: the entry, its
/// transcript and the bus belong to the resumed run now.
fn record_finish(
    registry: &AgentRegistry,
    transcript: Option<&AgentTranscript>,
    agent_id: &str,
    generation: u64,
    status: AgentStatus,
    result: String,
) -> bool {
    let marked = registry.finish_run(agent_id, generation, status.clone(), result_preview(&result));
    if !marked && registry.generation(agent_id).is_some_and(|g| g != generation) {
        return false;
    }
    if let Some(transcript) = transcript {
        let shown = if marked {
            status.clone()
        } else {
            registry
                .get(agent_id)
                .map(|e| e.status)
                .unwrap_or_else(|| status.clone())
        };
        transcript.on_finished(&shown);
    }
    if marked {
        publish_agent_event(AgentEvent {
            agent_id: agent_id.to_string(),
            kind: AgentEventKind::Finished { status, result },
        });
    }
    marked
}

/// Consume `rx` until `stop` fires; then drain what is already queued and
/// record the end the signal carries (see [`StopSignal`]), so the agent's
/// `Finished` event is its last one on the bus. A clone of the sender kept
/// alive elsewhere cannot keep the forwarder (and so `AgentRun::finish`)
/// waiting forever. If `rx` closes first, the forwarder still waits for
/// `stop`, so an end is never lost. Returns whether a `finish` end won.
async fn forward_events(
    registry: Arc<AgentRegistry>,
    agent_id: String,
    generation: u64,
    transcript: Option<Arc<AgentTranscript>>,
    mut rx: mpsc::UnboundedReceiver<QueryEvent>,
    mut stop: oneshot::Receiver<StopSignal>,
) -> bool {
    let mut state = ProgressState::default();
    let handle = |event: QueryEvent, state: &mut ProgressState| {
        // A resume took the entry over (newer run generation): this run's
        // leftover events belong to no one any more; they must not change
        // the resumed run's entry, transcript or bus stream.
        if registry.generation(&agent_id).is_some_and(|g| g != generation) {
            return;
        }
        apply_query_event(&registry, &agent_id, &event, state);
        if let Some(transcript) = &transcript {
            transcript.apply(&event);
        }
        publish_agent_event(AgentEvent {
            agent_id: agent_id.clone(),
            kind: AgentEventKind::Query(event),
        });
    };
    let signal = loop {
        tokio::select! {
            biased;
            event = rx.recv() => match event {
                Some(event) => handle(event, &mut state),
                None => break (&mut stop).await.ok(),
            },
            signal = &mut stop => {
                while let Ok(event) = rx.try_recv() {
                    handle(event, &mut state);
                }
                break signal.ok();
            }
        }
    };
    match signal {
        Some(StopSignal::Finish { status, result }) => record_finish(
            &registry,
            transcript.as_deref(),
            &agent_id,
            generation,
            status,
            result,
        ),
        Some(StopSignal::Dropped { status, event }) => {
            if let (Some(transcript), Some(status)) = (&transcript, &status) {
                transcript.on_finished(status);
            }
            if let Some(event) = event {
                publish_agent_event(event);
            }
            false
        }
        // The run was dropped without a signal (its stop sender vanished):
        // `Drop` always sends one, so this only happens if the task is torn
        // down with the runtime.
        None => false,
    }
}

/// One sub-agent's registration, event plumbing and usage tracker for the
/// duration of one run of its loop. A resumed agent gets a new run under
/// the same id ([`AgentRun::resume`]).
pub struct AgentRun {
    id: String,
    /// The registry entry's run generation this run owns (see
    /// `AgentEntry::generation`); its end is recorded only while the entry
    /// still has it.
    generation: u64,
    registry: Arc<AgentRegistry>,
    cost_tracker: Arc<CostTracker>,
    transcript: Option<Arc<AgentTranscript>>,
    event_tx: Option<mpsc::UnboundedSender<QueryEvent>>,
    stop_tx: Option<oneshot::Sender<StopSignal>>,
    forwarder: Option<JoinHandle<bool>>,
    /// `finish` handed its end to the forwarder: if the run is dropped
    /// while `finish` waits, the forwarder still records that end, after
    /// its last queued event.
    finishing: bool,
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
        Self::start_with_transcript(registry, spec, cost_tracker, None)
    }

    /// [`start`](Self::start) with a transcript store the forwarder feeds
    /// with every event of this agent.
    pub fn start_with_transcript(
        registry: Arc<AgentRegistry>,
        spec: AgentSpec,
        cost_tracker: Arc<CostTracker>,
        transcript: Option<Arc<AgentTranscript>>,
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
        let generation = registry.register_run(spec, cost_tracker.clone());
        if let Some(transcript) = &transcript {
            transcript.on_running();
        }
        publish_agent_event(AgentEvent {
            agent_id: id.clone(),
            kind: started,
        });
        Self::with_forwarder(id, generation, registry, cost_tracker, transcript)
    }

    /// Run a finished agent again under the same id: its registry entry is
    /// reopened (counters, usage and handles kept), unless the caller already
    /// reopened it (`AgentRegistry::reopen_with_cancel_token`). If the entry has been
    /// pruned meanwhile it is registered again from `spec` with the same
    /// tracker; the caller re-attaches its handles. Returns the run and
    /// whether the entry had to be registered again.
    pub fn resume(
        registry: Arc<AgentRegistry>,
        spec: AgentSpec,
        cost_tracker: Arc<CostTracker>,
        transcript: Option<Arc<AgentTranscript>>,
    ) -> (Self, bool) {
        let id = spec.id.clone();
        // The generation this run owns: the entry's after the reopen (or
        // the caller's reopen / adopt), or the fresh registration's.
        let (reregistered, generation) = if registry.reopen(&id) {
            (false, registry.generation(&id).unwrap_or_default())
        } else if let Some(entry) = registry.get(&id).filter(|e| !e.status.is_terminal()) {
            // Already reopened (with its new stop token) by the caller.
            (false, entry.generation)
        } else {
            // Pruned meanwhile: register it afresh.
            (true, registry.register_run(spec, cost_tracker.clone()))
        };
        if let Some(transcript) = &transcript {
            transcript.on_resumed();
        }
        publish_agent_event(AgentEvent {
            agent_id: id.clone(),
            kind: AgentEventKind::Resumed,
        });
        (
            Self::with_forwarder(id, generation, registry, cost_tracker, transcript),
            reregistered,
        )
    }

    fn with_forwarder(
        id: String,
        generation: u64,
        registry: Arc<AgentRegistry>,
        cost_tracker: Arc<CostTracker>,
        transcript: Option<Arc<AgentTranscript>>,
    ) -> Self {
        let (event_tx, rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let forwarder = tokio::spawn(forward_events(
            registry.clone(),
            id.clone(),
            generation,
            transcript.clone(),
            rx,
            stop_rx,
        ));
        Self {
            id,
            generation,
            registry,
            cost_tracker,
            transcript,
            event_tx: Some(event_tx),
            stop_tx: Some(stop_tx),
            forwarder: Some(forwarder),
            finishing: false,
            finished: false,
        }
    }

    /// The agent's id.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The registry run generation this run owns.
    pub fn generation(&self) -> u64 {
        self.generation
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
    /// The forwarder records the end after its final drain, so `Finished`
    /// is the agent's last bus event even if this future is dropped while
    /// it waits. Returns `false` when it had already been marked ended
    /// elsewhere (the first end wins).
    pub async fn finish(mut self, status: AgentStatus, result: &str) -> bool {
        self.event_tx = None;
        self.finishing = true;
        let signal = StopSignal::Finish {
            status,
            result: result.to_string(),
        };
        let unsent = match self.stop_tx.take() {
            Some(stop) => stop.send(signal).err(),
            None => Some(signal),
        };
        if let Some(StopSignal::Finish { status, result }) = unsent {
            // The forwarder task is gone (it can only die with the runtime):
            // record the end here.
            self.finished = true;
            return record_finish(
                &self.registry,
                self.transcript.as_deref(),
                &self.id,
                self.generation,
                status,
                result,
            );
        }
        let marked = match self.forwarder.take() {
            Some(forwarder) => forwarder.await.ok(),
            None => None,
        };
        self.finished = true;
        match marked {
            Some(marked) => marked,
            // The forwarder panicked before recording: the entry must not
            // stay running.
            None => record_finish(
                &self.registry,
                self.transcript.as_deref(),
                &self.id,
                self.generation,
                AgentStatus::Failed("agent event forwarder failed".to_string()),
                String::new(),
            ),
        }
    }
}

impl Drop for AgentRun {
    /// A run dropped without `finish` (its future was cancelled, e.g. by
    /// TeamDelete or a parent cancel) is marked stopped at once so it cannot
    /// stay "running" forever, and the forwarder publishes `Finished` after
    /// its final drain. A run dropped while `finish` waits needs nothing:
    /// the forwarder already holds that end and records it after its last
    /// queued event.
    fn drop(&mut self) {
        if self.finished || self.finishing {
            return;
        }
        let marked =
            self.registry
                .finish_run(&self.id, self.generation, AgentStatus::Stopped, None);
        // A resume already took the entry over (newer generation): its
        // transcript and bus are the resumed run's; record nothing.
        let replaced = !marked
            && self
                .registry
                .generation(&self.id)
                .is_some_and(|g| g != self.generation);
        let event = marked.then(|| AgentEvent {
            agent_id: self.id.clone(),
            kind: AgentEventKind::Finished {
                status: AgentStatus::Stopped,
                result: String::new(),
            },
        });
        // The transcript shows the end that won (an external stop may have
        // been recorded first).
        let status = if replaced {
            None
        } else if marked {
            Some(AgentStatus::Stopped)
        } else {
            Some(
                self.registry
                    .get(&self.id)
                    .map(|e| e.status)
                    .unwrap_or(AgentStatus::Stopped),
            )
        };
        if let Some(stop) = self.stop_tx.take() {
            // The forwarder is gone only if its task died; publish here.
            if let Err(StopSignal::Dropped { status, event }) =
                stop.send(StopSignal::Dropped { status, event })
            {
                if let (Some(transcript), Some(status)) = (&self.transcript, &status) {
                    transcript.on_finished(status);
                }
                if let Some(event) = event {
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
        // One poll hands the end to the forwarder, which has not run yet
        // on this single-threaded runtime; then the future is dropped.
        assert!(run.finish(AgentStatus::Done, "all good").now_or_never().is_none());
        let mine = bus_events_until_finished(&mut bus, "mid-finish").await;
        assert!(matches!(
            mine.last(),
            Some(AgentEventKind::Finished { status: AgentStatus::Done, result }) if result == "all good"
        ));
        let e = r.get("mid-finish").unwrap();
        assert_eq!(e.status, AgentStatus::Done, "not Stopped");
        assert_eq!(e.result_preview.as_deref(), Some("all good"));
    }

    /// R1: dropped while `finish` waits, with events still queued for the
    /// forwarder: `Finished` must still come after every one of them (it
    /// used to be published from `Drop` before the forwarder drained).
    #[tokio::test]
    async fn drop_during_finish_publishes_finished_after_queued_events() {
        use futures::FutureExt;
        let r = registry();
        let mut bus = subscribe_agent_events();
        let transcript = AgentTranscript::new();
        let run = AgentRun::start_with_transcript(
            r.clone(),
            AgentSpec::new("r1-order", "x", AgentKind::Sync),
            CostTracker::new(),
            Some(transcript.clone()),
        );
        let tx = run.event_sender().unwrap();
        tx.send(tool_start("t1", "Read")).unwrap();
        tx.send(tool_end("t1", "Read")).unwrap();
        tx.send(QueryEvent::MessageCommitted(Message::assistant("answer"))).unwrap();
        drop(tx);
        // The forwarder has not run yet (single-threaded runtime): all three
        // events are still queued when the finish future is dropped.
        assert!(run.finish(AgentStatus::Done, "answer").now_or_never().is_none());
        let mine = bus_events_until_finished(&mut bus, "r1-order").await;
        let names: Vec<&str> = mine
            .iter()
            .map(|k| match k {
                AgentEventKind::Started { .. } => "started",
                AgentEventKind::Query(QueryEvent::ToolStart { .. }) => "tool_start",
                AgentEventKind::Query(QueryEvent::ToolEnd { .. }) => "tool_end",
                AgentEventKind::Query(QueryEvent::MessageCommitted(_)) => "committed",
                AgentEventKind::Finished { status: AgentStatus::Done, .. } => "finished",
                _ => "other",
            })
            .collect();
        assert_eq!(names, ["started", "tool_start", "tool_end", "committed", "finished"]);
        let e = r.get("r1-order").unwrap();
        assert_eq!((e.status, e.tool_calls, e.turns), (AgentStatus::Done, 1, 1), "events applied before the end");
        let state = transcript.lock();
        assert!(!state.running, "the transcript saw the end too");
        assert_eq!(state.tool_calls.len(), 1);
        assert_eq!(state.messages.last().map(Message::get_all_text).as_deref(), Some("answer"));
    }

    /// N1: the old run is dropped while `finish` waits for its forwarder (a
    /// parent cancel during cleanup), and a message resumes the agent in
    /// the gap, before the forwarder recorded that end. The session takes
    /// the still-running entry over (`adopt_with_cancel_token`, a new run
    /// generation). The old run's late end must not mark the resumed run
    /// ended: its progress applies, a stop reaches it, and its own end is
    /// the one recorded.
    #[tokio::test]
    async fn a_late_finish_of_a_replaced_run_does_not_end_the_resumed_run() {
        use futures::FutureExt;
        use tokio_util::sync::CancellationToken;
        let r = registry();
        let mut bus = subscribe_agent_events();
        let transcript = AgentTranscript::new();
        let tracker = CostTracker::new();
        let spec = AgentSpec::new("n1", "late finish", AgentKind::Background);
        let run = AgentRun::start_with_transcript(r.clone(), spec.clone(), tracker.clone(), Some(transcript.clone()));
        let first_token = CancellationToken::new();
        run.set_cancel_token(first_token.clone());
        let first_generation = run.generation();
        // One poll hands the (stopped) end to the forwarder, which has not
        // run yet on this single-threaded runtime; then the future is
        // dropped: the end lands later.
        assert!(run.finish(AgentStatus::Stopped, "").now_or_never().is_none());
        assert_eq!(r.get("n1").unwrap().status, AgentStatus::Running, "end not recorded yet");

        // The resume decided in that gap (what `reopen_for_resume` does).
        let new_token = CancellationToken::new();
        assert!(!r.reopen_with_cancel_token("n1", new_token.clone()), "still reads running");
        assert!(r.adopt_with_cancel_token("n1", new_token.clone()));
        let (resumed, reregistered) =
            AgentRun::resume(r.clone(), spec, tracker, Some(transcript.clone()));
        assert!(!reregistered);
        assert_ne!(resumed.generation(), first_generation);

        // Let the old forwarder run and record (try to record) its end.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        let e = r.get("n1").unwrap();
        assert_eq!(e.status, AgentStatus::Running, "the old run's late end was ignored");
        assert!(transcript.lock().running, "the transcript still shows the resumed run running");

        // The resumed run's progress applies and a stop reaches its token.
        let tx = resumed.event_sender().unwrap();
        tx.send(tool_start("t1", "Bash")).unwrap();
        for _ in 0..50 {
            if r.get("n1").unwrap().tool_calls == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(r.get("n1").unwrap().tool_calls, 1, "progress of the resumed run is applied");
        assert!(r.cancel("n1"), "x / stop-all still see it running");
        assert!(new_token.is_cancelled() && !first_token.is_cancelled());
        drop(tx);
        // Its own end is recorded and published.
        assert!(resumed.finish(AgentStatus::Done, "resumed answer").await);
        assert_eq!(r.get("n1").unwrap().status, AgentStatus::Done);
        assert_eq!(r.get("n1").unwrap().result_preview.as_deref(), Some("resumed answer"));
        let mut ends = Vec::new();
        while let Ok(ev) = bus.try_recv() {
            if ev.agent_id == "n1" {
                match ev.kind {
                    AgentEventKind::Finished { status, .. } => ends.push(status),
                    AgentEventKind::Resumed => ends.push(AgentStatus::Running),
                    _ => {}
                }
            }
        }
        assert_eq!(ends, [AgentStatus::Running, AgentStatus::Done], "only the resumed run's end is published");
    }

    /// Fix round 1 (review finding 9): once a resume took the entry over, the
    /// replaced run's leftover events change nothing (entry, transcript).
    #[tokio::test]
    async fn events_of_a_replaced_run_are_dropped() {
        use tokio_util::sync::CancellationToken;
        let r = registry();
        let transcript = AgentTranscript::new();
        let tracker = CostTracker::new();
        let spec = AgentSpec::new("n1-events", "x", AgentKind::Background);
        let old = AgentRun::start_with_transcript(r.clone(), spec.clone(), tracker.clone(), Some(transcript.clone()));
        let old_tx = old.event_sender().unwrap();
        assert!(r.adopt_with_cancel_token("n1-events", CancellationToken::new()));
        let (resumed, _) = AgentRun::resume(r.clone(), spec, tracker, Some(transcript.clone()));
        old_tx.send(tool_start("late", "Bash")).unwrap();
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert_eq!(r.get("n1-events").unwrap().tool_calls, 0, "the old run's event was not applied");
        assert!(transcript.lock().tool_calls.is_empty(), "nor added to the transcript");
        // The resumed run's own events still apply.
        resumed.event_sender().unwrap().send(tool_start("mine", "Grep")).unwrap();
        for _ in 0..50 {
            if r.get("n1-events").unwrap().tool_calls == 1 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(r.get("n1-events").unwrap().tool_calls, 1);
        drop(old_tx);
        drop(old);
        assert!(resumed.finish(AgentStatus::Done, "ok").await);
    }

    #[tokio::test]
    async fn resume_reopens_the_same_entry_or_registers_it_again() {
        let r = registry();
        let mut bus = subscribe_agent_events();
        let tracker = CostTracker::new();
        let spec = AgentSpec::new("again", "resumable", AgentKind::Background);
        let run = AgentRun::start(r.clone(), spec.clone(), tracker.clone());
        run.cost_tracker().add_usage(10, 1, 0, 0);
        assert!(run.finish(AgentStatus::Done, "first").await);

        let (run, reregistered) = AgentRun::resume(r.clone(), spec.clone(), tracker.clone(), None);
        assert!(!reregistered, "the finished entry is reopened");
        let e = r.get("again").unwrap();
        assert_eq!(e.status, AgentStatus::Running);
        assert_eq!(e.usage().input_tokens, 10, "usage carried over");
        run.cost_tracker().add_usage(5, 0, 0, 0);
        assert!(run.finish(AgentStatus::Done, "second").await);
        assert_eq!(r.get("again").unwrap().usage().input_tokens, 15);
        let mut kinds = Vec::new();
        while let Ok(ev) = bus.try_recv() {
            if ev.agent_id == "again" {
                kinds.push(match ev.kind {
                    AgentEventKind::Started { .. } => "started",
                    AgentEventKind::Resumed => "resumed",
                    AgentEventKind::Finished { .. } => "finished",
                    _ => "other",
                });
            }
        }
        assert_eq!(kinds, ["started", "finished", "resumed", "finished"]);

        // Pruned meanwhile: registered again under the same id.
        r.dismiss("again");
        let (run, reregistered) = AgentRun::resume(r.clone(), spec, tracker, None);
        assert!(reregistered);
        assert_eq!(r.get("again").unwrap().status, AgentStatus::Running);
        assert!(run.finish(AgentStatus::Stopped, "").await);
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
