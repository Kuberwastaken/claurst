// SendMessageTool: send a message to another agent or broadcast to a team.
//
// In the TypeScript version this uses a complex mailbox/swarm system with
// process-level sockets. The Rust port delivers through the live agent
// registry: `to` is resolved to an agent by id or name, and the message goes
// to that agent's own input queue through the same delivery the user's
// messages get (claurst_core::agent_registry::AgentMessenger, implemented by
// the query crate's agent session): a running agent gets it after its current
// tool calls, a finished one is resumed with its full history. An unknown
// name is an error listing the valid names. `to: "*"` reaches every live
// member of the caller's team (every live agent when the caller is not in a
// team).
//
// Every delivered message is also recorded in a small per-recipient inbox
// (drain_inbox() / peek_inbox(), kept for API compatibility; nothing in the
// tree reads it, and it is bounded so it cannot grow without limit).

use crate::{PermissionLevel, Tool, ToolContext, ToolResult};
use async_trait::async_trait;
use claurst_core::agent_registry::{
    current_agent_id, global_agent_registry, AgentEntry, AgentRegistry, AgentReply, MessageOrigin,
    ReplySink, SendOutcome,
};
use dashmap::DashMap;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// In-process inbox (record of delivered messages)
// ---------------------------------------------------------------------------

/// A single message in the inbox.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentMessage {
    pub from: String,
    pub to: String,
    pub content: String,
    pub timestamp: u64,
}

/// Messages kept per recipient in the inbox record (oldest dropped first).
pub const INBOX_LIMIT: usize = 50;

/// Global inbox: recipient_id → delivered messages (the newest
/// [`INBOX_LIMIT`]).
static INBOX: Lazy<DashMap<String, Vec<AgentMessage>>> = Lazy::new(DashMap::new);

/// Remove and return all messages recorded for `recipient`.
pub fn drain_inbox(recipient: &str) -> Vec<AgentMessage> {
    INBOX.remove(recipient).map(|(_, v)| v).unwrap_or_default()
}

/// Read (without removing) all messages recorded for `recipient`.
pub fn peek_inbox(recipient: &str) -> Vec<AgentMessage> {
    INBOX.get(recipient).map(|v| v.clone()).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Resume loop guard
// ---------------------------------------------------------------------------

/// How many times SendMessage may resume one finished agent within
/// [`MODEL_RESUME_WINDOW`]. Two agents that keep answering each other would
/// otherwise resume each other forever (there is no turn limit). Messages
/// the human types in the agent's view do not go through SendMessage and
/// are never limited.
pub const MODEL_RESUME_LIMIT: usize = 5;

/// The window for [`MODEL_RESUME_LIMIT`].
pub const MODEL_RESUME_WINDOW: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Per agent id: when SendMessage resumed it (within the window).
static MODEL_RESUMES: Lazy<DashMap<String, std::collections::VecDeque<std::time::Instant>>> =
    Lazy::new(DashMap::new);

fn prune_resumes(resumes: &mut std::collections::VecDeque<std::time::Instant>, now: std::time::Instant) {
    while resumes
        .front()
        .is_some_and(|at| now.saturating_duration_since(*at) > MODEL_RESUME_WINDOW)
    {
        resumes.pop_front();
    }
}

/// Reserve one model-caused resume of `entry`: check the limit and count it
/// in one step (under the map's entry lock), so parallel messages cannot
/// slip past it. Refused when it was resumed that way
/// [`MODEL_RESUME_LIMIT`] times within [`MODEL_RESUME_WINDOW`]. A
/// reservation that turns out not to be a resume is given back
/// ([`release_model_resume`]).
fn reserve_model_resume(entry: &AgentEntry, now: std::time::Instant) -> Result<(), String> {
    // Forget agents with no resume left in the window (the map stays small).
    MODEL_RESUMES.retain(|_, resumes| {
        prune_resumes(resumes, now);
        !resumes.is_empty()
    });
    let mut resumes = MODEL_RESUMES.entry(entry.id.clone()).or_default();
    prune_resumes(&mut resumes, now);
    if resumes.len() >= MODEL_RESUME_LIMIT {
        return Err(format!(
            "{} (id {}) has finished and was already resumed by agent messages {} times in the last \
             {} minutes; it is not resumed again (this guards against agents resuming each other \
             forever). The user can still message it from its view.",
            entry.name,
            entry.id,
            resumes.len(),
            MODEL_RESUME_WINDOW.as_secs() / 60
        ));
    }
    resumes.push_back(now);
    Ok(())
}

fn release_model_resume(id: &str, at: std::time::Instant) {
    let empty = match MODEL_RESUMES.get_mut(id) {
        Some(mut resumes) => {
            if let Some(pos) = resumes.iter().rposition(|t| *t == at) {
                resumes.remove(pos);
            }
            resumes.is_empty()
        }
        None => false,
    };
    if empty {
        MODEL_RESUMES.remove_if(id, |_, resumes| resumes.is_empty());
    }
}

/// Deliver a model message to `entry` through its messenger, with the
/// resume limit: a message that would (re)start a finished or stopping
/// agent counts against [`MODEL_RESUME_LIMIT`] (counted atomically, given
/// back when it did not resume after all).
pub fn deliver_model_message(
    registry: &AgentRegistry,
    entry: &AgentEntry,
    body: &str,
    origin: MessageOrigin,
) -> Result<SendOutcome, String> {
    deliver_counted(registry, entry, body, origin, true)
}

/// [`deliver_model_message`]; `counted: false` for a reply carried back to
/// a sending agent: it carries no reply sink of its own, so it cannot start
/// a chain, and it is not refused by the resume limit.
fn deliver_counted(
    registry: &AgentRegistry,
    entry: &AgentEntry,
    body: &str,
    origin: MessageOrigin,
    counted: bool,
) -> Result<SendOutcome, String> {
    let messenger = registry.messenger(&entry.id).ok_or_else(|| {
        format!("{} (id {}) cannot receive messages (no live session).", entry.name, entry.id)
    })?;
    let current = registry.get_known(&entry.id);
    let would_resume = current.as_ref().is_some_and(|e| e.status.is_terminal())
        || registry
            .cancel_token(&entry.id)
            .is_some_and(|t| t.is_cancelled());
    let would_resume = would_resume && counted;
    let at = std::time::Instant::now();
    if would_resume {
        reserve_model_resume(entry, at)?;
    }
    let outcome = messenger.send_message(body, origin);
    if would_resume && !outcome.as_ref().is_ok_and(|o| o.resumes()) {
        release_model_resume(&entry.id, at);
    }
    outcome
}

/// Where the answer goes when a model message resumes an agent: a
/// completion notice to the main model (the sender is the main session,
/// with completion wake-ups on), or a message into the sending agent's
/// queue. `None` when nobody can receive it (wake-ups off).
fn reply_sink(sender_id: Option<String>, ctx: &ToolContext) -> Option<ReplySink> {
    let notifier = ctx
        .completion_notifier
        .clone()
        .filter(|_| ctx.config.subagent_completion_wakeups());
    match sender_id {
        None => {
            let notifier = notifier?;
            Some(Arc::new(move |reply: &AgentReply| {
                notify_main(&notifier, reply, "your SendMessage");
            }))
        }
        Some(sender) => Some(Arc::new(move |reply: &AgentReply| {
            let registry = global_agent_registry();
            let body = format!("[Reply from {} (id {})]\n{}", reply.name, reply.agent_id, reply.text);
            let origin = MessageOrigin { sender_id: Some(reply.agent_id.clone()), reply: None };
            let delivered = match registry.get_known(&sender) {
                Some(target) => deliver_counted(&registry, &target, &body, origin, false),
                None => Err(format!("agent {sender} is no longer known")),
            };
            if let Err(reason) = delivered {
                // The sending agent cannot take it: the main session gets the
                // answer instead, so it is never lost.
                let sender_name = registry
                    .get_known(&sender)
                    .map(|e| e.name)
                    .unwrap_or_else(|| sender.clone());
                let reply_to =
                    format!("a SendMessage of agent {sender_name}, which could not take the reply: {reason}");
                match &notifier {
                    Some(notifier) => notify_main(notifier, reply, &reply_to),
                    None => tracing::warn!(
                        agent_id = %sender,
                        "reply not delivered and completion notices are off: {reason}"
                    ),
                }
            }
        })),
    }
}

/// A completion notice to the main session carrying an agent's answer.
fn notify_main(notifier: &crate::CompletionNotifier, reply: &AgentReply, reply_to: &str) {
    let state = reply.status.to_string();
    notifier.notify(crate::completion_notice(
        "subagent",
        &[
            ("id", reply.agent_id.as_str()),
            ("state", state.as_str()),
            ("description", reply.name.as_str()),
            ("reply_to", reply_to),
        ],
        &reply.text,
    ));
}

/// What SendMessage tells the sender about a delivery, including how a
/// resumed agent's answer will arrive.
fn outcome_text(entry: &AgentEntry, outcome: SendOutcome, answer_route: &str) -> String {
    let name = &entry.name;
    match outcome {
        SendOutcome::Queued => format!("Delivered to {name}: it gets the message after its current tool calls."),
        SendOutcome::QueuedForSlot => format!(
            "Queued for {name}, which is waiting for an executor slot: it gets the message in its first request once it starts."
        ),
        SendOutcome::Resumed => format!(
            "{name} had finished; it was resumed with its full history and the message. {answer_route}"
        ),
        SendOutcome::ResumedWaitingForSlot => format!(
            "{name} had finished; it was resumed and is queued (waiting for an executor slot) with the message. {answer_route}"
        ),
        SendOutcome::AfterStop => format!(
            "{name} is being stopped; it will resume with the message once it has stopped. {answer_route}"
        ),
    }
}

/// Recipients kept in the inbox record before the ones the registry no
/// longer knows are dropped.
const INBOX_RECIPIENTS: usize = 64;

fn record(msg: AgentMessage) {
    {
        let mut queue = INBOX.entry(msg.to.clone()).or_default();
        queue.push(msg);
        let excess = queue.len().saturating_sub(INBOX_LIMIT);
        if excess > 0 {
            queue.drain(..excess);
        }
    }
    if INBOX.len() > INBOX_RECIPIENTS {
        let registry = global_agent_registry();
        INBOX.retain(|id, _| registry.get_known(id).is_some());
    }
}

// ---------------------------------------------------------------------------
// Recipient resolution
// ---------------------------------------------------------------------------

/// How `to` resolved.
#[derive(Debug)]
pub enum Recipient {
    /// One agent.
    Agent(Box<AgentEntry>),
    /// Nothing matched; the reason, listing the valid names.
    Unknown(String),
}

/// `name (id, status)` lines for the agents that can be messaged.
fn valid_names(entries: &[AgentEntry]) -> String {
    if entries.is_empty() {
        return "no agents are running or recently finished".to_string();
    }
    entries
        .iter()
        .map(|e| format!("{} (id {}, {})", e.name, e.id, e.status.label()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Resolve `to` against `registry`: an agent id, else an exact name, else a
/// case-insensitive name. Among several agents with that name, a running
/// one is preferred; several running ones are ambiguous (use the id).
pub fn resolve_recipient(registry: &AgentRegistry, to: &str, sender: Option<&str>) -> Recipient {
    let to = to.trim();
    // Live agents and those that already left the panel (a message
    // resumes a finished agent while its session is kept).
    let candidates: Vec<AgentEntry> = registry
        .known()
        .into_iter()
        .filter(|e| Some(e.id.as_str()) != sender)
        .collect();
    if let Some(entry) = candidates.iter().find(|e| e.id == to) {
        return Recipient::Agent(Box::new(entry.clone()));
    }
    let mut named: Vec<&AgentEntry> = candidates.iter().filter(|e| e.name == to).collect();
    if named.is_empty() {
        named = candidates
            .iter()
            .filter(|e| e.name.eq_ignore_ascii_case(to))
            .collect();
    }
    let live: Vec<&AgentEntry> = named
        .iter()
        .copied()
        .filter(|e| !e.status.is_terminal())
        .collect();
    let pick: Vec<&AgentEntry> = if live.is_empty() { named } else { live };
    match pick.as_slice() {
        [one] => Recipient::Agent(Box::new((*one).clone())),
        [] => Recipient::Unknown(format!(
            "No agent named or with id '{}'. Valid names: {}.",
            to,
            valid_names(&candidates)
        )),
        several => Recipient::Unknown(format!(
            "Several agents are named '{}': {}. Use the agent id.",
            to,
            several
                .iter()
                .map(|e| format!("id {} ({})", e.id, e.status.label()))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

// ---------------------------------------------------------------------------
// Tool
// ---------------------------------------------------------------------------

pub struct SendMessageTool;

#[derive(Debug, Deserialize)]
struct SendMessageInput {
    /// Recipient agent id or name, or "*" for broadcast.
    to: String,
    /// Message body.
    message: String,
    /// Short preview text shown in the UI.
    #[serde(default)]
    summary: Option<String>,
}

/// The first `max` characters of `text` (never splits a character).
fn preview_of(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

#[async_trait]
impl Tool for SendMessageTool {
    fn name(&self) -> &str { "SendMessage" }

    fn description(&self) -> &str {
        "Send a message to another agent by name or id, or broadcast to your team with to=\"*\". \
         A running agent gets the message after its current tool calls; an agent that has \
         finished is resumed with its full history and the message. Unknown names are an error \
         listing the valid names. Use this for coordination between concurrent sub-agents."
    }

    fn permission_level(&self) -> PermissionLevel { PermissionLevel::None }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "to": {
                    "type": "string",
                    "description": "Recipient agent name or id. Use \"*\" to broadcast to every live member of your team."
                },
                "message": {
                    "type": "string",
                    "description": "Message content"
                },
                "summary": {
                    "type": "string",
                    "description": "5–10 word preview for the UI (optional)"
                }
            },
            "required": ["to", "message"]
        })
    }

    async fn execute(&self, input: Value, ctx: &ToolContext) -> ToolResult {
        let params: SendMessageInput = match serde_json::from_value(input) {
            Ok(p) => p,
            Err(e) => return ToolResult::error(format!("Invalid input: {}", e)),
        };

        if params.message.is_empty() {
            return ToolResult::error("Message cannot be empty.".to_string());
        }
        if params.to.trim().is_empty() {
            return ToolResult::error("`to` cannot be empty: give an agent name or id, or \"*\".".to_string());
        }

        let registry = global_agent_registry();
        let sender_id = current_agent_id();
        let sender = sender_id.as_deref().and_then(|id| registry.get(id));
        let sender_label = match &sender {
            Some(e) => format!("agent {} (id {})", e.name, e.id),
            None => "the main session".to_string(),
        };
        let from = sender_id.clone().unwrap_or_else(|| ctx.session_id.clone());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // The recipient sees who wrote; the text itself is unchanged.
        let body = format!("[Message from {}]\n{}", sender_label, params.message);
        let preview = params
            .summary
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| preview_of(&params.message, 60));

        let sink = reply_sink(sender_id.clone(), ctx);
        let answer_route = match (&sender_id, &sink) {
            (None, Some(_)) => "Its answer will be sent to you automatically when it is done; do not poll for it.".to_string(),
            (Some(_), _) => "Its answer will be delivered to you as a message.".to_string(),
            (None, None) => "Read its answer with monitor (action=output, task_id=<its id>) once it is done.".to_string(),
        };
        let deliver = |entry: &AgentEntry| -> Result<String, String> {
            let origin = MessageOrigin { sender_id: sender_id.clone(), reply: sink.clone() };
            let outcome = deliver_model_message(&registry, entry, &body, origin)?;
            record(AgentMessage {
                from: from.clone(),
                to: entry.id.clone(),
                content: params.message.clone(),
                timestamp: now,
            });
            Ok(outcome_text(entry, outcome, &answer_route.replace("<its id>", &entry.id)))
        };

        if params.to.trim() == "*" {
            // Broadcast: every live member of the caller's team (every live
            // agent when the caller is not in a team), never the caller.
            let team = sender.as_ref().and_then(|e| e.team_id.clone());
            let targets: Vec<AgentEntry> = registry
                .snapshot()
                .into_iter()
                .filter(|e| !e.status.is_terminal())
                .filter(|e| Some(e.id.as_str()) != sender_id.as_deref())
                .filter(|e| team.is_none() || e.team_id == team)
                .collect();
            if targets.is_empty() {
                return ToolResult::error(match team {
                    Some(team) => format!("No other live members of team '{}' to broadcast to.", team),
                    None => "No live agents to broadcast to.".to_string(),
                });
            }
            let mut delivered = Vec::new();
            let mut failed = Vec::new();
            for entry in &targets {
                match deliver(entry) {
                    Ok(_) => delivered.push(entry.name.clone()),
                    Err(reason) => failed.push(reason),
                }
            }
            if delivered.is_empty() {
                return ToolResult::error(format!("Broadcast not delivered: {}", failed.join(" ")));
            }
            let mut text = format!(
                "Broadcast to {} agent(s) ({}): {}",
                delivered.len(),
                delivered.join(", "),
                preview
            );
            if !failed.is_empty() {
                text.push_str(&format!("\nNot delivered: {}", failed.join(" ")));
            }
            return ToolResult::success(text);
        }

        // Directed message.
        match resolve_recipient(&registry, &params.to, sender_id.as_deref()) {
            Recipient::Unknown(reason) => {
                if sender_id.as_deref().is_some_and(|me| me == params.to.trim())
                    || sender.as_ref().is_some_and(|e| e.name == params.to.trim())
                {
                    return ToolResult::error("You cannot send a message to yourself.".to_string());
                }
                ToolResult::error(reason)
            }
            Recipient::Agent(entry) => match deliver(&entry) {
                Ok(outcome) => ToolResult::success(format!("{} ({})", outcome, preview)),
                Err(reason) => ToolResult::error(reason),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use claurst_core::agent_registry::{AgentKind, AgentMessenger, AgentSpec, AgentStatus};
    use claurst_core::cost::CostTracker;
    use std::sync::Arc;

    struct Recorder(parking_lot::Mutex<Vec<String>>);
    impl AgentMessenger for Recorder {
        fn send_message(&self, text: &str, _origin: MessageOrigin) -> Result<SendOutcome, String> {
            self.0.lock().push(text.to_string());
            Ok(SendOutcome::Queued)
        }
    }

    fn registry_with(entries: &[(&str, &str, AgentStatus)]) -> AgentRegistry {
        let r = AgentRegistry::default();
        for (id, name, status) in entries {
            r.register(AgentSpec::new(*id, *name, AgentKind::Background), CostTracker::new());
            if status.is_terminal() {
                r.finish(id, status.clone(), None);
            }
        }
        r
    }

    #[test]
    fn recipients_resolve_by_id_then_name_and_unknown_names_list_the_valid_ones() {
        let r = registry_with(&[
            ("id-1", "parser fixer", AgentStatus::Running),
            ("id-2", "Docs Writer", AgentStatus::Done),
            ("id-3", "twin", AgentStatus::Done),
            ("id-4", "twin", AgentStatus::Running),
            ("id-5", "pair", AgentStatus::Running),
            ("id-6", "pair", AgentStatus::Running),
        ]);
        let id_of = |to: &str| match resolve_recipient(&r, to, None) {
            Recipient::Agent(e) => e.id,
            Recipient::Unknown(reason) => panic!("{to}: {reason}"),
        };
        assert_eq!(id_of("id-2"), "id-2");
        assert_eq!(id_of("parser fixer"), "id-1");
        assert_eq!(id_of("docs writer"), "id-2", "names match case-insensitively");
        assert_eq!(id_of("twin"), "id-4", "the running one of two with that name");
        match resolve_recipient(&r, "pair", None) {
            Recipient::Unknown(reason) => assert!(reason.contains("Use the agent id"), "{reason}"),
            other => panic!("{other:?}"),
        }
        match resolve_recipient(&r, "nobody", None) {
            Recipient::Unknown(reason) => {
                assert!(reason.contains("No agent named or with id 'nobody'"), "{reason}");
                assert!(reason.contains("parser fixer (id id-1, running)"), "{reason}");
                assert!(reason.contains("Docs Writer (id id-2, done)"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
        // The sender itself is never a recipient.
        assert!(matches!(resolve_recipient(&r, "id-1", Some("id-1")), Recipient::Unknown(_)));
    }

    #[test]
    fn the_inbox_record_is_bounded() {
        for i in 0..(INBOX_LIMIT + 7) {
            record(AgentMessage {
                from: "a".into(),
                to: "bounded-recipient".into(),
                content: format!("m{i}"),
                timestamp: 0,
            });
        }
        let kept = peek_inbox("bounded-recipient");
        assert_eq!(kept.len(), INBOX_LIMIT);
        assert_eq!(kept.first().unwrap().content, "m7", "oldest dropped first");
        assert_eq!(drain_inbox("bounded-recipient").len(), INBOX_LIMIT);
        assert!(peek_inbox("bounded-recipient").is_empty());
    }

    /// Fix round 1 (review finding 11): SendMessage resumes one finished
    /// agent at most MODEL_RESUME_LIMIT times per window, with a clear error.
    #[tokio::test]
    async fn model_messages_resume_a_finished_agent_a_bounded_number_of_times() {
        struct Resumer(parking_lot::Mutex<usize>);
        impl AgentMessenger for Resumer {
            fn send_message(&self, _text: &str, _origin: MessageOrigin) -> Result<SendOutcome, String> {
                *self.0.lock() += 1;
                Ok(SendOutcome::Resumed)
            }
        }
        let registry = global_agent_registry();
        registry.register(AgentSpec::new("sm-loop", "sm loop target", AgentKind::Background), CostTracker::new());
        registry.finish("sm-loop", AgentStatus::Done, None);
        let resumer = Arc::new(Resumer(parking_lot::Mutex::new(0)));
        registry.set_messenger("sm-loop", resumer.clone());
        for i in 0..MODEL_RESUME_LIMIT {
            let r = SendMessageTool
                .execute(json!({"to": "sm-loop", "message": format!("thanks {i}")}), &ctx())
                .await;
            assert!(!r.is_error, "{}", r.content);
        }
        let refused = SendMessageTool
            .execute(json!({"to": "sm-loop", "message": "thanks again"}), &ctx())
            .await;
        assert!(refused.is_error);
        assert!(refused.content.contains("already resumed by agent messages 5 times"), "{}", refused.content);
        assert_eq!(*resumer.0.lock(), MODEL_RESUME_LIMIT, "the refused message was not delivered");
        // The window: older resumes stop counting (and the map forgets them).
        let entry = registry.get("sm-loop").unwrap();
        let later = std::time::Instant::now() + MODEL_RESUME_WINDOW + std::time::Duration::from_secs(1);
        assert!(reserve_model_resume(&entry, later).is_ok());
        assert_eq!(MODEL_RESUMES.get("sm-loop").unwrap().len(), 1);
    }

    /// Final wave R6: the check and the count are one step, so parallel
    /// resumes cannot exceed the limit; a stop in progress counts as a
    /// resume; a delivery that did not resume gives its reservation back.
    #[test]
    fn the_resume_limit_is_atomic_and_counts_resumes_after_a_stop() {
        struct Outcome(SendOutcome, std::sync::atomic::AtomicUsize);
        impl AgentMessenger for Outcome {
            fn send_message(&self, _text: &str, _origin: MessageOrigin) -> Result<SendOutcome, String> {
                self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(self.0)
            }
        }
        let registry = global_agent_registry();
        // Many threads at once against a finished agent: exactly LIMIT pass.
        registry.register(AgentSpec::new("sm-race", "sm race", AgentKind::Background), CostTracker::new());
        registry.finish("sm-race", AgentStatus::Done, None);
        let counter = Arc::new(Outcome(SendOutcome::Resumed, std::sync::atomic::AtomicUsize::new(0)));
        registry.set_messenger("sm-race", counter.clone());
        let entry = registry.get("sm-race").unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let passed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let (barrier, passed, entry) = (barrier.clone(), passed.clone(), entry.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    if deliver_model_message(&global_agent_registry(), &entry, "hi", MessageOrigin::default()).is_ok() {
                        passed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(passed.load(std::sync::atomic::Ordering::SeqCst), MODEL_RESUME_LIMIT);

        // A stopping agent (token cancelled, not ended yet) counts too.
        registry.register(AgentSpec::new("sm-stopping", "sm stopping", AgentKind::Background), CostTracker::new());
        let token = tokio_util::sync::CancellationToken::new();
        registry.set_cancel_token("sm-stopping", token.clone());
        token.cancel();
        registry.set_messenger("sm-stopping", Arc::new(Outcome(SendOutcome::AfterStop, Default::default())));
        let stopping = registry.get("sm-stopping").unwrap();
        for _ in 0..MODEL_RESUME_LIMIT {
            assert!(deliver_model_message(&registry, &stopping, "x", MessageOrigin::default()).is_ok());
        }
        assert!(deliver_model_message(&registry, &stopping, "x", MessageOrigin::default()).is_err());

        // Running agents are never limited; a reservation that did not
        // resume is given back.
        registry.register(AgentSpec::new("sm-live", "sm live", AgentKind::Background), CostTracker::new());
        registry.set_messenger("sm-live", Arc::new(Outcome(SendOutcome::Queued, Default::default())));
        let live = registry.get("sm-live").unwrap();
        for _ in 0..(MODEL_RESUME_LIMIT * 3) {
            assert!(deliver_model_message(&registry, &live, "x", MessageOrigin::default()).is_ok());
        }
        assert!(MODEL_RESUMES.get("sm-live").is_none());
    }

    #[test]
    fn previews_never_split_characters() {
        assert_eq!(preview_of("héllo", 2), "hé…");
        assert_eq!(preview_of("ok", 60), "ok");
    }

    /// Residual pass FW-5: a reply that the sending agent cannot take (no
    /// live session) falls back to a completion notice to the main session;
    /// a reply is never refused by the resume limit.
    #[test]
    fn an_undeliverable_reply_reaches_the_main_session_and_replies_are_not_limited() {
        use claurst_core::agent_registry::AgentReply;
        let registry = global_agent_registry();
        let notices = Arc::new(parking_lot::Mutex::new(Vec::<String>::new()));
        let mut context = ctx();
        let sink_notices = notices.clone();
        context.completion_notifier = Some(crate::CompletionNotifier::new(move |msg| sink_notices.lock().push(msg)));
        let reply = AgentReply {
            agent_id: "fw5-b".into(),
            name: "fw5 answerer".into(),
            status: AgentStatus::Done,
            text: "the answer is 7".into(),
        };
        // A finished sender without a live session.
        registry.register(AgentSpec::new("fw5-gone", "fw5 gone sender", AgentKind::Background), CostTracker::new());
        registry.finish("fw5-gone", AgentStatus::Done, None);
        let sink = reply_sink(Some("fw5-gone".into()), &context).expect("a sink for an agent sender");
        sink(&reply);
        let got = notices.lock().clone();
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].contains("the answer is 7") && got[0].contains("could not take the reply"), "{got:?}");

        // A finished sender at its resume limit still gets the reply.
        registry.register(AgentSpec::new("fw5-full", "fw5 busy sender", AgentKind::Background), CostTracker::new());
        registry.finish("fw5-full", AgentStatus::Done, None);
        struct Resumer(parking_lot::Mutex<Vec<String>>);
        impl AgentMessenger for Resumer {
            fn send_message(&self, text: &str, _origin: MessageOrigin) -> Result<SendOutcome, String> {
                self.0.lock().push(text.to_string());
                Ok(SendOutcome::Resumed)
            }
        }
        let inbox = Arc::new(Resumer(parking_lot::Mutex::new(Vec::new())));
        registry.set_messenger("fw5-full", inbox.clone());
        let entry = registry.get_known("fw5-full").unwrap();
        let now = std::time::Instant::now();
        for _ in 0..MODEL_RESUME_LIMIT {
            reserve_model_resume(&entry, now).unwrap();
        }
        assert!(reserve_model_resume(&entry, now).is_err(), "at its limit");
        let sink = reply_sink(Some("fw5-full".into()), &context).unwrap();
        sink(&reply);
        assert_eq!(inbox.0.lock().len(), 1, "the reply was delivered despite the limit");
        assert!(inbox.0.lock()[0].starts_with("[Reply from fw5 answerer"));
        assert_eq!(notices.lock().len(), 1, "no fallback notice needed");
    }

    fn ctx() -> ToolContext {
        use claurst_core::config::Config;
        use claurst_core::permissions::AutoPermissionHandler;
        use std::sync::atomic::AtomicUsize;
        ToolContext {
            working_dir: std::path::PathBuf::from("."),
            permission_mode: claurst_core::config::PermissionMode::Default,
            permission_handler: Arc::new(AutoPermissionHandler {
                mode: claurst_core::config::PermissionMode::Default,
            }),
            cost_tracker: CostTracker::new(),
            session_id: "test-send".to_string(),
            file_history: Arc::new(parking_lot::Mutex::new(
                claurst_core::file_history::FileHistory::new(),
            )),
            current_turn: Arc::new(AtomicUsize::new(0)),
            non_interactive: true,
            mcp_manager: None,
            config: Config::default(),
            managed_agent_config: None,
            completion_notifier: None,
            pending_permissions: None,
            permission_manager: None,
            user_question_tx: None,
            cancel_token: tokio_util::sync::CancellationToken::new(),
            batch_rejection: Default::default(),
        }
    }

    /// Register a team member in the process registry with a recording
    /// messenger (unique ids/names per test).
    fn member(id: &str, name: &str, team: &str) -> Arc<Recorder> {
        let registry = global_agent_registry();
        registry.register(AgentSpec::new(id, name, AgentKind::Team).team(team), CostTracker::new());
        let recorder = Arc::new(Recorder(parking_lot::Mutex::new(Vec::new())));
        registry.set_messenger(id, recorder.clone());
        recorder
    }

    /// T6: the tool resolves `to` by name or id and hands the message to
    /// that agent's messenger (the session's delivery), with the sender
    /// named; broadcast reaches every live member of the caller's team.
    #[tokio::test]
    async fn the_tool_delivers_by_name_or_id_and_broadcasts_to_the_team() {
        use claurst_core::agent_registry::scope_agent;
        let lead_inbox = member("sm-lead@sm-team", "sm lead", "sm-team");
        let alice = member("sm-a@sm-team", "sm alice", "sm-team");
        let bob = member("sm-b@sm-team", "sm bob", "sm-team");
        let outsider = member("sm-x@other", "sm outsider", "sm-other-team");
        global_agent_registry().register(
            AgentSpec::new("sm-gone@sm-team", "sm gone", AgentKind::Team).team("sm-team"),
            CostTracker::new(),
        );
        global_agent_registry().finish("sm-gone@sm-team", AgentStatus::Done, None);

        // From the main session, by name.
        let result = SendMessageTool
            .execute(json!({"to": "sm alice", "message": "check the parser"}), &ctx())
            .await;
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(alice.0.lock().as_slice(), ["[Message from the main session]\ncheck the parser"]);

        // From a member, by id; the sender is named.
        let result = scope_agent(
            "sm-a@sm-team".to_string(),
            SendMessageTool.execute(json!({"to": "sm-b@sm-team", "message": "done with A"}), &ctx()),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(bob.0.lock().last().unwrap(), "[Message from agent sm alice (id sm-a@sm-team)]\ndone with A");
        assert_eq!(peek_inbox("sm-b@sm-team").last().unwrap().from, "sm-a@sm-team");

        // Broadcast from alice: the live members of her team, not herself,
        // not the finished member, not the other team.
        let result = scope_agent(
            "sm-a@sm-team".to_string(),
            SendMessageTool.execute(json!({"to": "*", "message": "sync up"}), &ctx()),
        )
        .await;
        assert!(!result.is_error, "{}", result.content);
        assert!(result.content.contains("Broadcast to 2 agent(s)"), "{}", result.content);
        assert!(bob.0.lock().last().unwrap().ends_with("sync up"));
        assert!(lead_inbox.0.lock().last().unwrap().ends_with("sync up"));
        assert_eq!(alice.0.lock().len(), 1, "not to herself");
        assert!(outsider.0.lock().is_empty(), "not to another team");

        // Unknown names are an error listing the valid ones; nothing sent.
        let result = SendMessageTool
            .execute(json!({"to": "sm nobody", "message": "hello?"}), &ctx())
            .await;
        assert!(result.is_error);
        assert!(result.content.contains("Valid names:") && result.content.contains("sm alice"), "{}", result.content);
        // Messaging yourself is refused.
        let result = scope_agent(
            "sm-a@sm-team".to_string(),
            SendMessageTool.execute(json!({"to": "sm alice", "message": "me"}), &ctx()),
        )
        .await;
        assert!(result.is_error && result.content.contains("yourself"), "{}", result.content);
    }
}
