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
//! The store keeps at most [`TRANSCRIPT_MAX_TURNS`] user turns and at most
//! [`TRANSCRIPT_MAX_BYTES`] of text: message text, tool inputs, result
//! previews, notes, and the reply streaming now. Past either limit:
//!
//! 1. whole oldest turns are dropped (their messages, tool calls and notes),
//!    counted in `dropped_turns`;
//! 2. when only one turn is left (an agent works almost entirely inside the
//!    turn of its task prompt), its oldest *steps* are dropped: assistant
//!    replies, tool calls and notes, oldest first, counted in
//!    `dropped_steps` ("N earlier steps not kept" in the view).
//!
//! The user message that opened the kept turn and its newest step are always
//! kept, so the store holds at most `TRANSCRIPT_MAX_BYTES` plus that message
//! and one step (each step itself bounded: tool inputs capped at
//! [`TOOL_INPUT_MAX_BYTES`], result previews at three lines /
//! [`TOOL_PREVIEW_MAX_BYTES`], a reply at the model's output limit). The
//! store lives as long as its registry entry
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
    /// Number of kept messages when the call started (the call follows
    /// `messages[..after_message]`); orders it among the turn's steps.
    pub after_message: usize,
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

/// Everything the view renders, read under [`AgentTranscript::lock`] (the
/// view copies it and renders the copy, so the lock is held briefly).
#[derive(Debug, Default, Clone)]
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
    /// Steps (replies, tool calls, notes) dropped from the oldest kept turn
    /// to stay within the byte bound.
    pub dropped_steps: usize,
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

    /// Bytes currently counted against the bound (kept text plus the reply
    /// streaming now).
    pub fn bytes(&self) -> usize {
        self.bytes + self.streaming_text.len() + self.streaming_thinking.len()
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
    /// turn; then, still over the byte limit, drop the oldest steps of the
    /// one turn left, keeping its user message and its newest step.
    fn enforce_bound(&mut self) {
        while self.kept_turns() > 1
            && (self.kept_turns() > TRANSCRIPT_MAX_TURNS || self.bytes() > TRANSCRIPT_MAX_BYTES)
        {
            self.drop_oldest_turn();
        }
        while self.bytes() > TRANSCRIPT_MAX_BYTES {
            if !self.drop_oldest_step() {
                break;
            }
        }
    }

    /// Drop the oldest step (assistant reply, tool call or note) of the
    /// oldest kept turn. Returns `false` when only one step is left.
    fn drop_oldest_step(&mut self) -> bool {
        let first_user = self.messages.iter().position(|m| m.role == Role::User);
        let start = first_user.map_or(0, |u| u + 1);
        let end = self.messages[start..]
            .iter()
            .position(|m| m.role == Role::User)
            .map_or(self.messages.len(), |i| start + i);
        let turn = self.dropped_turns;
        // (position, kind order, index): kind 0 note, 1 tool, 2 message.
        let mut steps: Vec<(usize, u8, usize)> = Vec::new();
        for (i, note) in self.notes.iter().enumerate() {
            if note.after_index >= start && note.after_index <= end {
                steps.push((note.after_index, 0, i));
            }
        }
        for (i, call) in self.tool_calls.iter().enumerate() {
            if call.turn == turn {
                steps.push((call.after_message, 1, i));
            }
        }
        for i in start..end {
            steps.push((i, 2, i));
        }
        if steps.len() <= 1 {
            return false;
        }
        let &(_, kind, index) = steps.iter().min().expect("at least two steps");
        match kind {
            0 => {
                let note = self.notes.remove(index);
                self.bytes = self.bytes.saturating_sub(note.text.len());
            }
            1 => {
                let call = self.tool_calls.remove(index);
                self.bytes = self.bytes.saturating_sub(tool_call_bytes(&call));
            }
            _ => {
                let message = self.messages.remove(index);
                self.bytes = self.bytes.saturating_sub(message_bytes(&message));
                for call in &mut self.tool_calls {
                    if call.after_message > index {
                        call.after_message -= 1;
                    }
                }
                for note in &mut self.notes {
                    if note.after_index > index {
                        note.after_index -= 1;
                    }
                }
            }
        }
        self.dropped_steps += 1;
        true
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
        self.tool_calls.retain_mut(|call| {
            let keep = call.turn != oldest;
            if keep {
                call.after_message = call.after_message.saturating_sub(cut);
            } else {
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
        // The steps dropped so far belonged to the turn just dropped.
        self.dropped_steps = 0;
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
    /// Bumped on every change except streaming text, streaming thinking
    /// and the status line: what a view caches its rendered conversation by.
    committed_version: AtomicU64,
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

    /// Changes to the committed content (messages, tool calls, notes, run
    /// state) so far (monotonic). Streaming text, streaming thinking and
    /// the status line do not count, so a view can keep its rendered
    /// conversation while the agent streams.
    pub fn committed_version(&self) -> u64 {
        self.committed_version.load(Ordering::Relaxed)
    }

    fn change(&self, f: impl FnOnce(&mut TranscriptState)) {
        let mut state = self.state.lock();
        f(&mut state);
        state.enforce_bound();
        drop(state);
        self.committed_version.fetch_add(1, Ordering::Relaxed);
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    /// A change of the live part only (streaming text or thinking, the
    /// status line). It counts as committed when keeping the bound dropped
    /// committed content.
    fn change_live(&self, f: impl FnOnce(&mut TranscriptState)) {
        let mut state = self.state.lock();
        let dropped = (state.dropped_turns, state.dropped_steps);
        f(&mut state);
        state.enforce_bound();
        let committed_changed = (state.dropped_turns, state.dropped_steps) != dropped;
        drop(state);
        if committed_changed {
            self.committed_version.fetch_add(1, Ordering::Relaxed);
        }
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
                if call.output_preview.is_none() {
                    let preview = "(interrupted)".to_string();
                    s.bytes += preview.len();
                    call.output_preview = Some(preview);
                }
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
                        self.change_live(|s| s.streaming_text.push_str(text))
                    }
                    ContentDelta::ThinkingDelta { thinking } => {
                        self.change_live(|s| s.streaming_thinking.push_str(thinking))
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
                        // A restarted call replaces its input and clears its
                        // preview: count the change, not the sum.
                        let old = tool_call_bytes(call);
                        call.status = ToolCallStatus::Running;
                        call.output_preview = None;
                        call.input_json = input_json;
                        let new = tool_call_bytes(call);
                        s.bytes = s.bytes.saturating_sub(old) + new;
                        return;
                    }
                    let call = TranscriptToolCall {
                        id: tool_id.clone(),
                        name: tool_name.clone(),
                        input_json,
                        turn,
                        after_message: s.messages.len(),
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
                        let old = call.output_preview.as_ref().map_or(0, String::len);
                        s.bytes = s.bytes.saturating_sub(old) + preview.len();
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
                self.change_live(|s| s.status = Some(text));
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
        // One step larger than the whole budget is still kept (it is the
        // newest step of the turn).
        let t = AgentTranscript::new();
        t.push_user("huge");
        t.apply(&QueryEvent::MessageCommitted(Message::assistant(
            "y".repeat(TRANSCRIPT_MAX_BYTES + 10),
        )));
        assert_eq!(t.lock().kept_turns(), 1);
        assert_eq!(t.lock().messages.len(), 2);
    }

    /// I2: an agent that works for thousands of steps inside the turn of
    /// its task prompt stays within the bound: its oldest steps are dropped,
    /// its prompt and its newest step are kept, and the byte count matches.
    #[test]
    fn a_long_single_turn_stays_within_the_bound() {
        let t = AgentTranscript::new();
        t.push_user("the task prompt");
        let input = format!("{{\"pattern\":\"{}\"}}", "p".repeat(TOOL_INPUT_MAX_BYTES));
        let result = "r".repeat(TOOL_PREVIEW_MAX_BYTES * 2);
        for i in 0..2_000 {
            t.apply(&QueryEvent::MessageCommitted(Message::assistant(format!(
                "step {i}: {}",
                "a".repeat(400)
            ))));
            let id = format!("t{i}");
            t.apply(&tool_start(&id, "Grep", &input));
            t.apply(&tool_end(&id, &result, false));
            if i % 100 == 0 {
                t.note(format!("note {i}"), NoteKind::Info);
            }
            let s = t.lock();
            // At most the bound plus one step (the newest: reply + call).
            assert!(
                s.bytes() <= TRANSCRIPT_MAX_BYTES + 400 + 20 + TOOL_INPUT_MAX_BYTES + TOOL_PREVIEW_MAX_BYTES + 64,
                "step {i}: {} bytes",
                s.bytes()
            );
        }
        let s = t.lock();
        assert!(s.bytes() <= TRANSCRIPT_MAX_BYTES, "{}", s.bytes());
        assert_eq!(s.kept_turns(), 1);
        assert_eq!(s.dropped_turns, 0);
        assert!(s.dropped_steps > 3_000, "{} steps dropped", s.dropped_steps);
        assert_eq!(s.messages[0].get_all_text(), "the task prompt", "prompt kept");
        assert!(s.messages.last().unwrap().get_all_text().starts_with("step 1999:"));
        assert_eq!(s.tool_calls.last().unwrap().id, "t1999", "newest step kept");
        let recomputed: usize = s.messages.iter().map(message_bytes).sum::<usize>()
            + s.tool_calls.iter().map(tool_call_bytes).sum::<usize>()
            + s.notes.iter().map(|n| n.text.len()).sum::<usize>();
        assert_eq!(s.bytes(), recomputed, "byte count is exact");
        // Positions still line up with the kept messages.
        assert!(s.tool_calls.iter().all(|c| c.after_message <= s.messages.len()));
    }

    /// The reply streaming now counts toward the bound.
    #[test]
    fn streaming_text_counts_toward_the_bound() {
        let t = AgentTranscript::new();
        t.push_user("go");
        for i in 0..10 {
            t.apply(&QueryEvent::MessageCommitted(Message::assistant(format!(
                "{i}{}",
                "x".repeat(TRANSCRIPT_MAX_BYTES / 16)
            ))));
        }
        assert_eq!(t.lock().messages.len(), 11);
        t.apply(&text_delta(&"s".repeat(TRANSCRIPT_MAX_BYTES / 2)));
        let s = t.lock();
        assert!(s.bytes() <= TRANSCRIPT_MAX_BYTES, "{}", s.bytes());
        assert!(s.messages.len() < 11, "older replies dropped for the stream");
        assert!(s.dropped_steps > 0);
    }

    /// M6: replacing a call's input or preview counts the change only.
    #[test]
    fn repeated_tool_events_keep_the_byte_count_exact() {
        let t = AgentTranscript::new();
        t.push_user("go");
        for _ in 0..3 {
            t.apply(&tool_start("t1", "Bash", "{\"command\":\"ls\"}"));
            t.apply(&tool_end("t1", "one\ntwo", false));
            t.apply(&tool_end("t1", "three", true));
        }
        t.apply(&tool_start("t2", "Bash", "{}"));
        t.on_finished(&AgentStatus::Stopped);
        let s = t.lock();
        let recomputed: usize = s.messages.iter().map(message_bytes).sum::<usize>()
            + s.tool_calls.iter().map(tool_call_bytes).sum::<usize>()
            + s.notes.iter().map(|n| n.text.len()).sum::<usize>();
        assert_eq!(s.bytes(), recomputed);
        assert_eq!(s.tool_calls.len(), 2);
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

    /// Residual pass FW-1: streaming text, streaming thinking and the status
    /// line bump the version (a view redraws) but not the committed version
    /// (a view keeps its rendered conversation); committed changes bump both.
    #[test]
    fn streaming_does_not_change_the_committed_version() {
        let t = AgentTranscript::new();
        t.push_user("go");
        let (version, committed) = (t.version(), t.committed_version());
        t.apply(&text_delta("streaming "));
        t.apply(&text_delta("more"));
        t.apply(&QueryEvent::Status("✳ Working…".into()));
        assert!(t.version() > version, "a view still redraws");
        assert_eq!(t.committed_version(), committed, "the committed part did not change");
        t.apply(&QueryEvent::ToolStart {
            tool_name: "Bash".into(),
            tool_id: "c1".into(),
            input_json: "{}".into(),
        });
        assert!(t.committed_version() > committed, "a tool call is committed content");
        let committed = t.committed_version();
        t.apply(&QueryEvent::TurnComplete {
            turn: 1,
            stop_reason: "end_turn".into(),
            usage: None,
        });
        assert!(t.committed_version() > committed, "the flushed reply is committed");
    }
}
