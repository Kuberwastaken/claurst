//! Live registry of every sub-agent the session is running.
//!
//! One [`AgentEntry`] per agent, for synchronous sub-agents, background
//! sub-agents and team members alike. The query layer registers an agent when
//! it starts, feeds it progress (current activity, turns, token usage) while
//! its loop runs and marks it finished when the loop returns. Finished entries
//! stay visible for [`DEFAULT_RETENTION`] and are then pruned.
//!
//! Consumers (the TUI agent panel, the `/agents` menu) either read snapshots
//! ([`AgentRegistry::visible`], [`AgentRegistry::tree`]) or subscribe to
//! change notifications ([`AgentRegistry::subscribe`]).
//!
//! Extension points for later work live on [`AgentHandles`]: the cancel token
//! (stop one agent), an input-queue handle (message one agent) and a
//! transcript handle (open one agent's live conversation). The registry only
//! stores and hands them out; the crates that own those types attach them.

use crate::cost::CostTracker;
use chrono::{DateTime, Duration, Utc};
use parking_lot::RwLock;
use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;

/// How long a finished agent stays visible before it is pruned.
pub const DEFAULT_RETENTION: Duration = Duration::seconds(30);

/// Extra time a finished agent stays visible (and resumable) once the user
/// has messaged it: "stays longer if messaged". Added on top of the
/// registry's retention, counted from the end of the agent's latest run.
pub const MESSAGED_RETENTION: Duration = Duration::minutes(5);

/// Capacity of the change-notification channel. A subscriber that falls
/// further behind than this sees `RecvError::Lagged` and should re-read a
/// snapshot.
const EVENT_CAPACITY: usize = 1024;

/// Finished agents kept after they were pruned from the live registry, for
/// the `/tasks` list ("they stay in /tasks"), newest first.
pub const HISTORY_CAPACITY: usize = 100;

/// Of the [`HISTORY_CAPACITY`] pruned agents, the newest this many keep
/// their handles (transcript, session, messenger), so `/tasks` can still open
/// their conversation and a message can resume them. Older history rows keep
/// only their summary. Handles are also dropped, oldest first, once the
/// kept rows together hold more than [`HISTORY_HANDLES_MAX_BYTES`].
pub const HISTORY_WITH_HANDLES: usize = 16;

/// What history rows that keep their handles may hold in total: the kept
/// agents' model histories and transcripts (see
/// [`AgentMessenger::retained_bytes`]). Rows past it, oldest first, keep only
/// their summary (they can no longer be opened or resumed from `/tasks`).
/// A single agent bigger than this keeps no handles once it leaves the panel.
pub const HISTORY_HANDLES_MAX_BYTES: usize = 8 * 1024 * 1024;

/// Source of run generations (see [`AgentEntry::generation`]); unique for
/// the process, so a re-registered entry never reuses an old generation.
static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_generation() -> u64 {
    NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// How an agent was started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentKind {
    /// `Agent` tool call the parent waits on.
    Sync,
    /// `Agent` tool call with `run_in_background: true`.
    Background,
    /// Member of a `TeamCreate` team.
    Team,
}

/// Lifecycle state of an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentStatus {
    /// The agent's loop is running.
    Running,
    /// Between turns with queued input waiting to be delivered.
    Waiting,
    /// Finished normally.
    Done,
    /// Finished with an error (the reason is kept).
    Failed(String),
    /// Cancelled before it finished.
    Stopped,
}

impl AgentStatus {
    /// `true` once the agent has ended (done, failed or stopped).
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Done | Self::Failed(_) | Self::Stopped)
    }

    /// Short lowercase label: `running`, `waiting`, `done`, `failed`, `stopped`.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Done => "done",
            Self::Failed(_) => "failed",
            Self::Stopped => "stopped",
        }
    }
}

impl std::fmt::Display for AgentStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Failed(reason) if !reason.is_empty() => write!(f, "failed: {reason}"),
            other => f.write_str(other.label()),
        }
    }
}

/// What a running agent is doing right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentActivity {
    /// Registered, first model request not answered yet.
    Starting,
    /// Waiting on the model (request in flight or thinking tokens streaming).
    Thinking,
    /// Streaming reply text.
    Responding,
    /// Running a tool.
    Tool(String),
    /// A model request failed and is being retried.
    Retrying { attempt: u32, max_attempts: u32 },
    /// Waiting for input (between turns).
    WaitingForInput,
    /// Not started yet: waiting for one of the `limit` executor slots
    /// (managed-agents `max_concurrent_executors`).
    QueuedForSlot { limit: u32 },
    /// The loop has returned.
    Finished,
}

impl std::fmt::Display for AgentActivity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Starting => f.write_str("starting"),
            Self::Thinking => f.write_str("thinking"),
            Self::Responding => f.write_str("responding"),
            Self::Tool(name) => f.write_str(name),
            Self::Retrying {
                attempt,
                max_attempts,
            } => write!(f, "retrying {attempt}/{max_attempts}"),
            Self::WaitingForInput => f.write_str("waiting for input"),
            Self::QueuedForSlot { limit } => write!(f, "queued: {limit} running at most"),
            Self::Finished => f.write_str("finished"),
        }
    }
}

/// Token usage and cost of one agent, read live from its own cost tracker.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AgentUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub cost_usd: f64,
}

impl AgentUsage {
    /// All tokens the agent consumed and produced.
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens + self.cache_creation_tokens + self.cache_read_tokens
    }

    fn from_tracker(tracker: &CostTracker) -> Self {
        Self {
            input_tokens: tracker.input_tokens(),
            output_tokens: tracker.output_tokens(),
            cache_creation_tokens: tracker.cache_creation_tokens(),
            cache_read_tokens: tracker.cache_read_tokens(),
            cost_usd: tracker.total_cost_usd(),
        }
    }
}

/// A type-erased shared handle stored on an entry (see [`AgentHandles`]).
pub type AgentHandle = Arc<dyn Any + Send + Sync>;

/// The answer of an agent that a model message resumed (see
/// [`MessageOrigin::reply`]).
#[derive(Debug, Clone)]
pub struct AgentReply {
    pub agent_id: String,
    pub name: String,
    /// How the resumed run ended.
    pub status: AgentStatus,
    /// Its final text.
    pub text: String,
}

/// Receives the answer of an agent resumed by a model message, when that
/// resumed run ends.
pub type ReplySink = Arc<dyn Fn(&AgentReply) + Send + Sync>;

/// Who sent a model-side message (SendMessage) and where the answer goes if
/// the message resumes the agent.
#[derive(Clone, Default)]
pub struct MessageOrigin {
    /// The sending agent; `None`: the main session.
    pub sender_id: Option<String>,
    /// Called with the resumed run's answer (a completion notice to the
    /// main model, or a message into the sending agent's queue).
    pub reply: Option<ReplySink>,
}

/// How a message was delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    /// The agent is running: it gets the message after its current tool
    /// calls.
    Queued,
    /// The agent waits for an executor slot: it gets the message in its
    /// first request once it starts.
    QueuedForSlot,
    /// The agent had finished: it was resumed with its history and the
    /// message.
    Resumed,
    /// Resumed, but all executor slots are taken: it waits for one first.
    ResumedWaitingForSlot,
    /// The agent is being stopped: it resumes with the message once it has
    /// stopped.
    AfterStop,
}

impl SendOutcome {
    /// `true` when the message (re)starts a finished agent.
    pub fn resumes(self) -> bool {
        matches!(self, Self::Resumed | Self::ResumedWaitingForSlot | Self::AfterStop)
    }
}

/// Delivers a message to one agent: the same delivery the user's messages
/// get (queued after its current tool calls, or resuming it with its
/// history once it finished). Implemented by the query crate's agent
/// session and attached to the entry, so tools (the model-side
/// SendMessage) can reach agents without depending on the query crate.
pub trait AgentMessenger: Send + Sync {
    /// Send `text` to the agent on behalf of `origin`. `Ok` says how it was
    /// delivered; `Err` says why nothing was sent.
    fn send_message(&self, text: &str, origin: MessageOrigin) -> Result<SendOutcome, String>;

    /// About how many bytes the agent's kept conversation holds (its model
    /// history and transcript); used to bound the history of agents that
    /// left the panel ([`HISTORY_HANDLES_MAX_BYTES`]). Default: 0.
    fn retained_bytes(&self) -> usize {
        0
    }
}

/// Live control handles for one agent. The registry stores them and hands
/// them out; it never interprets the input-queue or transcript handles, so
/// the crates that own those types (query, tui) can attach them without the
/// core crate depending on them.
#[derive(Clone, Default)]
pub struct AgentHandles {
    /// Cancels this agent's loop (and its children, by token parenting).
    pub cancel_token: Option<CancellationToken>,
    /// Queue that delivers user input to this agent's loop.
    pub input_queue: Option<AgentHandle>,
    /// Store of this agent's conversation for a live transcript view.
    pub transcript: Option<AgentHandle>,
    /// The agent's conversation driver (full history, resume, interrupt).
    pub session: Option<AgentHandle>,
    /// Delivers messages to the agent (the model-side SendMessage path).
    pub messenger: Option<Arc<dyn AgentMessenger>>,
}

impl std::fmt::Debug for AgentHandles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentHandles")
            .field("cancel_token", &self.cancel_token.is_some())
            .field("input_queue", &self.input_queue.is_some())
            .field("transcript", &self.transcript.is_some())
            .field("session", &self.session.is_some())
            .field("messenger", &self.messenger.is_some())
            .finish()
    }
}

/// Everything needed to register a new agent.
#[derive(Debug, Clone)]
pub struct AgentSpec {
    /// Unique id (the background task id / team member id when there is one).
    pub id: String,
    /// Display name.
    pub name: String,
    pub kind: AgentKind,
    /// Id of the agent that started this one, if it was started by an agent.
    pub parent_id: Option<String>,
    /// Team the agent belongs to.
    pub team_id: Option<String>,
    /// Model the agent runs on (may be filled in later via `update`).
    pub model: String,
}

impl AgentSpec {
    pub fn new(id: impl Into<String>, name: impl Into<String>, kind: AgentKind) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            kind,
            parent_id: None,
            team_id: None,
            model: String::new(),
        }
    }

    pub fn parent(mut self, parent_id: Option<String>) -> Self {
        self.parent_id = parent_id;
        self
    }

    pub fn team(mut self, team_id: impl Into<String>) -> Self {
        self.team_id = Some(team_id.into());
        self
    }

    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }
}

/// One agent's live state.
#[derive(Debug, Clone)]
pub struct AgentEntry {
    pub id: String,
    pub name: String,
    pub kind: AgentKind,
    pub parent_id: Option<String>,
    pub team_id: Option<String>,
    pub model: String,
    pub status: AgentStatus,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub activity: AgentActivity,
    /// Model responses received so far.
    pub turns: u32,
    /// Tool calls started so far.
    pub tool_calls: u32,
    /// Last line of the agent's final result (set when it finishes).
    pub result_preview: Option<String>,
    /// The agent's own usage counter (fed by its loop, see
    /// [`CostTracker::child_of`]).
    pub cost_tracker: Arc<CostTracker>,
    pub handles: AgentHandles,
    /// Extra visibility after the end on top of the registry retention
    /// (set when the user messages the agent, see [`MESSAGED_RETENTION`]).
    pub retention_extension: Duration,
    /// Run generation: changes every time a new run takes the entry over
    /// (registered, reopened for a resume, or adopted by a resume while the
    /// old run was still recording its end). A run ends the entry only
    /// through [`AgentRegistry::finish_run`] with its own generation, so a
    /// late end from a replaced run can never end its successor.
    pub generation: u64,
}

impl AgentEntry {
    /// Current token usage and cost.
    pub fn usage(&self) -> AgentUsage {
        AgentUsage::from_tracker(&self.cost_tracker)
    }

    /// Time the agent has run: until now while running, until it ended after.
    pub fn elapsed(&self, now: DateTime<Utc>) -> Duration {
        let end = self.ended_at.unwrap_or(now);
        (end - self.started_at).max(Duration::zero())
    }

    /// `true` while the entry should be shown: running, or ended less than
    /// `retention` (plus the entry's own extension) ago.
    pub fn is_visible(&self, now: DateTime<Utc>, retention: Duration) -> bool {
        match self.ended_at {
            Some(ended) if self.status.is_terminal() => {
                now < ended + retention + self.retention_extension
            }
            _ => true,
        }
    }
}

/// One row of [`AgentRegistry::tree`]: an entry with its nesting depth and
/// how many direct children it has.
#[derive(Debug, Clone)]
pub struct AgentTreeRow {
    pub entry: AgentEntry,
    pub depth: usize,
    pub child_count: usize,
}

/// Change notification sent to [`AgentRegistry::subscribe`] receivers.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentRegistryEvent {
    Registered { id: String },
    Updated { id: String },
    Finished { id: String, status: AgentStatus },
    Removed { id: String, status: AgentStatus },
    /// A finished agent runs again (it was messaged); same id, same entry.
    Resumed { id: String },
    /// A finished agent was dismissed from the panel by the user.
    Dismissed { id: String },
}

/// Thread-safe registry of live agents.
pub struct AgentRegistry {
    entries: RwLock<HashMap<String, AgentEntry>>,
    /// Finished agents pruned from `entries`, newest first (see
    /// [`HISTORY_CAPACITY`]).
    history: RwLock<std::collections::VecDeque<(AgentEntry, usize)>>,
    events: broadcast::Sender<AgentRegistryEvent>,
    retention: Duration,
}

impl AgentRegistry {
    /// An empty registry with the given retention for finished agents.
    pub fn new(retention: Duration) -> Self {
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        Self {
            entries: RwLock::new(HashMap::new()),
            history: RwLock::new(std::collections::VecDeque::new()),
            events,
            retention,
        }
    }

    /// Retention applied to finished agents.
    pub fn retention(&self) -> Duration {
        self.retention
    }

    /// Receive change notifications from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<AgentRegistryEvent> {
        self.events.subscribe()
    }

    fn emit(&self, event: AgentRegistryEvent) {
        // No receivers is fine: nobody is watching.
        let _ = self.events.send(event);
    }

    /// Register a running agent whose usage feeds `cost_tracker`. Re-using an
    /// id replaces the old entry. Expired entries are pruned first so a
    /// registry nobody prunes (headless runs) stays bounded.
    pub fn register(&self, spec: AgentSpec, cost_tracker: Arc<CostTracker>) -> String {
        self.register_at(spec, cost_tracker, Utc::now())
    }

    /// [`register`](Self::register), returning the new entry's run
    /// generation (for [`finish_run`](Self::finish_run)).
    pub fn register_run(&self, spec: AgentSpec, cost_tracker: Arc<CostTracker>) -> u64 {
        self.register_entry(spec, cost_tracker, Utc::now()).1
    }

    /// [`register`](Self::register) with an explicit start time.
    pub fn register_at(
        &self,
        spec: AgentSpec,
        cost_tracker: Arc<CostTracker>,
        now: DateTime<Utc>,
    ) -> String {
        self.register_entry(spec, cost_tracker, now).0
    }

    fn register_entry(
        &self,
        spec: AgentSpec,
        cost_tracker: Arc<CostTracker>,
        now: DateTime<Utc>,
    ) -> (String, u64) {
        self.prune_expired(now);
        let id = spec.id.clone();
        // Live again (e.g. a pruned agent resumed): no longer history.
        self.history.write().retain(|(e, _)| e.id != id);
        // Ids are unique (UUIDs, `agent-<i>@<team>` with unique team
        // names); should one be reused, the old entry is announced as
        // removed so subscribers do not keep a stale row.
        if let Some(old) = self.entries.write().remove(&id) {
            self.emit(AgentRegistryEvent::Removed {
                id: id.clone(),
                status: old.status,
            });
        }
        let entry = AgentEntry {
            id: spec.id,
            name: spec.name,
            kind: spec.kind,
            parent_id: spec.parent_id,
            team_id: spec.team_id,
            model: spec.model,
            status: AgentStatus::Running,
            started_at: now,
            ended_at: None,
            activity: AgentActivity::Starting,
            turns: 0,
            tool_calls: 0,
            result_preview: None,
            cost_tracker,
            handles: AgentHandles::default(),
            retention_extension: Duration::zero(),
            generation: next_generation(),
        };
        let generation = entry.generation;
        self.entries.write().insert(id.clone(), entry);
        self.emit(AgentRegistryEvent::Registered { id: id.clone() });
        (id, generation)
    }

    /// The entry's current run generation.
    pub fn generation(&self, id: &str) -> Option<u64> {
        self.entries.read().get(id).map(|e| e.generation)
    }

    /// Apply `f` to a live entry's progress fields and notify subscribers.
    /// Returns `false` (and does nothing) when the id is unknown or the
    /// agent already ended, so a late progress event can never revive a
    /// finished agent. Ending an agent goes through [`finish`](Self::finish)
    /// and status changes through [`set_status`](Self::set_status): a
    /// status or end time changed by `f` is put back, so an entry can never
    /// be terminal without an end time (it would never expire).
    pub fn update(&self, id: &str, f: impl FnOnce(&mut AgentEntry)) -> bool {
        let changed = {
            let mut entries = self.entries.write();
            match entries.get_mut(id) {
                Some(entry) if !entry.status.is_terminal() => {
                    let status = entry.status.clone();
                    let ended_at = entry.ended_at;
                    f(entry);
                    if entry.status != status || entry.ended_at != ended_at {
                        tracing::warn!(
                            agent_id = id,
                            "AgentRegistry::update may not change status or end time; use set_status/finish"
                        );
                        entry.status = status;
                        entry.ended_at = ended_at;
                    }
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.emit(AgentRegistryEvent::Updated { id: id.to_string() });
        }
        changed
    }

    /// Move a live agent between the non-terminal states (running /
    /// waiting). Terminal states go through [`finish`](Self::finish);
    /// returns `false` for them, for unknown ids and for ended agents.
    pub fn set_status(&self, id: &str, status: AgentStatus) -> bool {
        if status.is_terminal() {
            return false;
        }
        let changed = {
            let mut entries = self.entries.write();
            match entries.get_mut(id) {
                Some(entry) if !entry.status.is_terminal() => {
                    entry.status = status;
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.emit(AgentRegistryEvent::Updated { id: id.to_string() });
        }
        changed
    }

    /// Set the current activity; notifies only when it actually changed.
    pub fn set_activity(&self, id: &str, activity: AgentActivity) -> bool {
        let unchanged = self
            .entries
            .read()
            .get(id)
            .is_some_and(|e| e.activity == activity);
        if unchanged {
            return false;
        }
        self.update(id, |e| e.activity = activity)
    }

    /// Mark an agent ended. The first call wins: a later call (for example
    /// the loop returning after an external stop already marked it) is a
    /// no-op and returns `false`.
    pub fn finish(&self, id: &str, status: AgentStatus, result_preview: Option<String>) -> bool {
        self.finish_at(id, status, result_preview, Utc::now())
    }

    /// [`finish`](Self::finish) with an explicit end time.
    pub fn finish_at(
        &self,
        id: &str,
        status: AgentStatus,
        result_preview: Option<String>,
        now: DateTime<Utc>,
    ) -> bool {
        self.finish_entry(id, None, status, result_preview, now)
    }

    /// [`finish`](Self::finish) for one run: only when the entry still
    /// belongs to that run (its [`generation`](AgentEntry::generation) is
    /// `generation`). A run replaced by a resume (the entry was reopened or
    /// adopted with a new generation) can no longer end the entry, so its
    /// late end never marks the resumed run ended.
    pub fn finish_run(
        &self,
        id: &str,
        generation: u64,
        status: AgentStatus,
        result_preview: Option<String>,
    ) -> bool {
        self.finish_entry(id, Some(generation), status, result_preview, Utc::now())
    }

    fn finish_entry(
        &self,
        id: &str,
        generation: Option<u64>,
        status: AgentStatus,
        result_preview: Option<String>,
        now: DateTime<Utc>,
    ) -> bool {
        // A non-terminal status is not an end.
        if !status.is_terminal() {
            return false;
        }
        let finished = {
            let mut entries = self.entries.write();
            match entries.get_mut(id) {
                Some(entry)
                    if !entry.status.is_terminal()
                        && generation.is_none_or(|g| g == entry.generation) =>
                {
                    entry.status = status.clone();
                    entry.ended_at = Some(now);
                    entry.activity = AgentActivity::Finished;
                    entry.result_preview = result_preview;
                    true
                }
                _ => false,
            }
        };
        if finished {
            self.emit(AgentRegistryEvent::Finished {
                id: id.to_string(),
                status,
            });
        }
        finished
    }

    /// Run a finished agent again under the same id (it was messaged): the
    /// entry goes back to running with its counters, usage, handles and
    /// retention extension kept. Returns `false` for unknown ids and for
    /// agents that have not ended (a running agent needs no resume).
    pub fn reopen(&self, id: &str) -> bool {
        let reopened = {
            let mut entries = self.entries.write();
            match entries.get_mut(id) {
                Some(entry) if entry.status.is_terminal() => {
                    entry.status = AgentStatus::Running;
                    entry.ended_at = None;
                    entry.activity = AgentActivity::Starting;
                    entry.result_preview = None;
                    entry.generation = next_generation();
                    true
                }
                _ => false,
            }
        };
        if reopened {
            self.emit(AgentRegistryEvent::Resumed { id: id.to_string() });
        }
        reopened
    }

    /// [`reopen`](Self::reopen) and attach `token` as the agent's cancel
    /// token in the same step, so a stop issued right after the reopen
    /// always reaches the new run (never the old run's token). Returns
    /// `false` (and changes nothing) when the agent is unknown or running.
    pub fn reopen_with_cancel_token(&self, id: &str, token: CancellationToken) -> bool {
        let reopened = {
            let mut entries = self.entries.write();
            match entries.get_mut(id) {
                Some(entry) if entry.status.is_terminal() => {
                    entry.status = AgentStatus::Running;
                    entry.ended_at = None;
                    entry.activity = AgentActivity::Starting;
                    entry.result_preview = None;
                    entry.handles.cancel_token = Some(token);
                    entry.generation = next_generation();
                    true
                }
                _ => false,
            }
        };
        if reopened {
            self.emit(AgentRegistryEvent::Resumed { id: id.to_string() });
        }
        reopened
    }

    /// A resume takes over an entry that still reads running because the
    /// run before it has not recorded its end yet (its future was dropped
    /// while it was ending): attach `token` and start a new run generation
    /// in one step. The old run's end, when it lands, no longer matches the
    /// entry's generation and is ignored ([`finish_run`](Self::finish_run)),
    /// so it cannot mark the resumed run ended. Returns `false` for unknown
    /// ids and ended entries (those are reopened instead).
    pub fn adopt_with_cancel_token(&self, id: &str, token: CancellationToken) -> bool {
        let adopted = {
            let mut entries = self.entries.write();
            match entries.get_mut(id) {
                Some(entry) if !entry.status.is_terminal() => {
                    entry.handles.cancel_token = Some(token);
                    entry.generation = next_generation();
                    true
                }
                _ => false,
            }
        };
        if adopted {
            self.emit(AgentRegistryEvent::Resumed { id: id.to_string() });
        }
        adopted
    }

    /// Keep the agent visible (and resumable) for at least `extension`
    /// beyond the registry retention after its end. Never shortens an
    /// extension already granted. Returns `false` for unknown ids.
    pub fn extend_retention(&self, id: &str, extension: Duration) -> bool {
        let found = {
            let mut entries = self.entries.write();
            match entries.get_mut(id) {
                Some(entry) => {
                    entry.retention_extension = entry.retention_extension.max(extension);
                    true
                }
                None => false,
            }
        };
        if found {
            self.emit(AgentRegistryEvent::Updated { id: id.to_string() });
        }
        found
    }

    /// Stop one agent: cancel its token, which also stops the agents it
    /// started (their tokens are children of it). Siblings, the parent and
    /// the main session are not touched. The agent's loop then returns and
    /// its run marks the entry stopped. Returns `false` for unknown or
    /// already ended agents and for agents without a cancel token.
    pub fn cancel(&self, id: &str) -> bool {
        let token = {
            let entries = self.entries.read();
            match entries.get(id) {
                Some(entry) if !entry.status.is_terminal() => entry.handles.cancel_token.clone(),
                _ => None,
            }
        };
        match token {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    /// Remove a finished agent from the registry at once (the user
    /// dismissed its row). A running agent is not removed: stop it first.
    pub fn dismiss(&self, id: &str) -> bool {
        let removed = {
            let mut entries = self.entries.write();
            match entries.get(id) {
                Some(entry) if entry.status.is_terminal() => entries.remove(id).is_some(),
                _ => false,
            }
        };
        if removed {
            self.emit(AgentRegistryEvent::Dismissed { id: id.to_string() });
        }
        removed
    }

    /// Remove entries that ended more than the retention ago. Returns the
    /// removed entries and notifies subscribers of each.
    pub fn prune_expired(&self, now: DateTime<Utc>) -> Vec<AgentEntry> {
        let retention = self.retention;
        let removed: Vec<AgentEntry> = {
            let mut entries = self.entries.write();
            let expired: Vec<String> = entries
                .values()
                .filter(|e| !e.is_visible(now, retention))
                .map(|e| e.id.clone())
                .collect();
            expired.iter().filter_map(|id| entries.remove(id)).collect()
        };
        if !removed.is_empty() {
            // Sizes are measured once, outside the history lock.
            let sized: Vec<(AgentEntry, usize)> = removed
                .iter()
                .map(|entry| {
                    let bytes = entry
                        .handles
                        .messenger
                        .as_ref()
                        .map(|m| m.retained_bytes())
                        .unwrap_or(0);
                    (entry.clone(), bytes)
                })
                .collect();
            let mut history = self.history.write();
            for (entry, bytes) in sized {
                history.retain(|(e, _)| e.id != entry.id);
                history.push_front((entry, bytes));
            }
            history.truncate(HISTORY_CAPACITY);
            // Newest first: handles while both the count and the byte budget
            // allow; summaries only after that.
            let mut kept_bytes = 0usize;
            for (index, (old, bytes)) in history.iter_mut().enumerate() {
                let fits = index < HISTORY_WITH_HANDLES
                    && kept_bytes.saturating_add(*bytes) <= HISTORY_HANDLES_MAX_BYTES;
                if fits {
                    kept_bytes += *bytes;
                } else {
                    old.handles = AgentHandles::default();
                    *bytes = 0;
                }
            }
        }
        for entry in &removed {
            self.emit(AgentRegistryEvent::Removed {
                id: entry.id.clone(),
                status: entry.status.clone(),
            });
        }
        removed
    }

    /// Look up one entry.
    pub fn get(&self, id: &str) -> Option<AgentEntry> {
        self.entries.read().get(id).cloned()
    }

    /// Every entry (including expired ones not pruned yet), oldest first.
    pub fn snapshot(&self) -> Vec<AgentEntry> {
        let mut all: Vec<AgentEntry> = self.entries.read().values().cloned().collect();
        all.sort_by(|a, b| a.started_at.cmp(&b.started_at).then_with(|| a.id.cmp(&b.id)));
        all
    }

    /// Entries that should be shown at `now`, oldest first.
    pub fn visible(&self, now: DateTime<Utc>) -> Vec<AgentEntry> {
        let retention = self.retention;
        let mut shown = self.snapshot();
        shown.retain(|e| e.is_visible(now, retention));
        shown
    }

    /// Number of agents still running (or waiting).
    pub fn running_count(&self) -> usize {
        self.entries
            .read()
            .values()
            .filter(|e| !e.status.is_terminal())
            .count()
    }

    /// Visible entries in tree order: each root (oldest first) followed by
    /// its descendants depth-first. An entry whose parent is not visible is
    /// shown as a root.
    pub fn tree(&self, now: DateTime<Utc>) -> Vec<AgentTreeRow> {
        build_tree(self.visible(now))
    }

    /// Attach the cancel token that stops this agent.
    pub fn set_cancel_token(&self, id: &str, token: CancellationToken) -> bool {
        self.set_handle(id, |h| h.cancel_token = Some(token))
    }

    /// The agent's cancel token, if one was attached.
    pub fn cancel_token(&self, id: &str) -> Option<CancellationToken> {
        self.entries
            .read()
            .get(id)
            .and_then(|e| e.handles.cancel_token.clone())
    }

    /// Attach the agent's input-queue handle.
    pub fn set_input_queue(&self, id: &str, handle: AgentHandle) -> bool {
        self.set_handle(id, |h| h.input_queue = Some(handle))
    }

    /// The handles of a live entry, else of a history row (an agent that
    /// left the panel can still be opened and messaged from `/tasks`).
    fn handles_of(&self, id: &str) -> Option<AgentHandles> {
        if let Some(entry) = self.entries.read().get(id) {
            return Some(entry.handles.clone());
        }
        self.history
            .read()
            .iter()
            .find(|(e, _)| e.id == id)
            .map(|(e, _)| e.handles.clone())
    }

    /// The agent's input-queue handle, downcast to its concrete type.
    pub fn input_queue<T: Any + Send + Sync>(&self, id: &str) -> Option<Arc<T>> {
        let handle = self.handles_of(id)?.input_queue?;
        handle.downcast::<T>().ok()
    }

    /// Attach the agent's transcript handle.
    pub fn set_transcript(&self, id: &str, handle: AgentHandle) -> bool {
        self.set_handle(id, |h| h.transcript = Some(handle))
    }

    /// The agent's transcript handle, downcast to its concrete type.
    pub fn transcript<T: Any + Send + Sync>(&self, id: &str) -> Option<Arc<T>> {
        let handle = self.handles_of(id)?.transcript?;
        handle.downcast::<T>().ok()
    }

    /// Attach the agent's conversation driver (resume / interrupt).
    pub fn set_session(&self, id: &str, handle: AgentHandle) -> bool {
        self.set_handle(id, |h| h.session = Some(handle))
    }

    /// The agent's conversation driver, downcast to its concrete type.
    pub fn session<T: Any + Send + Sync>(&self, id: &str) -> Option<Arc<T>> {
        let handle = self.handles_of(id)?.session?;
        handle.downcast::<T>().ok()
    }

    /// Attach the agent's message delivery (see [`AgentMessenger`]).
    pub fn set_messenger(&self, id: &str, messenger: Arc<dyn AgentMessenger>) -> bool {
        self.set_handle(id, |h| h.messenger = Some(messenger))
    }

    /// The agent's message delivery, if attached.
    pub fn messenger(&self, id: &str) -> Option<Arc<dyn AgentMessenger>> {
        self.handles_of(id)?.messenger
    }

    /// Finished agents that left the live registry (pruned after their
    /// retention), newest first. Bounded by [`HISTORY_CAPACITY`].
    pub fn history(&self) -> Vec<AgentEntry> {
        self.history.read().iter().map(|(e, _)| e.clone()).collect()
    }

    /// Every agent the session knows: the live registry (running, and
    /// finished ones not pruned yet) and the history, without duplicates.
    /// For `/tasks` and for resolving agent names.
    pub fn known(&self) -> Vec<AgentEntry> {
        let mut all = self.snapshot();
        let live: std::collections::HashSet<String> = all.iter().map(|e| e.id.clone()).collect();
        all.extend(self.history().into_iter().filter(|e| !live.contains(&e.id)));
        all
    }

    /// Look up a live entry, else a history row.
    pub fn get_known(&self, id: &str) -> Option<AgentEntry> {
        self.get(id)
            .or_else(|| {
                self.history
                    .read()
                    .iter()
                    .find(|(e, _)| e.id == id)
                    .map(|(e, _)| e.clone())
            })
    }

    /// Remove a history row (the user dismissed it in `/tasks`). Returns
    /// `false` when no history row has that id.
    pub fn forget(&self, id: &str) -> bool {
        let removed = {
            let mut history = self.history.write();
            let before = history.len();
            history.retain(|(e, _)| e.id != id);
            history.len() != before
        };
        if removed {
            self.emit(AgentRegistryEvent::Dismissed { id: id.to_string() });
        }
        removed
    }

    /// Handles stay settable after the agent ended (a finished agent's
    /// transcript is still worth opening), unlike progress fields.
    fn set_handle(&self, id: &str, f: impl FnOnce(&mut AgentHandles)) -> bool {
        let found = {
            let mut entries = self.entries.write();
            match entries.get_mut(id) {
                Some(entry) => {
                    f(&mut entry.handles);
                    true
                }
                None => false,
            }
        };
        if found {
            self.emit(AgentRegistryEvent::Updated { id: id.to_string() });
        }
        found
    }
}

impl Default for AgentRegistry {
    fn default() -> Self {
        Self::new(DEFAULT_RETENTION)
    }
}

/// Order `entries` as a tree (see [`AgentRegistry::tree`]).
pub fn build_tree(mut entries: Vec<AgentEntry>) -> Vec<AgentTreeRow> {
    entries.sort_by(|a, b| a.started_at.cmp(&b.started_at).then_with(|| a.id.cmp(&b.id)));
    let present: std::collections::HashSet<&str> = entries.iter().map(|e| e.id.as_str()).collect();
    let mut children: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut roots: Vec<usize> = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        match e.parent_id.as_deref() {
            Some(parent) if parent != e.id && present.contains(parent) => {
                children.entry(parent).or_default().push(i)
            }
            _ => roots.push(i),
        }
    }
    let mut out = Vec::with_capacity(entries.len());
    let mut visited = vec![false; entries.len()];
    // Explicit stack instead of recursion; children pushed in reverse so
    // they pop oldest first.
    let mut stack: Vec<(usize, usize)> = roots.iter().rev().map(|&i| (i, 0)).collect();
    while let Some((i, depth)) = stack.pop() {
        if visited[i] {
            continue;
        }
        visited[i] = true;
        let kids = children.get(entries[i].id.as_str()).cloned().unwrap_or_default();
        out.push(AgentTreeRow {
            entry: entries[i].clone(),
            depth,
            child_count: kids.len(),
        });
        for &k in kids.iter().rev() {
            stack.push((k, depth + 1));
        }
    }
    // A parent cycle has no root; show such entries flat rather than lose them.
    for (i, e) in entries.iter().enumerate() {
        if !visited[i] {
            out.push(AgentTreeRow {
                entry: e.clone(),
                depth: 0,
                child_count: 0,
            });
        }
    }
    out
}

/// The process-wide registry every agent spawner reports to.
static GLOBAL_AGENT_REGISTRY: once_cell::sync::Lazy<Arc<AgentRegistry>> =
    once_cell::sync::Lazy::new(|| Arc::new(AgentRegistry::default()));

/// Return the process-wide [`AgentRegistry`].
pub fn global_agent_registry() -> Arc<AgentRegistry> {
    GLOBAL_AGENT_REGISTRY.clone()
}

tokio::task_local! {
    static CURRENT_AGENT_ID: String;
}

/// Id of the agent whose loop is running on this task, if any. Used to set
/// `parent_id` when an agent starts another agent.
pub fn current_agent_id() -> Option<String> {
    CURRENT_AGENT_ID.try_with(|id| id.clone()).ok()
}

/// Run `fut` as agent `id`: inside it [`current_agent_id`] returns `id`.
/// Tasks spawned from inside do not inherit it; capture the id first.
pub async fn scope_agent<F: Future>(id: String, fut: F) -> F::Output {
    CURRENT_AGENT_ID.scope(id, fut).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn reg() -> AgentRegistry {
        AgentRegistry::new(DEFAULT_RETENTION)
    }

    #[test]
    fn register_creates_running_entry() {
        let r = reg();
        let tracker = CostTracker::new();
        let id = r.register_at(
            AgentSpec::new("a1", "explore code", AgentKind::Background)
                .model("anthropic/claude-sonnet-4")
                .team("t1"),
            tracker,
            t0(),
        );
        assert_eq!(id, "a1");
        let e = r.get("a1").unwrap();
        assert_eq!(e.name, "explore code");
        assert_eq!(e.kind, AgentKind::Background);
        assert_eq!(e.status, AgentStatus::Running);
        assert_eq!(e.activity, AgentActivity::Starting);
        assert_eq!(e.model, "anthropic/claude-sonnet-4");
        assert_eq!(e.team_id.as_deref(), Some("t1"));
        assert_eq!(e.started_at, t0());
        assert!(e.ended_at.is_none());
        assert_eq!(r.running_count(), 1);
    }

    #[test]
    fn update_changes_live_entry_and_usage_reads_tracker() {
        let r = reg();
        let tracker = CostTracker::new();
        tracker.set_pricing(Some(crate::cost::ModelPricing::SONNET));
        r.register_at(AgentSpec::new("a", "x", AgentKind::Sync), tracker.clone(), t0());
        assert!(r.update("a", |e| e.turns += 1));
        assert!(r.set_activity("a", AgentActivity::Tool("Bash".into())));
        // Same activity again: no change, no notification.
        assert!(!r.set_activity("a", AgentActivity::Tool("Bash".into())));
        tracker.add_usage(1_000_000, 100_000, 0, 0);
        let e = r.get("a").unwrap();
        assert_eq!(e.turns, 1);
        assert_eq!(e.activity.to_string(), "Bash");
        let u = e.usage();
        assert_eq!(u.input_tokens, 1_000_000);
        assert_eq!(u.output_tokens, 100_000);
        assert_eq!(u.total_tokens(), 1_100_000);
        assert!((u.cost_usd - 4.5).abs() < 1e-9, "3.0 + 1.5 = {}", u.cost_usd);
        assert!(!r.update("missing", |e| e.turns += 1));
    }

    #[test]
    fn finish_is_first_wins_and_freezes_progress() {
        let r = reg();
        r.register_at(AgentSpec::new("a", "x", AgentKind::Background), CostTracker::new(), t0());
        let end = t0() + Duration::seconds(5);
        assert!(!r.finish_at("a", AgentStatus::Running, None, end), "non-terminal is not an end");
        assert!(r.finish_at("a", AgentStatus::Stopped, None, end));
        assert!(!r.finish_at("a", AgentStatus::Done, Some("late".into()), end));
        let e = r.get("a").unwrap();
        assert_eq!(e.status, AgentStatus::Stopped);
        assert_eq!(e.ended_at, Some(end));
        assert_eq!(e.activity, AgentActivity::Finished);
        assert_eq!(e.elapsed(end + Duration::seconds(100)), Duration::seconds(5));
        assert!(!r.update("a", |e| e.turns = 99), "ended agents take no progress");
        assert_eq!(r.get("a").unwrap().turns, 0);
        assert_eq!(r.running_count(), 0);
    }

    #[test]
    fn update_cannot_end_an_agent_and_set_status_is_non_terminal_only() {
        let r = reg();
        r.register_at(AgentSpec::new("a", "x", AgentKind::Background), CostTracker::new(), t0());
        // A closure that tries to end the agent keeps its other changes,
        // but the status and end time are put back.
        assert!(r.update("a", |e| {
            e.turns = 4;
            e.status = AgentStatus::Done;
        }));
        let e = r.get("a").unwrap();
        assert_eq!(e.status, AgentStatus::Running);
        assert!(e.ended_at.is_none());
        assert_eq!(e.turns, 4);

        assert!(r.set_status("a", AgentStatus::Waiting));
        assert_eq!(r.get("a").unwrap().status, AgentStatus::Waiting);
        assert!(!r.set_status("a", AgentStatus::Done), "ending goes through finish");
        assert!(r.set_status("a", AgentStatus::Running));
        r.finish_at("a", AgentStatus::Done, None, t0());
        assert!(!r.set_status("a", AgentStatus::Running), "ended agents stay ended");
        // The finished entry expires normally.
        assert_eq!(r.prune_expired(t0() + Duration::seconds(30)).len(), 1);
        assert!(!r.set_status("missing", AgentStatus::Waiting));
    }

    #[test]
    fn re_registering_an_id_announces_the_replaced_entry() {
        let r = reg();
        let mut rx = r.subscribe();
        r.register_at(AgentSpec::new("dup", "old", AgentKind::Sync), CostTracker::new(), t0());
        r.register_at(AgentSpec::new("dup", "new", AgentKind::Sync), CostTracker::new(), t0());
        let got: Vec<AgentRegistryEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(
            got,
            vec![
                AgentRegistryEvent::Registered { id: "dup".into() },
                AgentRegistryEvent::Removed {
                    id: "dup".into(),
                    status: AgentStatus::Running
                },
                AgentRegistryEvent::Registered { id: "dup".into() },
            ]
        );
        assert_eq!(r.get("dup").unwrap().name, "new");
        assert_eq!(r.snapshot().len(), 1);
    }

    #[test]
    fn retention_hides_then_prunes_after_30s() {
        let r = reg();
        r.register_at(AgentSpec::new("done", "d", AgentKind::Background), CostTracker::new(), t0());
        r.register_at(AgentSpec::new("live", "l", AgentKind::Background), CostTracker::new(), t0());
        let end = t0() + Duration::seconds(10);
        r.finish_at("done", AgentStatus::Done, Some("ok".into()), end);

        // 29.9 s after the end: still shown, nothing pruned.
        let before = end + Duration::milliseconds(29_900);
        assert_eq!(r.visible(before).len(), 2);
        assert!(r.prune_expired(before).is_empty());

        // 30 s after the end: hidden and pruned; the running one stays.
        let after = end + Duration::seconds(30);
        let shown: Vec<String> = r.visible(after).into_iter().map(|e| e.id).collect();
        assert_eq!(shown, vec!["live".to_string()]);
        let removed = r.prune_expired(after);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].id, "done");
        assert!(r.get("done").is_none());
        assert!(r.get("live").is_some());
        // Running agents never expire.
        assert!(r.prune_expired(after + Duration::days(1)).is_empty());
    }

    #[test]
    fn register_prunes_expired_entries() {
        let r = reg();
        r.register_at(AgentSpec::new("old", "o", AgentKind::Sync), CostTracker::new(), t0());
        r.finish_at("old", AgentStatus::Done, None, t0());
        r.register_at(
            AgentSpec::new("new", "n", AgentKind::Sync),
            CostTracker::new(),
            t0() + Duration::seconds(31),
        );
        assert!(r.get("old").is_none());
        assert_eq!(r.snapshot().len(), 1);
    }

    #[test]
    fn tree_nests_children_under_parents() {
        let r = reg();
        let s = |id: &str, parent: Option<&str>, secs: i64| {
            r.register_at(
                AgentSpec::new(id, id, AgentKind::Background).parent(parent.map(String::from)),
                CostTracker::new(),
                t0() + Duration::seconds(secs),
            );
        };
        s("root1", None, 0);
        s("root2", None, 1);
        s("child1b", Some("root1"), 3);
        s("child1a", Some("root1"), 2);
        s("grandchild", Some("child1a"), 4);
        s("orphan", Some("gone"), 5);
        let rows = r.tree(t0() + Duration::seconds(10));
        let got: Vec<(String, usize, usize)> = rows
            .iter()
            .map(|row| (row.entry.id.clone(), row.depth, row.child_count))
            .collect();
        assert_eq!(
            got,
            vec![
                ("root1".into(), 0, 2),
                ("child1a".into(), 1, 1),
                ("grandchild".into(), 2, 0),
                ("child1b".into(), 1, 0),
                ("root2".into(), 0, 0),
                ("orphan".into(), 0, 0),
            ]
        );
    }

    #[test]
    fn tree_survives_parent_cycles() {
        let r = reg();
        r.register_at(
            AgentSpec::new("a", "a", AgentKind::Sync).parent(Some("b".into())),
            CostTracker::new(),
            t0(),
        );
        r.register_at(
            AgentSpec::new("b", "b", AgentKind::Sync).parent(Some("a".into())),
            CostTracker::new(),
            t0(),
        );
        assert_eq!(r.tree(t0()).len(), 2);
    }

    #[test]
    fn subscription_sees_lifecycle_in_order() {
        let r = reg();
        let mut rx = r.subscribe();
        r.register_at(AgentSpec::new("a", "x", AgentKind::Team), CostTracker::new(), t0());
        r.set_activity("a", AgentActivity::Thinking);
        r.finish_at("a", AgentStatus::Done, None, t0());
        r.prune_expired(t0() + Duration::seconds(31));
        let mut got = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            got.push(ev);
        }
        assert_eq!(
            got,
            vec![
                AgentRegistryEvent::Registered { id: "a".into() },
                AgentRegistryEvent::Updated { id: "a".into() },
                AgentRegistryEvent::Finished {
                    id: "a".into(),
                    status: AgentStatus::Done
                },
                AgentRegistryEvent::Removed {
                    id: "a".into(),
                    status: AgentStatus::Done
                },
            ]
        );
    }

    #[test]
    fn handles_store_cancel_token_and_typed_slots() {
        #[derive(Debug, PartialEq)]
        struct Queue(u32);
        let r = reg();
        r.register_at(AgentSpec::new("a", "x", AgentKind::Background), CostTracker::new(), t0());
        let token = CancellationToken::new();
        assert!(r.set_cancel_token("a", token.clone()));
        r.cancel_token("a").unwrap().cancel();
        assert!(token.is_cancelled());

        assert!(r.set_input_queue("a", Arc::new(Queue(7))));
        assert_eq!(r.input_queue::<Queue>("a").as_deref(), Some(&Queue(7)));
        assert!(r.input_queue::<String>("a").is_none(), "wrong type downcasts to None");

        r.finish_at("a", AgentStatus::Done, None, t0());
        assert!(r.set_transcript("a", Arc::new(String::from("log"))), "settable after end");
        assert_eq!(r.transcript::<String>("a").as_deref().map(String::as_str), Some("log"));
        assert!(!r.set_cancel_token("missing", CancellationToken::new()));
    }

    #[test]
    fn reopen_keeps_the_entry_and_messaged_agents_stay_longer() {
        let r = reg();
        let mut events = r.subscribe();
        let tracker = CostTracker::new();
        r.register_at(AgentSpec::new("a", "resumable", AgentKind::Sync), tracker.clone(), t0());
        r.update("a", |e| {
            e.turns = 3;
            e.tool_calls = 2;
        });
        tracker.add_usage(100, 10, 0, 0);
        assert!(!r.reopen("a"), "a running agent needs no resume");
        r.finish_at("a", AgentStatus::Done, Some("first answer".into()), t0());
        assert!(r.set_input_queue("a", Arc::new(5u8)));

        assert!(r.reopen("a"));
        let e = r.get("a").unwrap();
        assert_eq!(e.status, AgentStatus::Running);
        assert_eq!(e.ended_at, None);
        assert_eq!(e.activity, AgentActivity::Starting);
        assert_eq!(e.result_preview, None);
        assert_eq!((e.turns, e.tool_calls), (3, 2), "counters kept");
        assert_eq!(e.usage().input_tokens, 100, "same tracker");
        assert_eq!(r.input_queue::<u8>("a").as_deref(), Some(&5), "handles kept");
        assert!(!r.reopen("missing"));
        let kinds: Vec<AgentRegistryEvent> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(kinds.contains(&AgentRegistryEvent::Resumed { id: "a".into() }));

        // Messaged: the finished entry stays MESSAGED_RETENTION longer.
        let end = t0() + Duration::seconds(10);
        r.finish_at("a", AgentStatus::Done, None, end);
        assert!(r.extend_retention("a", MESSAGED_RETENTION));
        assert!(r.extend_retention("a", Duration::seconds(1)), "never shortens");
        let gone_at = end + DEFAULT_RETENTION + MESSAGED_RETENTION;
        assert!(r.get("a").unwrap().is_visible(gone_at - Duration::milliseconds(1), DEFAULT_RETENTION));
        assert!(r.prune_expired(gone_at - Duration::milliseconds(1)).is_empty());
        assert_eq!(r.prune_expired(gone_at).len(), 1);
        assert!(!r.extend_retention("a", MESSAGED_RETENTION), "unknown once pruned");
    }

    #[test]
    fn cancel_stops_only_that_agent_and_dismiss_removes_only_finished_rows() {
        let r = reg();
        let parent = CancellationToken::new();
        let tokens: Vec<CancellationToken> = (0..3).map(|_| parent.child_token()).collect();
        for (i, token) in tokens.iter().enumerate() {
            let id = format!("s{i}");
            r.register_at(AgentSpec::new(id.clone(), "sibling", AgentKind::Background), CostTracker::new(), t0());
            r.set_cancel_token(&id, token.clone());
        }
        // A child of s1 (its token derives from s1's).
        let grandchild = tokens[1].child_token();
        assert!(r.cancel("s1"));
        assert!(tokens[1].is_cancelled() && grandchild.is_cancelled());
        assert!(!tokens[0].is_cancelled() && !tokens[2].is_cancelled(), "siblings untouched");
        assert!(!parent.is_cancelled(), "the parent (main session) untouched");
        assert!(!r.cancel("missing"));

        let mut events = r.subscribe();
        assert!(!r.dismiss("s0"), "a running agent is not dismissed");
        r.finish_at("s0", AgentStatus::Stopped, None, t0());
        assert!(!r.cancel("s0"), "an ended agent has nothing to cancel");
        assert!(r.dismiss("s0"));
        assert!(r.get("s0").is_none());
        assert_eq!(events.try_recv().unwrap(), AgentRegistryEvent::Finished { id: "s0".into(), status: AgentStatus::Stopped });
        assert_eq!(events.try_recv().unwrap(), AgentRegistryEvent::Dismissed { id: "s0".into() });
        assert!(!r.dismiss("s0"));
    }

    #[test]
    fn reopen_with_cancel_token_installs_the_new_token_atomically() {
        let r = reg();
        r.register_at(AgentSpec::new("a", "x", AgentKind::Background), CostTracker::new(), t0());
        let old = CancellationToken::new();
        r.set_cancel_token("a", old.clone());
        let new = CancellationToken::new();
        assert!(!r.reopen_with_cancel_token("a", new.clone()), "running: nothing to reopen");
        r.finish_at("a", AgentStatus::Done, None, t0());
        assert!(r.reopen_with_cancel_token("a", new.clone()));
        assert_eq!(r.get("a").unwrap().status, AgentStatus::Running);
        assert!(r.cancel("a"));
        assert!(new.is_cancelled(), "the stop reaches the new run");
        assert!(!old.is_cancelled(), "not the old run's token");
        assert!(!r.reopen_with_cancel_token("missing", CancellationToken::new()));
    }

    /// N1: a run replaced by a resume cannot end its successor. Every new
    /// run (register, reopen, adopt) gets a new generation, and
    /// `finish_run` with a stale generation changes nothing.
    #[test]
    fn a_replaced_run_cannot_end_the_entry() {
        let r = reg();
        let first = r.register_run(AgentSpec::new("a", "x", AgentKind::Background), CostTracker::new());
        assert_eq!(r.generation("a"), Some(first));

        // The first run is still recording its end when a resume adopts
        // the entry (it reads running) with a new token.
        let old = CancellationToken::new();
        r.set_cancel_token("a", old.clone());
        let new = CancellationToken::new();
        assert!(r.adopt_with_cancel_token("a", new.clone()));
        let second = r.generation("a").unwrap();
        assert_ne!(second, first);

        // The old run's late end is refused: the resumed run stays running,
        // its progress still applies and a stop reaches its token.
        assert!(!r.finish_run("a", first, AgentStatus::Stopped, None));
        assert_eq!(r.get("a").unwrap().status, AgentStatus::Running);
        assert!(r.update("a", |e| e.turns += 1), "progress of the resumed run applies");
        assert!(r.cancel("a"));
        assert!(new.is_cancelled() && !old.is_cancelled());
        // The resumed run's own end is recorded.
        assert!(r.finish_run("a", second, AgentStatus::Done, Some("ok".into())));
        assert_eq!(r.get("a").unwrap().status, AgentStatus::Done);

        // Reopen starts another generation; adopt refuses an ended entry.
        assert!(!r.adopt_with_cancel_token("a", CancellationToken::new()));
        assert!(r.reopen_with_cancel_token("a", CancellationToken::new()));
        let third = r.generation("a").unwrap();
        assert!(third != second && third != first);
        assert!(!r.finish_run("a", second, AgentStatus::Done, None));
        assert_eq!(r.get("a").unwrap().status, AgentStatus::Running);
        // Unconditional `finish` still works (external stop paths).
        assert!(r.finish("a", AgentStatus::Stopped, None));
        assert!(r.reopen("a"));
        assert!(r.generation("a").unwrap() > third);
        assert!(!r.adopt_with_cancel_token("missing", CancellationToken::new()));
    }

    /// "Finished rows leave the panel; they stay in /tasks": pruned entries
    /// move to a bounded history (newest first), whose newest rows keep
    /// their handles; a re-registered id leaves the history; dismissed rows
    /// are forgotten.
    #[test]
    fn pruned_agents_stay_in_a_bounded_history() {
        let r = reg();
        r.register_at(AgentSpec::new("old", "old one", AgentKind::Background), CostTracker::new(), t0());
        r.set_session("old", Arc::new(String::from("driver")));
        r.finish_at("old", AgentStatus::Done, Some("result".into()), t0());
        r.register_at(AgentSpec::new("live", "live one", AgentKind::Background), CostTracker::new(), t0());
        let later = t0() + DEFAULT_RETENTION + Duration::seconds(1);
        let removed = r.prune_expired(later);
        assert_eq!(removed.len(), 1);
        assert!(r.get("old").is_none(), "left the live registry (and the panel)");
        let history = r.history();
        assert_eq!(history.len(), 1);
        assert_eq!((history[0].id.as_str(), history[0].status.clone()), ("old", AgentStatus::Done));
        assert_eq!(r.get_known("old").unwrap().result_preview.as_deref(), Some("result"));
        assert_eq!(
            r.session::<String>("old").as_deref().map(String::as_str),
            Some("driver"),
            "a recent history row keeps its handles"
        );
        let known: Vec<String> = r.known().into_iter().map(|e| e.id).collect();
        assert_eq!(known, ["live", "old"]);

        // Re-registered (resumed after it was pruned): live, not history.
        r.register_at(AgentSpec::new("old", "old one", AgentKind::Background), CostTracker::new(), later);
        assert!(r.history().is_empty());
        r.finish_at("old", AgentStatus::Done, None, later);
        r.prune_expired(later + DEFAULT_RETENTION + Duration::seconds(1));
        assert_eq!(r.history().len(), 1, "no duplicates");
        assert!(r.forget("old"));
        assert!(!r.forget("old"));
        assert!(r.get_known("old").is_none());

        // Bounded: at most HISTORY_CAPACITY rows, handles only on the newest.
        for i in 0..(HISTORY_CAPACITY + 5) {
            let id = format!("h{i}");
            let at = t0() + Duration::seconds(i as i64);
            r.register_at(AgentSpec::new(id.clone(), "x", AgentKind::Background), CostTracker::new(), at);
            r.set_session(&id, Arc::new(i));
            r.finish_at(&id, AgentStatus::Done, None, at);
            r.prune_expired(at + DEFAULT_RETENTION + Duration::seconds(1));
        }
        let history = r.history();
        assert_eq!(history.len(), HISTORY_CAPACITY);
        assert_eq!(history[0].id, format!("h{}", HISTORY_CAPACITY + 4), "newest first");
        let with_handles = history.iter().filter(|e| e.handles.session.is_some()).count();
        assert_eq!(with_handles, HISTORY_WITH_HANDLES);
        assert!(history[..HISTORY_WITH_HANDLES].iter().all(|e| e.handles.session.is_some()));
    }

    /// Fix round 1 (review finding 10): rows that keep their handles are
    /// bounded by bytes too, newest first.
    #[test]
    fn history_handles_are_bounded_by_bytes() {
        struct Sized(usize);
        impl AgentMessenger for Sized {
            fn send_message(&self, _text: &str, _origin: MessageOrigin) -> Result<SendOutcome, String> {
                Ok(SendOutcome::Queued)
            }
            fn retained_bytes(&self) -> usize {
                self.0
            }
        }
        let r = reg();
        let mb = 1024 * 1024;
        // Oldest to newest: 3 MiB, 3 MiB, 3 MiB, 1 MiB, then one bigger than
        // the whole budget.
        for (i, size) in [3 * mb, 3 * mb, 3 * mb, mb, HISTORY_HANDLES_MAX_BYTES + 1].iter().enumerate() {
            let id = format!("b{i}");
            let at = t0() + Duration::seconds(i as i64);
            r.register_at(AgentSpec::new(id.clone(), "x", AgentKind::Background), CostTracker::new(), at);
            r.set_messenger(&id, Arc::new(Sized(*size)));
            r.finish_at(&id, AgentStatus::Done, None, at);
            r.prune_expired(at + DEFAULT_RETENTION + Duration::seconds(1));
        }
        let kept: Vec<(String, bool)> = r
            .history()
            .into_iter()
            .map(|e| (e.id, e.handles.messenger.is_some()))
            .collect();
        assert_eq!(
            kept,
            [
                ("b4".to_string(), false), // alone over the budget
                ("b3".to_string(), true),  // 1 MiB kept
                ("b2".to_string(), true),  // 4 MiB kept
                ("b1".to_string(), true),  // 7 MiB kept
                ("b0".to_string(), false), // would make 10 MiB
            ]
        );
    }

    #[test]
    fn messenger_slot_delivers_and_is_settable_after_end() {
        struct Echo;
        impl AgentMessenger for Echo {
            fn send_message(&self, text: &str, _origin: MessageOrigin) -> Result<SendOutcome, String> {
                if text.is_empty() {
                    Err("empty".into())
                } else {
                    Ok(SendOutcome::Queued)
                }
            }
        }
        let r = reg();
        r.register_at(AgentSpec::new("a", "x", AgentKind::Team), CostTracker::new(), t0());
        assert!(r.messenger("a").is_none());
        r.finish_at("a", AgentStatus::Done, None, t0());
        assert!(r.set_messenger("a", Arc::new(Echo)));
        let m = r.messenger("a").unwrap();
        assert_eq!(m.send_message("hi", MessageOrigin::default()), Ok(SendOutcome::Queued));
        assert!(m.send_message("", MessageOrigin::default()).is_err());
        assert!(SendOutcome::AfterStop.resumes() && !SendOutcome::QueuedForSlot.resumes());
        assert!(!r.set_messenger("missing", Arc::new(Echo)));
        assert!(format!("{:?}", r.get("a").unwrap().handles).contains("messenger: true"));
    }

    #[test]
    fn session_slot_is_typed_and_settable_after_end() {
        let r = reg();
        r.register_at(AgentSpec::new("a", "x", AgentKind::Sync), CostTracker::new(), t0());
        r.finish_at("a", AgentStatus::Done, None, t0());
        assert!(r.set_session("a", Arc::new(String::from("driver"))));
        assert_eq!(r.session::<String>("a").as_deref().map(String::as_str), Some("driver"));
        assert!(r.session::<u32>("a").is_none());
        assert!(!r.set_session("missing", Arc::new(1u8)));
    }

    #[tokio::test]
    async fn current_agent_id_is_scoped_to_the_task() {
        assert_eq!(current_agent_id(), None);
        let inner = scope_agent("outer".to_string(), async {
            let outer = current_agent_id();
            let nested = scope_agent("inner".to_string(), async { current_agent_id() }).await;
            (outer, nested, current_agent_id())
        })
        .await;
        assert_eq!(
            inner,
            (Some("outer".into()), Some("inner".into()), Some("outer".into()))
        );
        assert_eq!(current_agent_id(), None);
    }
}
