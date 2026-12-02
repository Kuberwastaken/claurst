//! Per-agent transcript store: what a sub-agent said and did, kept so the
//! TUI can open a live view of the agent at any time (mid-run or after it
//! finished) and show everything so far.
//!
//! The store is fed by the agent's event forwarder (see
//! [`crate::agent_events`]): every [`QueryEvent`] of the agent is applied
//! here before it is republished on the bus, so the store never depends on
//! a bus subscriber keeping up. The shape mirrors what the main
//! conversation view keeps for a live turn, so the TUI renders an agent
//! with the very same renderer:
//!
//! - `messages`: the user turns (the task prompt, messages typed to the
//!   agent once delivered) and the assistant replies (text and thinking;
//!   tool calls are kept separately);
//! - `tool_calls`: each tool call with its input, status and a short result
//!   preview, tagged with the user turn it belongs to;
//! - `streaming_text` / `streaming_thinking`: the reply streaming now;
//! - `notes`: status lines (resumed, interrupted, stopped, errors).
//!
//! # Bound
//!
//! The store is a ring of whole user turns. It keeps at most
//! [`TRANSCRIPT_MAX_TURNS`] user turns and about [`TRANSCRIPT_MAX_BYTES`] of
//! text (message text, tool inputs, result previews and notes); when either
//! limit is passed the oldest turn is dropped (its messages, tool calls and
//! notes) and counted in `dropped_turns`, which the view shows. The turn in
//! progress is never dropped. Tool inputs are capped at
//! [`TOOL_INPUT_MAX_BYTES`] and result previews at three lines /
//! [`TOOL_PREVIEW_MAX_BYTES`]. The store lives as long as its registry entry
//! (the entry holds it) and any open view; the entry stays while the agent
//! runs and while it can be resumed (registry retention, extended when the
//! agent is messaged), so a resumable agent always has its transcript.

use crate::QueryEvent;
use claurst_api::streaming::ContentDelta;
use claurst_api::AnthropicStreamEvent;
use claurst_core::agent_registry::AgentStatus;
use claurst_core::types::{ContentBlock, Message, Role};
use parking_lot::{Mutex, MutexGuard};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Most user turns kept per agent.
pub const TRANSCRIPT_MAX_TURNS: usize = 200;
/// About this much text is kept per agent (bytes).
pub const TRANSCRIPT_MAX_BYTES: usize = 2 * 1024 * 1024;
/// Longest tool input kept (bytes of JSON).
pub const TOOL_INPUT_MAX_BYTES: usize = 8 * 1024;
/// Longest tool result preview kept (bytes).
pub const TOOL_PREVIEW_MAX_BYTES: usize = 2 * 1024;
/// Result preview lines kept (as the main view shows).
const TOOL_PREVIEW_LINES: usize = 3;

/// Status of one tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCallStatus {
    Running,
    Done,
    Error,
}

/// One tool call of the agent.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptToolCall {
    pub id: String,
    pub name: String,
    /// JSON input (capped at [`TOOL_INPUT_MAX_BYTES`]).
    pub input_json: String,
    /// Absolute user-turn number (0 = the task prompt's turn); subtract
    /// [`TranscriptState::dropped_turns`] for the index among kept turns.
    pub turn: usize,
    pub status: ToolCallStatus,
    /// First lines of the result, once it ended.
    pub output_preview: Option<String>,
}

/// How a note is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteKind {
    Info,
    Warning,
    Error,
}

/// A status line shown in the transcript after message `after_index`.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptNote {
    /// Index into `messages` the note follows (`messages.len()` when added).
    pub after_index: usize,
    pub text: String,
    pub kind: NoteKind,
}

/// Everything the view renders, read under [`AgentTranscript::lock`].
#[derive(Debug, Default)]
pub struct TranscriptState {
    pub messages: Vec<Message>,
    pub tool_calls: Vec<TranscriptToolCall>,
    pub notes: Vec<TranscriptNote>,
    pub streaming_text: String,
    pub streaming_thinking: String,
    /// The agent's loop is running (a run is in progress).
    pub running: bool,
    /// The loop's latest status line (spinner verb, hook notices), shown
    /// like the main view's status row rather than as a transcript note.
    pub status: Option<String>,
    /// Oldest user turns dropped to stay within the bound.
    pub dropped_turns: usize,
    /// User turns ever started (kept + dropped).
    total_turns: usize,
    /// Bytes counted against [`TRANSCRIPT_MAX_BYTES`].
    bytes: usize,
}

impl TranscriptState {
    /// Index among the kept turns of a tool call's turn (`None` once the
    /// turn was dropped).
    pub fn kept_turn_index(&self, call: &TranscriptToolCall) -> Option<usize> {
        call.turn.checked_sub(self.dropped_turns)
    }

    /// Bytes currently counted against the bound.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// User turns currently kept.
    pub fn kept_turns(&self) -> usize {
        self.total_turns - self.dropped_turns
    }

    /// The turn new tool calls belong to.
    fn current_turn(&self) -> usize {
        self.total_turns.saturating_sub(1)
    }

    fn push_message(&mut self, message: Message) {
        self.bytes += message_bytes(&message);
        if message.role == Role::User {
            self.total_turns += 1;
        }
        self.messages.push(message);
    }

    fn push_note(&mut self, text: String, kind: NoteKind) {
        self.bytes += text.len();
        self.notes.push(TranscriptNote {
            after_index: self.messages.len(),
            text,
            kind,
        });
    }

    /// Move the reply streaming now into a committed assistant message
    /// (for loops that end a turn without committing it).
    fn flush_streaming(&mut self) {
        let thinking = std::mem::take(&mut self.streaming_thinking);
        let text = std::mem::take(&mut self.streaming_text);
        let mut blocks = Vec::new();
        if !thinking.trim().is_empty() {
            blocks.push(ContentBlock::Thinking {
                thinking,
                signature: String::new(),
            });
        }
        if !text.trim().is_empty() {
            blocks.push(ContentBlock::Text { text });
        }
        if !blocks.is_empty() {
            self.push_message(Message::assistant_blocks(blocks));
        }
    }

    /// Drop whole oldest turns while over either limit, keeping the latest
    /// turn.
    fn enforce_bound(&mut self) {
        while self.kept_turns() > 1
            && (self.kept_turns() > TRANSCRIPT_MAX_TURNS || self.bytes > TRANSCRIPT_MAX_BYTES)
        {
            self.drop_oldest_turn();
        }
    }

    fn drop_oldest_turn(&mut self) {
        // Messages before the first user message belong to no turn (none
        // are added that way, but stay safe); the oldest turn runs from the
        // first user message to the next one.
        let first_user = self
            .messages
            .iter()
            .position(|m| m.role == Role::User)
            .unwrap_or(0);
        let cut = self.messages[first_user + 1..]
            .iter()
            .position(|m| m.role == Role::User)
            .map(|i| first_user + 1 + i)
            .unwrap_or(self.messages.len());
        let removed: usize = self.messages.drain(..cut).map(|m| message_bytes(&m)).sum();
        let oldest = self.dropped_turns;
        let mut tool_bytes = 0;
        self.tool_calls.retain(|call| {
            let keep = call.turn != oldest;
            if !keep {
                tool_bytes += tool_call_bytes(call);
            }
            keep
        });
        // A note drawn before message `cut` closed the dropped turn (notes
        // are drawn before the message at their index).
        let mut note_bytes = 0;
        self.notes.retain_mut(|note| {
            if note.after_index <= cut {
                note_bytes += note.text.len();
                false
            } else {
                note.after_index -= cut;
                true
            }
        });
        self.bytes = self.bytes.saturating_sub(removed + tool_bytes + note_bytes);
        self.dropped_turns += 1;
    }
}

/// Text bytes of a message counted against the bound.
fn message_bytes(message: &Message) -> usize {
    message
        .content_blocks()
        .iter()
        .map(|block| match block {
            ContentBlock::Text { text } => text.len(),
            ContentBlock::Thinking { thinking, .. } => thinking.len(),
            _ => 64,
        })
        .sum::<usize>()
        .max(1)
}

fn tool_call_bytes(call: &TranscriptToolCall) -> usize {
    call.input_json.len() + call.output_preview.as_ref().map_or(0, String::len)
}

/// `text` cut to at most `max` bytes at a character boundary, with `…`.
fn cap(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// The first lines of a tool result, as the main view previews them.
fn result_preview(result: &str) -> String {
    let lines: Vec<&str> = result.lines().collect();
    let shown = lines.len().min(TOOL_PREVIEW_LINES);
    let mut preview = lines[..shown].join("\n");
    let remaining = lines.len() - shown;
    if remaining > 0 {
        preview.push_str(&format!("\n\u{2026} {remaining} more lines"));
    }
    cap(&preview, TOOL_PREVIEW_MAX_BYTES)
}

/// A shared, bounded transcript of one agent.
#[derive(Debug, Default)]
pub struct AgentTranscript {
    state: Mutex<TranscriptState>,
    /// Bumped on every change, so a view can tell when to redraw.
    version: AtomicU64,
}

impl AgentTranscript {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Read the transcript. Hold the guard only while rendering: the
    /// agent's forwarder waits for it.
    pub fn lock(&self) -> MutexGuard<'_, TranscriptState> {
        self.state.lock()
    }

    /// Changes so far (monotonic).
    pub fn version(&self) -> u64 {
        self.version.load(Ordering::Relaxed)
    }

    fn change(&self, f: impl FnOnce(&mut TranscriptState)) {
        let mut state = self.state.lock();
        f(&mut state);
        state.enforce_bound();
        drop(state);
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    /// Start a user turn: the task prompt, or a message typed to the agent
    /// once it is delivered.
    pub fn push_user(&self, text: impl Into<String>) {
        let text = text.into();
        self.change(|s| s.push_message(Message::user(text)));
    }

    /// Add a status line.
    pub fn note(&self, text: impl Into<String>, kind: NoteKind) {
        let text = text.into();
        self.change(|s| s.push_note(text, kind));
    }

    /// A run of the agent's loop started.
    pub fn on_running(&self) {
        self.change(|s| s.running = true);
    }

    /// A finished agent runs again (it was messaged).
    pub fn on_resumed(&self) {
        self.change(|s| {
            s.running = true;
            s.push_note("resumed".to_string(), NoteKind::Info);
        });
    }

    /// The run ended with `status`: keep what streamed, close tool calls
    /// left running and note how it ended.
    pub fn on_finished(&self, status: &AgentStatus) {
        self.change(|s| {
            s.flush_streaming();
            for call in s.tool_calls.iter_mut().filter(|c| c.status == ToolCallStatus::Running) {
                call.status = ToolCallStatus::Error;
                call.output_preview.get_or_insert_with(|| "(interrupted)".to_string());
            }
            s.running = false;
            s.status = None;
            let (text, kind) = match status {
                AgentStatus::Done => ("done".to_string(), NoteKind::Info),
                AgentStatus::Stopped => ("stopped".to_string(), NoteKind::Warning),
                AgentStatus::Failed(reason) => (
                    format!("failed: {}", reason.lines().next().unwrap_or_default()),
                    NoteKind::Error,
                ),
                // Not an end; nothing to note.
                AgentStatus::Running | AgentStatus::Waiting => return,
            };
            s.push_note(cap(&text, 512), kind);
        });
    }

    /// Apply one event of the agent's loop.
    pub fn apply(&self, event: &QueryEvent) {
        match event {
            QueryEvent::Stream(AnthropicStreamEvent::ContentBlockDelta { delta, .. }) => {
                match delta {
                    ContentDelta::TextDelta { text } => {
                        self.change(|s| s.streaming_text.push_str(text))
                    }
                    ContentDelta::ThinkingDelta { thinking } => {
                        self.change(|s| s.streaming_thinking.push_str(thinking))
                    }
                    ContentDelta::InputJsonDelta { .. } | ContentDelta::SignatureDelta { .. } => {}
                }
            }
            QueryEvent::MessageCommitted(message) if message.role == Role::Assistant => {
                // The reply as it was kept (after retries settled): its text
                // and thinking. Tool calls are shown from ToolStart/ToolEnd.
                let blocks: Vec<ContentBlock> = message
                    .content_blocks()
                    .into_iter()
                    .filter(|block| match block {
                        ContentBlock::Text { text } => !text.trim().is_empty(),
                        ContentBlock::Thinking { thinking, .. } => !thinking.trim().is_empty(),
                        ContentBlock::RedactedThinking { .. } => true,
                        _ => false,
                    })
                    .collect();
                self.change(|s| {
                    s.streaming_text.clear();
                    s.streaming_thinking.clear();
                    if !blocks.is_empty() {
                        s.push_message(Message::assistant_blocks(blocks));
                    }
                });
            }
            QueryEvent::ToolStart {
                tool_name,
                tool_id,
                input_json,
            } => {
                let input_json = cap(input_json, TOOL_INPUT_MAX_BYTES);
                self.change(|s| {
                    let turn = s.current_turn();
                    if let Some(call) = s.tool_calls.iter_mut().find(|c| &c.id == tool_id) {
                        call.status = ToolCallStatus::Running;
                        call.output_preview = None;
                        call.input_json = input_json;
                        return;
                    }
                    let call = TranscriptToolCall {
                        id: tool_id.clone(),
                        name: tool_name.clone(),
                        input_json,
                        turn,
                        status: ToolCallStatus::Running,
                        output_preview: None,
                    };
                    s.bytes += tool_call_bytes(&call);
                    s.tool_calls.push(call);
                });
            }
            QueryEvent::ToolEnd {
                tool_id,
                result,
                is_error,
                ..
            } => {
                let preview = result_preview(result);
                self.change(|s| {
                    if let Some(call) = s.tool_calls.iter_mut().find(|c| &c.id == tool_id) {
                        call.status = if *is_error {
                            ToolCallStatus::Error
                        } else {
                            ToolCallStatus::Done
                        };
                        s.bytes += preview.len();
                        call.output_preview = Some(preview);
                    }
                });
            }
            QueryEvent::InputInjected(texts) => {
                let texts = texts.clone();
                self.change(|s| {
                    for text in texts {
                        s.push_message(Message::user(text));
                    }
                });
            }
            QueryEvent::TurnComplete { .. } => self.change(|s| s.flush_streaming()),
            QueryEvent::Retry {
                attempt,
                max_attempts,
                reason,
                ..
            } => {
                let text = cap(&format!("retrying {attempt}/{max_attempts}: {reason}"), 512);
                self.change(|s| {
                    // The failed attempt's partial output is discarded.
                    s.streaming_text.clear();
                    s.streaming_thinking.clear();
                    s.push_note(text, NoteKind::Warning);
                });
            }
            QueryEvent::Status(text) => {
                let text = cap(text, 512);
                self.change(|s| s.status = Some(text));
            }
            QueryEvent::Error(text) => {
                let text = cap(text, 512);
                self.change(|s| {
                    s.streaming_text.clear();
                    s.streaming_thinking.clear();
                    s.push_note(text, NoteKind::Error);
                });
            }
            QueryEvent::Compacted(_) => {
                self.change(|s| s.push_note("history compacted".to_string(), NoteKind::Info))
            }
            QueryEvent::MaxTurnsReached { max_turns } => {
                let text = format!("reached the turn limit ({max_turns})");
                self.change(|s| s.push_note(text, NoteKind::Warning));
            }
            QueryEvent::Stream(_)
            | QueryEvent::MessageCommitted(_)
            | QueryEvent::TokenWarning { .. }
            | QueryEvent::RateLimits { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_delta(text: &str) -> QueryEvent {
        QueryEvent::Stream(AnthropicStreamEvent::ContentBlockDelta {
            index: 0,
            delta: ContentDelta::TextDelta { text: text.into() },
        })
    }

    fn tool_start(id: &str, name: &str, input: &str) -> QueryEvent {
        QueryEvent::ToolStart {
            tool_name: name.into(),
            tool_id: id.into(),
            input_json: input.into(),
        }
    }

    fn tool_end(id: &str, result: &str, is_error: bool) -> QueryEvent {
        QueryEvent::ToolEnd {
            tool_name: "x".into(),
            tool_id: id.into(),
            result: result.into(),
            is_error,
        }
    }

    #[test]
    fn events_build_the_same_shape_as_the_main_view() {
        let t = AgentTranscript::new();
        t.push_user("find the bug");
        t.on_running();
        t.apply(&text_delta("Looking"));
        t.apply(&text_delta(" now"));
        {
            let s = t.lock();
            assert_eq!(s.streaming_text, "Looking now", "streams live");
            assert!(s.running);
        }
        let mut reply = Message::assistant_blocks(vec![
            ContentBlock::Text { text: "Looking now".into() },
            ContentBlock::ToolUse {
                id: "t1".into(),
                name: "Grep".into(),
                input: serde_json::json!({"pattern": "bug"}),
                thought_signature: None,
            },
        ]);
        reply.uuid = None;
        t.apply(&QueryEvent::MessageCommitted(reply));
        t.apply(&tool_start("t1", "Grep", r#"{"pattern":"bug"}"#));
        t.apply(&QueryEvent::MessageCommitted(Message::user("tool results")));
        t.apply(&tool_end("t1", "a\nb\nc\nd\ne", false));
        t.apply(&QueryEvent::InputInjected(vec!["also add a docstring".into()]));
        t.apply(&tool_start("t2", "Edit", "{}"));
        t.apply(&tool_end("t2", "denied", true));

        let s = t.lock();
        assert!(s.streaming_text.is_empty(), "committed text leaves the stream");
        let texts: Vec<(Role, String)> =
            s.messages.iter().map(|m| (m.role.clone(), m.get_all_text())).collect();
        assert_eq!(
            texts,
            [
                (Role::User, "find the bug".to_string()),
                (Role::Assistant, "Looking now".to_string()),
                (Role::User, "also add a docstring".to_string()),
            ],
            "tool results are not turns; delivered input starts a turn"
        );
        assert!(
            s.messages[1].get_tool_use_blocks().is_empty(),
            "tool calls are kept apart, as in the main view"
        );
        assert_eq!(s.tool_calls.len(), 2);
        assert_eq!(s.tool_calls[0].turn, 0);
        assert_eq!(s.tool_calls[0].status, ToolCallStatus::Done);
        assert_eq!(s.tool_calls[0].output_preview.as_deref(), Some("a\nb\nc\n\u{2026} 2 more lines"));
        assert_eq!(s.tool_calls[1].turn, 1, "after the delivered message");
        assert_eq!(s.tool_calls[1].status, ToolCallStatus::Error);
    }

    #[test]
    fn finish_flushes_closes_running_tools_and_notes_the_end() {
        let t = AgentTranscript::new();
        t.push_user("go");
        t.on_running();
        t.apply(&tool_start("t1", "Bash", "{}"));
        t.apply(&text_delta("partial"));
        t.on_finished(&AgentStatus::Stopped);
        {
            let s = t.lock();
            assert!(!s.running);
            assert_eq!(s.messages.last().unwrap().get_all_text(), "partial", "kept, not lost");
            assert_eq!(s.tool_calls[0].status, ToolCallStatus::Error);
            assert_eq!(s.notes.last().unwrap().text, "stopped");
        }
        t.on_resumed();
        t.on_finished(&AgentStatus::Failed("boom\nstack".into()));
        let s = t.lock();
        let notes: Vec<&str> = s.notes.iter().map(|n| n.text.as_str()).collect();
        assert_eq!(notes, ["stopped", "resumed", "failed: boom"]);
        assert_eq!(s.notes[2].kind, NoteKind::Error);
    }

    #[test]
    fn ring_drops_whole_oldest_turns_by_count() {
        let t = AgentTranscript::new();
        for i in 0..TRANSCRIPT_MAX_TURNS + 5 {
            t.push_user(format!("message {i}"));
            t.apply(&tool_start(&format!("t{i}"), "Read", "{}"));
            t.apply(&QueryEvent::MessageCommitted(Message::assistant(format!("reply {i}"))));
            t.note(format!("note {i}"), NoteKind::Info);
        }
        let s = t.lock();
        assert_eq!(s.kept_turns(), TRANSCRIPT_MAX_TURNS);
        assert_eq!(s.dropped_turns, 5);
        assert_eq!(s.messages.len(), TRANSCRIPT_MAX_TURNS * 2);
        assert_eq!(s.messages[0].get_all_text(), "message 5", "oldest kept turn first");
        assert_eq!(s.tool_calls.len(), TRANSCRIPT_MAX_TURNS);
        assert_eq!(s.tool_calls[0].id, "t5");
        assert_eq!(s.kept_turn_index(&s.tool_calls[0]), Some(0));
        assert_eq!(s.notes.len(), TRANSCRIPT_MAX_TURNS);
        assert_eq!(s.notes[0].text, "note 5");
        assert_eq!(s.notes[0].after_index, 2, "re-anchored after the drop");
        assert_eq!(s.notes.last().unwrap().after_index, s.messages.len());
        // Byte count matches what is kept.
        let expect: usize = s.messages.iter().map(message_bytes).sum::<usize>()
            + s.tool_calls.iter().map(tool_call_bytes).sum::<usize>()
            + s.notes.iter().map(|n| n.text.len()).sum::<usize>();
        assert_eq!(s.bytes(), expect);
    }

    #[test]
    fn ring_drops_by_bytes_but_keeps_the_latest_turn() {
        let t = AgentTranscript::new();
        let big = "x".repeat(TRANSCRIPT_MAX_BYTES / 3);
        for i in 0..5 {
            t.push_user(format!("turn {i}"));
            t.apply(&QueryEvent::MessageCommitted(Message::assistant(big.clone())));
        }
        {
            let s = t.lock();
            assert!(s.bytes() <= TRANSCRIPT_MAX_BYTES, "{}", s.bytes());
            assert_eq!(s.kept_turns(), 2);
            assert_eq!(s.dropped_turns, 3);
            assert_eq!(s.messages[0].get_all_text(), "turn 3");
        }
        // One turn larger than the whole budget is still kept (it is live).
        let t = AgentTranscript::new();
        t.push_user("huge");
        t.apply(&QueryEvent::MessageCommitted(Message::assistant(
            "y".repeat(TRANSCRIPT_MAX_BYTES + 10),
        )));
        assert_eq!(t.lock().kept_turns(), 1);
    }

    #[test]
    fn tool_inputs_and_previews_are_capped() {
        let t = AgentTranscript::new();
        t.push_user("go");
        t.apply(&tool_start("t1", "Write", &"é".repeat(TOOL_INPUT_MAX_BYTES)));
        t.apply(&tool_end("t1", &"z".repeat(TOOL_PREVIEW_MAX_BYTES * 3), false));
        let s = t.lock();
        let call = &s.tool_calls[0];
        assert!(call.input_json.len() <= TOOL_INPUT_MAX_BYTES + '…'.len_utf8());
        assert!(call.input_json.ends_with('…'));
        assert!(call.output_preview.as_ref().unwrap().len() <= TOOL_PREVIEW_MAX_BYTES + '…'.len_utf8());
    }

    #[test]
    fn retries_errors_and_turn_ends_are_handled() {
        let t = AgentTranscript::new();
        t.push_user("go");
        t.apply(&text_delta("lost attempt"));
        t.apply(&QueryEvent::Retry {
            attempt: 1,
            max_attempts: 3,
            delay_ms: 10,
            reason: "529".into(),
        });
        assert!(t.lock().streaming_text.is_empty(), "failed attempt discarded");
        t.apply(&text_delta("kept"));
        t.apply(&QueryEvent::TurnComplete {
            turn: 1,
            stop_reason: "end_turn".into(),
            usage: None,
        });
        t.apply(&QueryEvent::Status("✳ Architecting…".into()));
        assert_eq!(t.lock().status.as_deref(), Some("✳ Architecting…"), "status is not a note");
        t.apply(&QueryEvent::Error("HTTP 500".into()));
        let version = t.version();
        t.apply(&QueryEvent::RateLimits {
            primary_used_percent: None,
            secondary_used_percent: None,
        });
        let s = t.lock();
        assert_eq!(s.messages.last().unwrap().get_all_text(), "kept", "flushed at turn end");
        let notes: Vec<(&str, NoteKind)> = s.notes.iter().map(|n| (n.text.as_str(), n.kind)).collect();
        assert_eq!(notes, [("retrying 1/3: 529", NoteKind::Warning), ("HTTP 500", NoteKind::Error)]);
        assert_eq!(t.version(), version, "ignored events do not bump the version");
    }
}
