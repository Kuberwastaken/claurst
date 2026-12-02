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
    scope_agent, AgentKind, AgentRegistry, AgentSpec, AgentStatus, MESSAGED_RETENTION,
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
        })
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
        let mut state = self.state.lock();
        if state.running {
            self.queue.push(
                QueuedCommand::InjectUserMessage(text.to_string()),
                CommandPriority::Normal,
            );
            self.registry.extend_retention(self.id(), MESSAGED_RETENTION);
            if mode == DeliveryMode::Now {
                if let Some(token) = state.turn_token.as_ref() {
                    token.cancel();
                    return Delivery::SentNow;
                }
            }
            return Delivery::Queued;
        }
        let Some(context) = self.resume.lock().clone() else {
            return Delivery::Refused(format!(
                "{} cannot be resumed (it never started a run)",
                self.name()
            ));
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return Delivery::Refused("no async runtime to resume the agent on".to_string());
        };
        self.queue.push(
            QueuedCommand::InjectUserMessage(text.to_string()),
            CommandPriority::Normal,
        );
        self.registry.extend_retention(self.id(), MESSAGED_RETENTION);
        state.running = true;
        drop(state);
        runtime.spawn(self.clone().resume_run(context));
        Delivery::Resumed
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
        self.state.lock().running = true;
        // If this future is dropped (parent cancel, TeamDelete), the session
        // must not stay "running", or no message could resume it.
        let mut guard = RunningGuard {
            session: self.clone(),
            armed: true,
        };
        let outcome = self.drive(&context, &run, &agent_token).await;
        let text = crate::agent_tool::format_outcome(&outcome);
        run.finish(status_for_outcome(&outcome), &text).await;
        if let Some((root, worktree)) = &context.worktree {
            crate::agent_tool::remove_worktree(root, worktree).await;
        }
        guard.armed = false;
        self.end_run(&agent_token);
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
            // Between turns with input queued: briefly "waiting", then the
            // loop runs again and delivers it at its first step.
            self.set_status(AgentStatus::Waiting);
            self.set_status(AgentStatus::Running);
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

    /// The run recorded its end. Under the lock: if the agent was stopped,
    /// drop what is still queued; if a message is waiting, start the resume
    /// now (still "running", so no second resume can start); else idle.
    fn end_run(self: &Arc<Self>, agent_token: &CancellationToken) {
        let mut state = self.state.lock();
        state.turn_token = None;
        if agent_token.is_cancelled() {
            let dropped = self.queue.drain().len();
            if dropped > 0 {
                self.transcript.note(
                    format!("{dropped} queued message(s) not delivered: the agent was stopped"),
                    NoteKind::Warning,
                );
            }
        }
        let context = self.resume.lock().clone();
        let runtime = tokio::runtime::Handle::try_current().ok();
        match (self.queue.is_empty(), context, runtime) {
            (false, Some(context), Some(runtime)) => {
                // Stay "running": the resume takes over.
                drop(state);
                runtime.spawn(self.clone().resume_run(context));
            }
            _ => state.running = false,
        }
    }

    /// A resumed run: same id, same tracker, same transcript, history kept.
    /// Runs detached (the parent already has the first result), so a sync
    /// agent is shown as a background agent from now on. It gets a fresh
    /// stop token: the turn that started the agent may be long over.
    async fn resume_run(self: Arc<Self>, context: Arc<ResumeContext>) {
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
                        })
                    }
                }
            }
            _ => context,
        };
        let (run, reregistered) = AgentRun::resume(
            self.registry.clone(),
            self.spec.clone(),
            self.cost_tracker.clone(),
            Some(self.transcript.clone()),
        );
        if reregistered {
            self.attach();
        }
        self.registry.extend_retention(self.id(), MESSAGED_RETENTION);
        if self.registry.get(self.id()).is_some_and(|e| e.kind == AgentKind::Sync) {
            self.registry.update(self.id(), |e| e.kind = AgentKind::Background);
        }
        let token = CancellationToken::new();
        run.set_cancel_token(token.clone());
        let id = self.id().to_string();
        let outcome = scope_agent(id.clone(), self.clone().run_to_end(context, run, token)).await;
        // A background agent's monitor entry gets the new result too.
        let tasks = claurst_core::tasks::global_registry();
        if tasks.get(&id).is_some() {
            tasks.append_output(&id, &crate::agent_tool::format_outcome(&outcome));
        }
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
        let mut state = self.session.state.lock();
        state.turn_token = None;
        state.running = false;
        // The run's future was dropped (its parent was cancelled): the agent
        // was stopped, so nothing queued is delivered.
        let dropped = self.session.queue.drain().len();
        if dropped > 0 {
            self.session.transcript.note(
                format!("{dropped} queued message(s) not delivered: the agent was stopped"),
                NoteKind::Warning,
            );
        }
    }
}
