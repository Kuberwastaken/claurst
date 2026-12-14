//! One sub-agent's conversation: its full history, its input queue, and
//! the driver that runs (and re-runs) its query loop.
//!
//! Every sub-agent (sync, background, team member) runs through an
//! [`AgentSession`], attached to its registry entry (`set_session`). It
//! gives the TUI three controls over one agent without touching the main
//! session or the agent's siblings:
//!
//! - **message** ([`AgentSession::deliver`]): the text goes to the agent's
//!   own [`CommandQueue`], which its loop drains at the next step boundary,
//!   i.e. after the tool calls in flight finish (the same rule as the main
//!   session's steering). A message that arrives while the model is writing
//!   its final reply is delivered by running the loop once more. "Send now"
//!   also interrupts the current turn, so the message goes in at once.
//! - **resume**: messaging an agent that already finished runs it again
//!   with its full history (kept here after the run ends), under the same
//!   registry id. The entry shows as running again and stays visible longer
//!   ([`MESSAGED_RETENTION`]).
//! - **interrupt** ([`AgentSession::interrupt`]): cancels the agent's
//!   current turn only. With nothing queued the run ends (stopped) and its
//!   history is kept, so a later message resumes it.
//!
//! Stopping an agent for good goes through its registry cancel token
//! (`AgentRegistry::cancel`), which also stops the agents it started.
//!
//! # Race-free delivery
//!
//! `deliver` and the driver decide under one lock: a message pushed while a
//! run is in progress (even while it is ending) is picked up by that run or
//! by the resume the run starts itself after recording its end; a message
//! pushed when no run is in progress starts the resume. A message is never
//! stranded in the queue of an idle agent, and two runs never overlap.

use crate::agent_events::{status_for_outcome, AgentEvent, AgentEventKind, AgentRun};
use crate::agent_transcript::{AgentTranscript, NoteKind};
use crate::{
    publish_agent_event, run_query_loop, CommandPriority, CommandQueue, QueryConfig, QueryOutcome,
    QueuedCommand,
};
use claurst_api::AnthropicClient;
use claurst_core::agent_registry::{
    scope_agent, AgentKind, AgentMessenger, AgentRegistry, AgentReply, AgentSpec, AgentStatus,
    MessageOrigin, ReplySink, SendOutcome, MESSAGED_RETENTION,
};
use claurst_core::cost::CostTracker;
use claurst_core::types::Message;
use claurst_tools::{Tool, ToolContext};
use parking_lot::Mutex;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Everything needed to run the agent's loop again (the first run and any
/// resumed run use the same client, tools, context and configuration).
pub struct ResumeContext {
    pub client: Arc<AnthropicClient>,
    pub tools: Arc<Vec<Box<dyn Tool>>>,
    pub ctx: ToolContext,
    pub config: QueryConfig,
    /// `(git root, worktree dir)` when the agent runs in its own worktree.
    /// The worktree is removed when a run ends and created again (fresh, at
    /// `HEAD`) when the agent is resumed.
    pub worktree: Option<(PathBuf, PathBuf)>,
    /// A resumed run's stop token is a child of this one when set: a team
    /// member's TeamDelete token, so deleting the team still stops a member
    /// the user resumed. `None`: a fresh root token (the turn that started
    /// the agent may be long over).
    pub parent_token: Option<CancellationToken>,
}

impl ResumeContext {
    /// The stop token for a new run.
    fn run_token(&self) -> CancellationToken {
        self.parent_token
            .as_ref()
            .map(CancellationToken::child_token)
            .unwrap_or_default()
    }
}

/// How a message to an agent was handled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// The agent is running: delivered at its next step boundary.
    Queued,
    /// The agent is running and its turn was interrupted: delivered now.
    SentNow,
    /// The agent had finished: it runs again with its history and the
    /// message.
    Resumed,
    /// The agent is being stopped: once its run has ended it is resumed
    /// with this message (it is not dropped with the input queued before
    /// the stop).
    AfterStop,
    /// Nothing was sent (e.g. no runtime to resume on); the reason.
    Refused(String),
}

/// How a message should be delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryMode {
    /// After the agent's current tool calls finish.
    Queued,
    /// Interrupt the agent's current turn and deliver at once.
    Now,
}

#[derive(Default)]
struct SessionState {
    /// A run is in progress (from its start until it recorded its end and
    /// cleaned up).
    running: bool,
    /// Cancels the current turn only (child of the agent's token).
    turn_token: Option<CancellationToken>,
    /// The current run's stop token (cancelled: the run is being stopped).
    agent_token: Option<CancellationToken>,
    /// Messages sent while the run was being stopped; they start a resume
    /// once the run has ended.
    after_stop: Vec<String>,
    /// The last run's future was dropped before it recorded its end (a
    /// parent cancel while it was ending): its end lands later, so a resume
    /// must take the still-running entry over (`adopt_with_cancel_token`).
    dropped_unfinished: bool,
    /// Where the answers to the messages in `after_stop` go (their senders,
    /// SendMessage): handed to the resume those messages start, never to
    /// the run being stopped.
    after_stop_sinks: Vec<ReplySink>,
}

/// A run that has been marked started ([`AgentSession::begin_run`]): from
/// here on the session counts as running, so a message is queued for this
/// run (never a second run) and a stop reaches its token, even while the
/// agent is still being set up or waits for an executor slot. Dropping it
/// without running ([`AgentSession::run_started`]) ends the run as stopped.
pub struct RunStart {
    guard: RunningGuard,
}

/// One agent's conversation and controls (see the module docs).
pub struct AgentSession {
    spec: AgentSpec,
    registry: Arc<AgentRegistry>,
    cost_tracker: Arc<CostTracker>,
    queue: CommandQueue,
    transcript: Arc<AgentTranscript>,
    resume: Mutex<Option<Arc<ResumeContext>>>,
    state: Mutex<SessionState>,
    /// The agent's model history. A run holds this lock for its loop; the
    /// loop appends to it as it goes, so whatever it did is kept even if
    /// the run's future is dropped (the loop repairs a cut-off tool call at
    /// its next request).
    history: tokio::sync::Mutex<Vec<Message>>,
    /// Managed-agents executor slots (`max_concurrent_executors`) this
    /// agent's runs must wait for, first run and resumes alike; `None`: no
    /// limit applies to it.
    slot_limit: Mutex<Option<u32>>,
    /// Size of the model history in bytes, measured by the run itself when
    /// it ends (off the TUI thread), for the bounded `/tasks` history.
    history_bytes: std::sync::atomic::AtomicUsize,
}

impl AgentSession {
    /// A session for the agent `spec` with the task `prompt` as its first
    /// message. Nothing is registered yet: the caller starts the first run
    /// ([`AgentRun::start_with_transcript`] with [`Self::transcript`]) and
    /// then calls [`Self::attach`].
    pub fn new(
        registry: Arc<AgentRegistry>,
        spec: AgentSpec,
        cost_tracker: Arc<CostTracker>,
        prompt: &str,
    ) -> Arc<Self> {
        let transcript = AgentTranscript::new();
        transcript.push_user(prompt);
        Arc::new(Self {
            spec,
            registry,
            cost_tracker,
            queue: CommandQueue::new(),
            transcript,
            resume: Mutex::new(None),
            state: Mutex::new(SessionState::default()),
            history: tokio::sync::Mutex::new(vec![Message::user(prompt)]),
            slot_limit: Mutex::new(None),
            history_bytes: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// Make every run of this agent (the first and any resume) wait for one
    /// of `limit` executor slots (managed-agents mode). `None`: no limit.
    pub fn set_executor_slot_limit(&self, limit: Option<u32>) {
        *self.slot_limit.lock() = limit;
    }

    /// Mark a run started now, before the agent is set up or scheduled, so
    /// messages sent from here on go to its queue and a stop reaches
    /// `agent_token` (see [`RunStart`]). Pass the result to
    /// [`Self::run_started`].
    pub fn begin_run(self: &Arc<Self>, agent_token: CancellationToken) -> RunStart {
        let mut state = self.state.lock();
        state.running = true;
        state.agent_token = Some(agent_token);
        state.dropped_unfinished = false;
        RunStart {
            guard: RunningGuard {
                session: self.clone(),
                armed: true,
            },
        }
    }

    /// The agent's id.
    pub fn id(&self) -> &str {
        &self.spec.id
    }

    /// The agent's display name.
    pub fn name(&self) -> &str {
        &self.spec.name
    }

    /// The agent's input queue (also on its registry entry).
    pub fn queue(&self) -> &CommandQueue {
        &self.queue
    }

    /// The agent's transcript store (also on its registry entry).
    pub fn transcript(&self) -> &Arc<AgentTranscript> {
        &self.transcript
    }

    /// Messages typed to the agent and not delivered yet, oldest first.
    pub fn pending_messages(&self) -> Vec<String> {
        self.queue
            .pending_user_messages()
            .into_iter()
            .map(|(_, text)| text)
            .collect()
    }

    /// A copy of the agent's model history, or `None` while a run's loop
    /// holds it.
    pub fn history(&self) -> Option<Vec<Message>> {
        self.history.try_lock().ok().map(|messages| messages.clone())
    }

    /// `true` while a run is in progress.
    pub fn is_running(&self) -> bool {
        self.state.lock().running
    }

    /// `true` while the agent's model or tools are working on a turn (Esc
    /// in its view interrupts that turn).
    pub fn turn_in_progress(&self) -> bool {
        self.state.lock().turn_token.is_some()
    }

    /// `true` when the agent can be run again after it finished.
    pub fn is_resumable(&self) -> bool {
        self.resume.lock().is_some()
    }

    /// Set what a resumed run needs.
    pub fn set_resume_context(&self, context: ResumeContext) {
        *self.resume.lock() = Some(Arc::new(context));
    }

    /// Put the session, queue and transcript on the agent's registry entry
    /// (after its run registered it, and again if it was re-registered).
    pub fn attach(self: &Arc<Self>) {
        let id = self.id();
        self.registry
            .set_input_queue(id, Arc::new(self.queue.clone()));
        self.registry.set_transcript(id, self.transcript.clone());
        self.registry.set_session(id, self.clone());
        self.registry.set_messenger(id, Arc::new(SessionMessenger(self.clone())));
    }

    /// Cancel the agent's current turn only (Esc in its view). The run then
    /// delivers anything queued, or ends (stopped) with its history kept.
    /// Returns `false` when no turn is in progress.
    pub fn interrupt(&self) -> bool {
        match self.state.lock().turn_token.as_ref() {
            Some(token) => {
                token.cancel();
                self.transcript.note("interrupted", NoteKind::Warning);
                true
            }
            None => false,
        }
    }

    /// Send `text` to the agent (see [`Delivery`]). Messaging an agent also
    /// keeps its entry visible longer once it ends.
    pub fn deliver(self: &Arc<Self>, text: &str, mode: DeliveryMode) -> Delivery {
        self.deliver_with_reply(text, mode, None)
    }

    /// [`Self::deliver`] for a model message: when it resumes the agent
    /// (directly, or after a stop in progress), `reply` receives the
    /// resumed run's answer when that run ends.
    pub fn deliver_with_reply(
        self: &Arc<Self>,
        text: &str,
        mode: DeliveryMode,
        reply: Option<ReplySink>,
    ) -> Delivery {
        let mut state = self.state.lock();
        if state.running {
            self.registry.extend_retention(self.id(), MESSAGED_RETENTION);
            if state.agent_token.as_ref().is_some_and(CancellationToken::is_cancelled) {
                // Being stopped: the queue is dropped when the run ends, so
                // keep this message for the resume that follows.
                state.after_stop.push(text.to_string());
                state.after_stop_sinks.extend(reply);
                return Delivery::AfterStop;
            }
            self.queue.push(
                QueuedCommand::InjectUserMessage(text.to_string()),
                CommandPriority::Normal,
            );
            if mode == DeliveryMode::Now {
                if let Some(token) = state.turn_token.as_ref() {
                    token.cancel();
                    return Delivery::SentNow;
                }
            }
            // Input queued: "waiting" until the loop delivers it.
            self.set_status(AgentStatus::Waiting);
            return Delivery::Queued;
        }
        let Some(context) = self.resume.lock().clone() else {
            return Delivery::Refused(format!(
                "{} cannot be resumed (it never started a run)",
                self.name()
            ));
        };
        if context.parent_token.as_ref().is_some_and(CancellationToken::is_cancelled) {
            return Delivery::Refused(format!(
                "{} cannot be resumed: its team was deleted",
                self.name()
            ));
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return Delivery::Refused("no async runtime to resume the agent on".to_string());
        };
        self.queue.push(
            QueuedCommand::InjectUserMessage(text.to_string()),
            CommandPriority::Normal,
        );
        self.registry.extend_retention(self.id(), MESSAGED_RETENTION);
        let token = self.reopen_for_resume(&context, state.dropped_unfinished);
        state.running = true;
        state.agent_token = Some(token.clone());
        state.dropped_unfinished = false;
        drop(state);
        runtime.spawn(self.clone().resume_run(context, token, reply.into_iter().collect()));
        Delivery::Resumed
    }

    /// `true` when a run of this agent would have to wait for an executor
    /// slot now.
    pub fn waits_for_slot(&self) -> bool {
        let limit = *self.slot_limit.lock();
        !crate::agent_tool::executor_slot_free(limit)
    }

    /// Make the registry entry running again with a new stop token, in one
    /// step (re-registering it if it was pruned), before the resumed run
    /// starts: from here on `x`, stop-all and dismiss act on the new run,
    /// even while a worktree is being recreated. Returns the token.
    fn reopen_for_resume(
        self: &Arc<Self>,
        context: &ResumeContext,
        previous_dropped: bool,
    ) -> CancellationToken {
        let token = context.run_token();
        let reopened = self.registry.reopen_with_cancel_token(self.id(), token.clone())
            // Still reads running, only because the run before was dropped
            // while it was recording its end, which lands later. Taking the
            // entry over starts a new run generation, so that late end is
            // ignored and cannot mark this resumed run ended (review N1).
            // A session counts as running from `begin_run` until its run's
            // end is handled, so no other case reaches here.
            || (previous_dropped && self.registry.adopt_with_cancel_token(self.id(), token.clone()));
        if !reopened {
            match self.registry.get(self.id()) {
                // Pruned meanwhile: register it again under the same id.
                None => {
                    self.registry.register(self.spec.clone(), self.cost_tracker.clone());
                    self.registry.set_cancel_token(self.id(), token.clone());
                    self.attach();
                }
                // Not expected: an entry that reads running without a run
                // of this session. Take it over rather than leave the new
                // run without a reachable stop token.
                Some(_) => {
                    tracing::warn!(agent_id = self.id(), "resuming over an entry that still reads running");
                    self.registry.adopt_with_cancel_token(self.id(), token.clone());
                }
            }
        }
        if self.registry.get(self.id()).is_some_and(|e| e.kind == AgentKind::Sync) {
            self.registry.update(self.id(), |e| e.kind = AgentKind::Background);
        }
        self.registry.extend_retention(self.id(), MESSAGED_RETENTION);
        // The monitor store follows the resumed run: running again, and
        // `monitor cancel` stops it through the new token.
        claurst_core::tasks::global_registry().restart(self.id(), token.clone());
        token
    }

    /// Run the agent's loop for `run` until its turn ends with nothing
    /// queued, record the end (`run.finish`), remove a worktree, and start a
    /// resume if a message arrived meanwhile. `agent_token` stops the agent
    /// (and its children); the session cancels single turns with child
    /// tokens. Returns the last loop outcome.
    pub async fn run_to_end(
        self: Arc<Self>,
        context: Arc<ResumeContext>,
        run: AgentRun,
        agent_token: CancellationToken,
    ) -> QueryOutcome {
        let start = self.begin_run(agent_token.clone());
        self.run_started(start, context, run, agent_token).await
    }

    /// [`Self::run_to_end`] for a run already marked started with
    /// [`Self::begin_run`]. When an executor-slot limit applies, the run
    /// first waits for a slot (the agent shows as queued); it stays
    /// "running" meanwhile, so messages queue for it and a stop while it
    /// waits ends it stopped without a model request.
    pub async fn run_started(
        self: Arc<Self>,
        start: RunStart,
        context: Arc<ResumeContext>,
        run: AgentRun,
        agent_token: CancellationToken,
    ) -> QueryOutcome {
        // If this future is dropped (parent cancel, TeamDelete), the session
        // must not stay "running", or no message could resume it.
        let mut guard = start.guard;
        let limit = *self.slot_limit.lock();
        let Some(_slot) =
            crate::agent_tool::wait_for_executor_slot(self.id(), limit, &agent_token).await
        else {
            // Stopped while queued for a slot: no model request was made.
            let outcome = QueryOutcome::Cancelled;
            run.finish(status_for_outcome(&outcome), &crate::agent_tool::format_outcome(&outcome))
                .await;
            guard.armed = false;
            self.end_run(true);
            return outcome;
        };
        let outcome = self.drive(&context, &run, &agent_token).await;
        let text = crate::agent_tool::format_outcome(&outcome);
        run.finish(status_for_outcome(&outcome), &text).await;
        if let Some((root, worktree)) = &context.worktree {
            crate::agent_tool::remove_worktree(root, worktree).await;
        }
        guard.armed = false;
        self.end_run(agent_token.is_cancelled());
        outcome
    }

    /// The loop: run, and run again while input is queued (a message that
    /// arrived during the final reply, or "send now" interrupting a turn).
    async fn drive(
        &self,
        context: &ResumeContext,
        run: &AgentRun,
        agent_token: &CancellationToken,
    ) -> QueryOutcome {
        let mut config = context.config.clone();
        config.command_queue = Some(self.queue.clone());
        loop {
            let turn = agent_token.child_token();
            let mut messages = self.history.lock().await;
            self.state.lock().turn_token = Some(turn.clone());
            let outcome = run_query_loop(
                context.client.as_ref(),
                &mut messages,
                &context.tools,
                &context.ctx,
                &config,
                run.cost_tracker(),
                run.event_sender(),
                turn,
                None,
            )
            .await;
            let interrupted =
                matches!(outcome, QueryOutcome::Cancelled) && !agent_token.is_cancelled();
            if interrupted {
                // Tell the model its turn was cut short on purpose, as the
                // main session does after Esc.
                messages.push(Message::user(claurst_core::system_prompt::TURN_ABORTED_MESSAGE));
            }
            drop(messages);
            let again = {
                let mut state = self.state.lock();
                state.turn_token = None;
                !agent_token.is_cancelled()
                    && !self.queue.is_empty()
                    && matches!(
                        outcome,
                        QueryOutcome::EndTurn { .. }
                            | QueryOutcome::MaxTokens { .. }
                            | QueryOutcome::Cancelled
                    )
            };
            if !again {
                return outcome;
            }
            // Input arrived during the final reply (status "waiting" since it
            // was queued): the loop runs again and delivers it at its first
            // step, which turns the status back to running.
        }
    }

    fn set_status(&self, status: AgentStatus) {
        if self.registry.set_status(self.id(), status.clone()) {
            publish_agent_event(AgentEvent {
                agent_id: self.id().to_string(),
                kind: AgentEventKind::StatusChanged(status),
            });
        }
    }

    /// The run recorded its end (or its future was dropped: `stopped`).
    /// Under the lock: if the agent was stopped, drop what was queued before
    /// the stop; messages sent while it was being stopped are queued for a
    /// resume; if anything is waiting, start the resume now (still
    /// "running", so no second resume can start); else idle.
    fn end_run(self: &Arc<Self>, stopped: bool) {
        // The history is free now (the loop released it): measure it here,
        // in the run's task, so the TUI never serializes it.
        if let Ok(messages) = self.history.try_lock() {
            let bytes: usize = messages
                .iter()
                .map(|m| serde_json::to_string(m).map(|s| s.len()).unwrap_or(0))
                .sum();
            self.history_bytes.store(bytes, std::sync::atomic::Ordering::Relaxed);
        }
        let mut state = self.state.lock();
        state.turn_token = None;
        state.agent_token = None;
        if stopped {
            let dropped = self.queue.drain().len();
            if dropped > 0 {
                self.transcript.note(
                    format!("{dropped} queued message(s) not delivered: the agent was stopped"),
                    NoteKind::Warning,
                );
            }
        }
        for text in std::mem::take(&mut state.after_stop) {
            self.queue.push(QueuedCommand::InjectUserMessage(text), CommandPriority::Normal);
        }
        // Their senders get the answer of the resume those messages start.
        let sinks = std::mem::take(&mut state.after_stop_sinks);
        let context = self
            .resume
            .lock()
            .clone()
            .filter(|c| !c.parent_token.as_ref().is_some_and(CancellationToken::is_cancelled));
        let runtime = tokio::runtime::Handle::try_current().ok();
        match (self.queue.is_empty(), context, runtime) {
            (false, Some(context), Some(runtime)) => {
                // Stay "running": the resume takes over.
                let token = self.reopen_for_resume(&context, state.dropped_unfinished);
                state.agent_token = Some(token.clone());
                state.dropped_unfinished = false;
                drop(state);
                runtime.spawn(self.clone().resume_run(context, token, sinks));
            }
            (false, _, _) => {
                let dropped = self.queue.drain().len();
                self.transcript.note(
                    format!("{dropped} message(s) not delivered: the agent cannot be resumed"),
                    NoteKind::Warning,
                );
                state.running = false;
                drop(state);
                self.reply_not_delivered(sinks, "the agent cannot be resumed");
            }
            _ => {
                state.running = false;
                drop(state);
                self.reply_not_delivered(sinks, "the agent ended without reading it");
            }
        }
    }

    /// Tell the senders of messages that never reached the agent.
    fn reply_not_delivered(&self, sinks: Vec<ReplySink>, why: &str) {
        if sinks.is_empty() {
            return;
        }
        let reply = AgentReply {
            agent_id: self.id().to_string(),
            name: self.name().to_string(),
            status: AgentStatus::Stopped,
            text: format!("[Message not delivered to {}: {why}]", self.name()),
        };
        for sink in sinks {
            sink(&reply);
        }
    }

    /// A resumed run: same id, same tracker, same transcript, history kept.
    /// Runs detached (the parent already has the first result), so a sync
    /// agent is shown as a background agent from now on. It gets a fresh
    /// stop token: the turn that started the agent may be long over.
    ///
    /// `sinks` receive this run's answer: the senders of the model messages
    /// that started it (and only those).
    async fn resume_run(
        self: Arc<Self>,
        context: Arc<ResumeContext>,
        token: CancellationToken,
        sinks: Vec<ReplySink>,
    ) {
        let context = match &context.worktree {
            Some((root, worktree)) if !worktree.exists() => {
                match crate::agent_tool::create_worktree(root, self.id()).await {
                    Some(created) => {
                        let mut ctx = context.ctx.clone();
                        ctx.working_dir = created.clone();
                        let mut config = context.config.clone();
                        config.working_directory = Some(created.display().to_string());
                        Arc::new(ResumeContext {
                            client: context.client.clone(),
                            tools: context.tools.clone(),
                            ctx,
                            config,
                            worktree: Some((root.clone(), created)),
                            parent_token: context.parent_token.clone(),
                        })
                    }
                    None => {
                        self.transcript.note(
                            "could not recreate the agent's worktree; resuming in the shared working directory",
                            NoteKind::Warning,
                        );
                        let mut ctx = context.ctx.clone();
                        ctx.working_dir = root.clone();
                        let mut config = context.config.clone();
                        config.working_directory = Some(root.display().to_string());
                        Arc::new(ResumeContext {
                            client: context.client.clone(),
                            tools: context.tools.clone(),
                            ctx,
                            config,
                            worktree: None,
                            parent_token: context.parent_token.clone(),
                        })
                    }
                }
            }
            _ => context,
        };
        // The entry was reopened (with `token`) when the resume was decided;
        // this starts the run's event plumbing on it. A stop that landed in
        // between has cancelled `token`, so the loop returns at once.
        let (run, reregistered) = AgentRun::resume(
            self.registry.clone(),
            self.spec.clone(),
            self.cost_tracker.clone(),
            Some(self.transcript.clone()),
        );
        if reregistered {
            // Pruned again in the meantime: put the handles back.
            run.set_cancel_token(token.clone());
            self.attach();
        }
        let id = self.id().to_string();
        // Resumed by a model message: the answer must be readable, so an
        // agent that was sync (no monitor entry) gets one now.
        let model_resume = !sinks.is_empty();
        let tasks = claurst_core::tasks::global_registry();
        if model_resume && tasks.get(&id).is_none() {
            let mut task = claurst_core::tasks::BackgroundTask::new(format!("subagent: {}", self.name()));
            task.id = id.clone();
            task.cancel_token = Some(token.clone());
            let _ = tasks.register(task);
        }
        let outcome =
            scope_agent(id.clone(), self.clone().run_to_end(context, run, token)).await;
        // A background agent's monitor entry gets the new result and status.
        if tasks.get(&id).is_some() {
            crate::agent_tool::report_background_completion(&id, self.name(), &outcome, None);
        }
        // The answer goes back to whoever resumed the agent by a message.
        if !sinks.is_empty() {
            let reply = AgentReply {
                agent_id: id,
                name: self.name().to_string(),
                status: status_for_outcome(&outcome),
                text: crate::agent_tool::format_outcome(&outcome),
            };
            for sink in sinks {
                sink(&reply);
            }
        }
    }
}

/// The model-side SendMessage path: the same delivery as a message the user
/// types in the agent's view (queued after its current tool calls, or
/// resuming it with its history when it has finished).
struct SessionMessenger(Arc<AgentSession>);

impl AgentMessenger for SessionMessenger {
    fn send_message(&self, text: &str, origin: MessageOrigin) -> Result<SendOutcome, String> {
        let queued_for_slot = self
            .0
            .registry
            .get(self.0.id())
            .is_some_and(|e| matches!(e.activity, claurst_core::agent_registry::AgentActivity::QueuedForSlot { .. }));
        let waits_for_slot = self.0.waits_for_slot();
        match self.0.deliver_with_reply(text, DeliveryMode::Queued, origin.reply) {
            Delivery::Queued | Delivery::SentNow if queued_for_slot => Ok(SendOutcome::QueuedForSlot),
            Delivery::Queued | Delivery::SentNow => Ok(SendOutcome::Queued),
            Delivery::Resumed if waits_for_slot => Ok(SendOutcome::ResumedWaitingForSlot),
            Delivery::Resumed => Ok(SendOutcome::Resumed),
            Delivery::AfterStop => Ok(SendOutcome::AfterStop),
            Delivery::Refused(reason) => Err(reason),
        }
    }

    /// The model history (measured by the run when it ended) plus the
    /// display transcript. Cheap: nothing is serialized here.
    fn retained_bytes(&self) -> usize {
        self.0.history_bytes.load(std::sync::atomic::Ordering::Relaxed)
            + self.0.transcript.lock().bytes()
    }
}

/// Clears `running` if a run's future is dropped before it ended normally,
/// and drops input queued for the (now stopped) agent.
struct RunningGuard {
    session: Arc<AgentSession>,
    armed: bool,
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // The run's future was dropped (its parent was cancelled): the agent
        // was stopped. What was queued before is dropped; a message sent
        // while it was stopping still resumes it. The run may not have
        // recorded its end yet (dropped while ending): a resume must then
        // take the still-running entry over.
        self.session.state.lock().dropped_unfinished = true;
        self.session.end_run(true);
    }
}
