//! Live view of one sub-agent, opened with Enter on its panel row.
//!
//! While open, the agent's conversation replaces the main conversation in
//! the pane above the prompt (drawn by the same transcript renderer), and
//! the prompt stays where it is with the title `to: <agent name>`:
//!
//! - Enter sends the prompt to the agent: delivered after its current tool
//!   calls finish; a finished agent is resumed with its full history.
//!   Messages not delivered yet show grey at the end of its transcript.
//! - Ctrl+Enter sends now: the agent's current turn is interrupted and the
//!   message goes in at once. Terminals without the kitty keyboard protocol
//!   (xterm.js / ttyd, most others) send Ctrl+Enter as plain Enter, so
//!   `/now <message>` does the same from any terminal. (Alt+Enter is not
//!   used: it inserts a newline, as everywhere in the prompt.)
//! - Esc while the agent is mid-turn interrupts that agent's turn only (never
//!   the main session's); Esc again, or Left on an empty prompt, leaves.
//! - `/compact`, `/clear` and `/rewind` act on the main session, so they ask
//!   for confirmation (Enter again runs them); `/model` and `/fast` are not
//!   available here. Other slash commands run on the main session as usual.
//!   A `!command` line is sent to the agent as text (the main session's
//!   `!` shell shortcut is not run from an agent's view).
//!
//! The panel's own keys live in `agents_panel.rs` (Enter opens this view,
//! `x` stops / dismisses); this module also holds the "stop all background
//! agents" chord (Ctrl+X Ctrl+K twice within [`STOP_ALL_WINDOW`]) and Ctrl+B
//! (move the foreground agent or command to the background).

use crate::app::App;
use crate::notifications::NotificationKind;
use crate::prompt_input::TypeaheadSource;
use claurst_core::agent_registry::{AgentKind, AgentRegistry};
use claurst_query::{AgentSession, Delivery, DeliveryMode};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Slash commands that act on the main session and need a confirmation
/// when typed in an agent's view.
pub const CONFIRMED_COMMANDS: &[&str] = &["compact", "clear", "rewind"];

/// Slash commands not available in an agent's view.
pub const BLOCKED_COMMANDS: &[&str] = &["model", "fast", "speed"];

/// Ctrl+X Ctrl+K must be pressed twice within this window to stop all
/// background agents.
pub const STOP_ALL_WINDOW: Duration = Duration::from_secs(3);

/// `/stopall` must be typed twice within this window (typing takes longer
/// than a key chord).
pub const STOP_ALL_COMMAND_WINDOW: Duration = Duration::from_secs(15);

/// How long the view's status messages stay up.
const NOTICE_SECS: u64 = 4;

/// The open view of one agent.
pub struct AgentViewState {
    pub agent_id: String,
    pub name: String,
    pub session: Arc<AgentSession>,
    /// The main conversation's scroll position, restored on leaving.
    saved_scroll: (usize, bool, usize),
    /// A main-session command typed here and waiting for its confirming
    /// Enter (the exact prompt text).
    pub pending_main_command: Option<String>,
}

impl AgentViewState {
    /// A main-session message arrived while this view is open: account for
    /// it in the main conversation's saved scroll position (followed at the
    /// bottom, or one more "new message" while scrolled up) instead of the
    /// view's own scroll state.
    pub(crate) fn note_main_message(&mut self) {
        let (offset, auto, new) = &mut self.saved_scroll;
        if *auto {
            *offset = 0;
        } else {
            *new = new.saturating_add(1);
        }
    }
}

/// The slash command a prompt would run: the selected suggestion's when one
/// is selected, else the prompt's own first word (without the `/`).
fn command_name(text: &str) -> Option<&str> {
    let rest = text.trim_start().strip_prefix('/')?;
    let name = rest.split_whitespace().next().unwrap_or_default();
    (!name.is_empty()).then_some(name)
}

impl App {
    /// The open agent view, if any.
    pub fn agent_view(&self) -> Option<&AgentViewState> {
        self.agent_view.as_ref()
    }

    /// The registry the panel (and so the view) works on.
    fn live_registry(&self) -> Arc<AgentRegistry> {
        self.agents_panel.registry().clone()
    }

    /// Open the live view of agent `id` (Enter on its panel row). Returns
    /// `false` (with a status message) when the agent has no session.
    pub fn open_agent_view(&mut self, id: &str) -> bool {
        let registry = self.live_registry();
        let Some(session) = registry.session::<AgentSession>(id) else {
            self.push_notification(
                NotificationKind::Warning,
                "This agent has no live transcript.".to_string(),
                Some(NOTICE_SECS),
            );
            return false;
        };
        let name = registry
            .get(id)
            .map(|e| e.name)
            .unwrap_or_else(|| session.name().to_string());
        let saved_scroll = match self.agent_view.take() {
            // Switching agents keeps the main conversation's position.
            Some(previous) => previous.saved_scroll,
            None => (
                self.scroll_offset,
                self.auto_scroll,
                self.new_messages_while_scrolled,
            ),
        };
        self.agent_view = Some(AgentViewState {
            agent_id: id.to_string(),
            name,
            session,
            saved_scroll,
            pending_main_command: None,
        });
        self.scroll_offset = 0;
        self.auto_scroll = true;
        self.new_messages_while_scrolled = 0;
        self.agents_panel.blur();
        self.invalidate_transcript();
        true
    }

    /// Leave the agent view: the main conversation comes back where it was.
    pub fn close_agent_view(&mut self) {
        // The view's cached body (up to a whole rendered transcript) is not
        // kept once the view is closed.
        crate::render::clear_agent_view_cache();
        if let Some(view) = self.agent_view.take() {
            let (offset, auto, new) = view.saved_scroll;
            self.scroll_offset = offset;
            self.auto_scroll = auto;
            self.new_messages_while_scrolled = new;
            self.invalidate_transcript();
        }
    }

    /// The prompt text Enter would submit: the selected slash-command
    /// suggestion when one is selected (as on submit), else the prompt.
    fn effective_prompt_text(&self) -> String {
        if !self.prompt_input.text.trim_start().starts_with('/') {
            return self.prompt_input.text.clone();
        }
        self.prompt_input
            .suggestion_index
            .and_then(|i| self.prompt_input.suggestions.get(i))
            .filter(|s| s.source == TypeaheadSource::SlashCommand)
            .map(|s| s.text.clone())
            .unwrap_or_else(|| self.prompt_input.text.clone())
    }

    /// The slash command the prompt would run on Enter (the selected
    /// slash-command suggestion wins, as on submit).
    fn prompt_command(&self) -> Option<String> {
        if !self.prompt_input.text.trim_start().starts_with('/') {
            return None;
        }
        command_name(&self.effective_prompt_text()).map(str::to_string)
    }

    /// `true` while the open view handles a plain Enter itself (sending to
    /// the agent, or holding a main-session command for confirmation). The
    /// interactive loop then leaves Enter to `handle_key_event` instead of
    /// submitting to the main session. A confirmed `/compact` / `/clear` /
    /// `/rewind` and other slash commands go to the main session.
    pub fn agent_view_owns_enter(&self) -> bool {
        let Some(view) = self.agent_view.as_ref() else {
            return false;
        };
        let Some(command) = self.prompt_command() else {
            return true;
        };
        if command == "now" {
            return true;
        }
        if CONFIRMED_COMMANDS.contains(&command.as_str()) {
            // The confirming Enter: the command that would run (the selected
            // suggestion, if one is still selected) is the one held.
            let confirmed = view.pending_main_command.as_deref()
                == Some(self.effective_prompt_text().as_str());
            return !confirmed;
        }
        BLOCKED_COMMANDS.contains(&command.as_str())
    }

    /// Keys of the open agent view. Returns `true` when the key was
    /// consumed. Runs after dialogs and the panel, before the keybindings,
    /// so Esc here never cancels the main session's turn.
    pub fn handle_agent_view_key(&mut self, key: KeyEvent) -> bool {
        if self.agent_view.is_none() || self.any_modal_open() {
            return false;
        }
        let plain = key.modifiers == KeyModifiers::NONE;
        match key.code {
            KeyCode::Esc if plain => {
                if self.agent_view.as_mut().and_then(|v| v.pending_main_command.take()).is_some() {
                    self.status_message = Some("Cancelled.".to_string());
                    return true;
                }
                if !self.prompt_input.suggestions.is_empty() {
                    self.prompt_input.suggestions.clear();
                    self.prompt_input.suggestion_index = None;
                    return true;
                }
                let (session, name) = {
                    let view = self.agent_view.as_ref().expect("checked above");
                    (view.session.clone(), view.name.clone())
                };
                if session.interrupt() {
                    self.push_notification(
                        NotificationKind::Info,
                        format!("Interrupted {name}. Esc again to go back."),
                        Some(NOTICE_SECS),
                    );
                } else {
                    self.close_agent_view();
                }
                true
            }
            KeyCode::Left if plain && self.prompt_input.text.is_empty() => {
                self.close_agent_view();
                true
            }
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.submit_to_agent(DeliveryMode::Now);
                true
            }
            KeyCode::Enter if plain => {
                // A selected slash-command suggestion completes first, as on
                // the main prompt.
                let slash_suggestion = self
                    .prompt_input
                    .suggestion_index
                    .and_then(|i| self.prompt_input.suggestions.get(i))
                    .is_some_and(|s| s.source == TypeaheadSource::SlashCommand);
                if slash_suggestion {
                    self.prompt_input.accept_suggestion();
                    self.refresh_prompt_input();
                }
                if let Some(command) = self.prompt_command() {
                    // `/now <message>`: send now (Ctrl+Enter without the key).
                    if command == "now" {
                        let text = self.take_input();
                        let message = text
                            .trim_start()
                            .strip_prefix("/now")
                            .unwrap_or_default()
                            .trim()
                            .to_string();
                        if message.is_empty() {
                            self.status_message =
                                Some("Usage: /now <message> (sends it now, interrupting the agent's turn)".to_string());
                        } else {
                            self.send_to_agent(message, DeliveryMode::Now);
                        }
                        return true;
                    }
                    if BLOCKED_COMMANDS.contains(&command.as_str()) {
                        self.push_notification(
                            NotificationKind::Warning,
                            format!(
                                "/{command} is not available in an agent's view. Press Esc to go back to the main session first."
                            ),
                            Some(NOTICE_SECS),
                        );
                        return true;
                    }
                    if CONFIRMED_COMMANDS.contains(&command.as_str()) {
                        let text = self.prompt_input.text.clone();
                        if let Some(view) = self.agent_view.as_mut() {
                            view.pending_main_command = Some(text);
                        }
                        self.status_message = Some(format!(
                            "/{command} acts on the main session, not this agent. Press Enter again to run it, Esc to cancel."
                        ));
                        return true;
                    }
                    // Any other slash command runs on the main session; the
                    // interactive loop submits it (see agent_view_owns_enter).
                    return false;
                }
                self.submit_to_agent(DeliveryMode::Queued);
                true
            }
            _ => false,
        }
    }

    /// Send the prompt to the viewed agent.
    fn submit_to_agent(&mut self, mode: DeliveryMode) {
        if self.prompt_input.text.trim().is_empty() {
            return;
        }
        let text = self.take_input();
        self.send_to_agent(text, mode);
    }

    /// Deliver `text` to the viewed agent (see [`AgentSession::deliver`]).
    /// Returns `false` when no view is open.
    pub fn send_to_agent(&mut self, text: String, mode: DeliveryMode) -> bool {
        let Some(view) = self.agent_view.as_ref() else {
            return false;
        };
        let session = view.session.clone();
        let name = view.name.clone();
        let (kind, message) = match session.deliver(&text, mode) {
            Delivery::Queued => (
                NotificationKind::Info,
                format!("Queued for {name}: delivered after its current tool calls."),
            ),
            Delivery::SentNow => (
                NotificationKind::Info,
                format!("Sent to {name} now (its turn was interrupted)."),
            ),
            Delivery::Resumed => (NotificationKind::Info, format!("Resuming {name}.")),
            Delivery::AfterStop => (
                NotificationKind::Info,
                format!("{name} is stopping; it will resume with your message once it has stopped."),
            ),
            Delivery::Refused(reason) => {
                // Nothing was sent: give the text back.
                self.set_prompt_text(text);
                (NotificationKind::Warning, reason)
            }
        };
        self.push_notification(kind, message, Some(NOTICE_SECS));
        self.auto_scroll = true;
        self.scroll_offset = 0;
        true
    }

    /// `x` on a panel row: stop a running agent (its children stop with it;
    /// siblings and the main session do not), or dismiss a finished row.
    pub fn stop_or_dismiss_agent(&mut self, id: &str) {
        let registry = self.live_registry();
        let Some(entry) = registry.get(id) else {
            return;
        };
        if entry.status.is_terminal() {
            registry.dismiss(id);
            return;
        }
        let message = if registry.cancel(id) {
            format!("Stopping {}.", entry.name)
        } else {
            format!("{} cannot be stopped from here.", entry.name)
        };
        self.push_notification(NotificationKind::Info, message, Some(NOTICE_SECS));
    }

    /// Ctrl+X Ctrl+K: the first press arms, a second press within
    /// [`STOP_ALL_WINDOW`] stops every running background agent (and team
    /// member, and agents resumed or moved to the background). Sync agents
    /// the main turn waits on are left to Esc. Returns how many were stopped.
    pub fn stop_all_agents_chord(&mut self, now: Instant) -> usize {
        self.stop_all_agents_confirmed(now, STOP_ALL_WINDOW, "Press Ctrl+X Ctrl+K again within 3 s")
    }

    /// `/stopall`: the same as Ctrl+X Ctrl+K, confirmed by typing it again
    /// within [`STOP_ALL_COMMAND_WINDOW`] (the key chord cannot be sent from
    /// some browser terminals).
    pub fn stop_all_agents_command(&mut self, now: Instant) -> usize {
        self.stop_all_agents_confirmed(now, STOP_ALL_COMMAND_WINDOW, "Type /stopall again within 15 s")
    }

    fn stop_all_agents_confirmed(&mut self, now: Instant, window: Duration, again: &str) -> usize {
        let registry = self.live_registry();
        let targets: Vec<String> = registry
            .snapshot()
            .into_iter()
            .filter(|e| !e.status.is_terminal() && e.kind != AgentKind::Sync)
            .map(|e| e.id)
            .collect();
        let armed = self
            .stop_all_armed_at
            .is_some_and(|at| now.saturating_duration_since(at) <= window);
        if !armed {
            self.stop_all_armed_at = Some(now);
            let message = if targets.is_empty() {
                "No background agents are running.".to_string()
            } else {
                format!(
                    "{again} to stop all {} background agent{}.",
                    targets.len(),
                    if targets.len() == 1 { "" } else { "s" }
                )
            };
            self.push_notification(NotificationKind::Warning, message, Some(3));
            return 0;
        }
        self.stop_all_armed_at = None;
        let stopped = targets.iter().filter(|id| registry.cancel(id)).count();
        self.push_notification(
            NotificationKind::Info,
            format!(
                "Stopped {stopped} background agent{}.",
                if stopped == 1 { "" } else { "s" }
            ),
            Some(NOTICE_SECS),
        );
        stopped
    }

    /// Ctrl+B: move the foreground agent or command of the main turn to the
    /// background (it keeps running; the turn continues). Returns the jobs
    /// moved.
    pub fn move_foreground_to_background(&mut self) -> Vec<String> {
        // Ctrl+B is always consumed (it never types a "b"): with nothing in
        // the foreground it only says so.
        let moved = claurst_core::foreground_jobs::global_foreground_jobs().background_all();
        let message = if moved.is_empty() {
            "Nothing is running in the foreground.".to_string()
        } else {
            format!("Moved to the background: {}", moved.join(", "))
        };
        self.push_notification(NotificationKind::Info, message, Some(NOTICE_SECS));
        moved
    }

    /// Per-frame upkeep of the view: a pending confirmation lapses when the
    /// prompt no longer holds that command.
    pub fn tick_agent_view(&mut self) {
        let text = self.prompt_input.text.clone();
        if let Some(view) = self.agent_view.as_mut() {
            if view
                .pending_main_command
                .as_deref()
                .is_some_and(|pending| pending != text)
            {
                view.pending_main_command = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents_panel::AgentsPanelState;
    use claurst_api::streaming::ContentDelta;
    use claurst_api::AnthropicStreamEvent;
    use claurst_core::agent_registry::{AgentSpec, AgentStatus, DEFAULT_RETENTION};
    use claurst_core::config::{Config, ProviderConfig};
    use claurst_core::cost::CostTracker;
    use claurst_core::types::{ContentBlock, Message};
    use claurst_query::{AgentTranscript, QueryEvent, ResumeContext};
    use crossterm::event::{KeyEventKind, KeyEventState};
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::Terminal;

    fn key_with(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        key_with(code, KeyModifiers::NONE)
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            app.handle_key_event(key(KeyCode::Char(c)));
        }
    }

    fn registry() -> Arc<AgentRegistry> {
        Arc::new(AgentRegistry::new(DEFAULT_RETENTION))
    }

    fn app_with(registry: Arc<AgentRegistry>) -> App {
        let mut app = App::new(Config::default(), CostTracker::new());
        app.agents_panel = AgentsPanelState::with_registry(registry);
        app
    }

    fn buffer_lines(buf: &Buffer) -> Vec<String> {
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// An agent registered in `registry` with a session attached (as the
    /// query layer does), not started.
    fn agent(registry: &Arc<AgentRegistry>, id: &str, name: &str, kind: AgentKind) -> Arc<AgentSession> {
        let spec = AgentSpec::new(id, name, kind);
        let tracker = CostTracker::new();
        let session = AgentSession::new(registry.clone(), spec.clone(), tracker.clone(), "find the bug in parser.rs");
        registry.register(spec, tracker);
        session.attach();
        session
    }

    fn open_first_row(app: &mut App) {
        app.handle_key_event(key(KeyCode::Down));
        assert!(app.agents_panel.focused);
        app.handle_key_event(key(KeyCode::Enter));
        assert!(app.agent_view.is_some(), "Enter on the row opens the agent view");
        assert!(!app.agents_panel.focused, "the prompt takes the keyboard");
    }

    fn feed(transcript: &AgentTranscript, events: Vec<QueryEvent>) {
        for event in events {
            transcript.apply(&event);
        }
    }

    fn text_delta(text: &str) -> QueryEvent {
        QueryEvent::Stream(AnthropicStreamEvent::ContentBlockDelta {
            index: 0,
            delta: ContentDelta::TextDelta { text: text.into() },
        })
    }

    fn thinking_hash(text: &str) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut h = DefaultHasher::new();
        text.to_string().hash(&mut h);
        h.finish()
    }

    /// T2 (TestBackend): Enter on a row opens the agent's transcript in place
    /// of the conversation pane, drawn by the main renderer (prompt, text,
    /// tool call with input and result, thinking collapsed with the same
    /// toggle); it streams; the prompt stays where it is, titled
    /// "to: <agent name>".
    #[test]
    fn transcript_view_replaces_the_pane_streams_and_titles_the_prompt() {
        let r = registry();
        let mut app = app_with(r.clone());
        app.push_message(Message::user("MAIN SESSION PROMPT"));
        app.push_message(Message::assistant("MAIN SESSION ANSWER"));
        let session = agent(&r, "a1", "fix the parser", AgentKind::Background);
        session.transcript().on_running();
        feed(
            session.transcript(),
            vec![
                QueryEvent::MessageCommitted(Message::assistant_blocks(vec![
                    ContentBlock::Thinking {
                        thinking: "Plan the search\nSECRET PLAN line".into(),
                        signature: String::new(),
                    },
                    ContentBlock::Text { text: "I will grep for the bug.".into() },
                ])),
                QueryEvent::ToolStart {
                    tool_name: "Grep".into(),
                    tool_id: "t1".into(),
                    input_json: r#"{"pattern":"fn parse_expr"}"#.into(),
                },
                QueryEvent::ToolEnd {
                    tool_name: "Grep".into(),
                    tool_id: "t1".into(),
                    result: "src/parser.rs:42: fn parse_expr".into(),
                    is_error: false,
                },
            ],
        );

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let input_before = app.last_input_area.get();
        let main_screen = buffer_lines(terminal.backend().buffer()).join("\n");
        assert!(main_screen.contains("MAIN SESSION ANSWER"));

        open_first_row(&mut app);
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let lines = buffer_lines(terminal.backend().buffer());
        let screen = lines.join("\n");
        let input = app.last_input_area.get();
        assert_eq!(input, input_before, "the prompt stays where it is");
        assert!(!screen.contains("MAIN SESSION ANSWER"), "pane shows the agent:\n{screen}");
        assert!(screen.contains("find the bug in parser.rs"), "its prompt:\n{screen}");
        assert!(screen.contains("I will grep for the bug."), "its text:\n{screen}");
        assert!(screen.contains("parse_expr"), "the tool call's input/result:\n{screen}");
        assert!(screen.contains("src/parser.rs:42"), "the tool result:\n{screen}");
        assert!(screen.contains("Thinking: Plan the search"), "collapsed header:\n{screen}");
        assert!(!screen.contains("SECRET PLAN"), "thinking body collapsed by default:\n{screen}");
        let title_row = &lines[input.y as usize];
        assert!(title_row.contains("to: fix the parser"), "prompt title: {title_row:?}");
        let msg = app.last_msg_area.get();
        assert!(msg.y + msg.height <= input.y, "pane above the prompt");

        // Same thinking toggle as the main view (the clickable header hash).
        app.thinking_expanded.insert(thinking_hash("Plan the search\nSECRET PLAN line"));
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let screen = buffer_lines(terminal.backend().buffer()).join("\n");
        assert!(screen.contains("SECRET PLAN line"), "expanded:\n{screen}");

        // Live: text streaming now shows on the next frame.
        feed(session.transcript(), vec![text_delta("Found it at line 42")]);
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let screen = buffer_lines(terminal.backend().buffer()).join("\n");
        assert!(screen.contains("Found it at line 42"), "streams live:\n{screen}");

        // Left on an empty prompt leaves; the main conversation is back.
        app.handle_key_event(key(KeyCode::Left));
        assert!(app.agent_view.is_none());
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let screen = buffer_lines(terminal.backend().buffer()).join("\n");
        assert!(screen.contains("MAIN SESSION ANSWER"));
        assert!(!screen.contains("to: fix the parser"));
    }

    /// The view opens mid-run with everything so far, and a long transcript
    /// says how many old turns the ring dropped.
    #[test]
    fn view_opens_mid_run_and_shows_dropped_turns() {
        let r = registry();
        let mut app = app_with(r.clone());
        let session = agent(&r, "a1", "long runner", AgentKind::Background);
        for i in 0..claurst_query::agent_transcript::TRANSCRIPT_MAX_TURNS + 2 {
            session.transcript().push_user(format!("message {i}"));
        }
        open_first_row(&mut app);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let screen = buffer_lines(terminal.backend().buffer()).join("\n");
        // The pane follows the tail.
        let last = format!("message {}", claurst_query::agent_transcript::TRANSCRIPT_MAX_TURNS + 1);
        assert!(screen.contains(&last), "{screen}");
        // Scroll to the top to see the header.
        app.auto_scroll = false;
        app.scroll_offset = usize::MAX / 2;
        app.last_max_scroll.set(usize::MAX / 2);
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let screen = buffer_lines(terminal.backend().buffer()).join("\n");
        assert!(screen.contains("3 earlier turns not kept"), "{screen}");
        assert!(screen.contains("agent long runner"), "{screen}");
    }

    /// /compact /clear /rewind act on the main session and need a second
    /// Enter; /model and /fast are refused; other slash commands and plain
    /// text are routed as documented.
    #[test]
    fn slash_commands_in_the_view_confirm_or_refuse() {
        let r = registry();
        let mut app = app_with(r.clone());
        agent(&r, "a1", "helper", AgentKind::Background);
        open_first_row(&mut app);
        assert!(app.agent_view_owns_enter(), "plain Enter belongs to the view");

        type_text(&mut app, "/model");
        assert!(app.agent_view_owns_enter());
        app.prompt_input.suggestions.clear();
        app.prompt_input.suggestion_index = None;
        app.handle_key_event(key(KeyCode::Enter));
        assert!(
            app.notifications.current().unwrap().message.contains("/model is not available"),
            "{:?}",
            app.notifications.current().map(|n| n.message.clone())
        );
        assert_eq!(app.prompt_input.text, "/model", "nothing was sent anywhere");

        app.set_prompt_text("/fast".into());
        app.prompt_input.suggestions.clear();
        app.prompt_input.suggestion_index = None;
        app.handle_key_event(key(KeyCode::Enter));
        assert!(app.notifications.current().unwrap().message.contains("/fast is not available"));

        for command in ["/compact", "/clear", "/rewind"] {
            app.set_prompt_text(command.into());
            app.prompt_input.suggestions.clear();
            app.prompt_input.suggestion_index = None;
            assert!(app.agent_view_owns_enter(), "{command}: first Enter is the view's");
            app.handle_key_event(key(KeyCode::Enter));
            assert_eq!(app.agent_view.as_ref().unwrap().pending_main_command.as_deref(), Some(command));
            assert!(app.status_message.as_deref().unwrap().contains("acts on the main session"));
            assert!(
                !app.agent_view_owns_enter(),
                "{command}: the confirming Enter goes to the main session"
            );
            assert_eq!(app.prompt_input.text, command);
        }
        // Editing the prompt drops the pending confirmation.
        app.set_prompt_text("/compact now".into());
        app.tick_agent_view();
        assert!(app.agent_view.as_ref().unwrap().pending_main_command.is_none());
        // Esc cancels a pending confirmation without leaving the view.
        app.set_prompt_text("/clear".into());
        app.prompt_input.suggestions.clear();
        app.prompt_input.suggestion_index = None;
        app.handle_key_event(key(KeyCode::Enter));
        app.handle_key_event(key(KeyCode::Esc));
        assert!(app.agent_view.as_ref().unwrap().pending_main_command.is_none());
        assert!(app.agent_view.is_some(), "still in the view");

        // Other slash commands run on the main session as usual.
        app.set_prompt_text("/help".into());
        app.prompt_input.suggestions.clear();
        app.prompt_input.suggestion_index = None;
        assert!(!app.agent_view_owns_enter());

        // Plain text to an agent that cannot be resumed: refused, text kept.
        app.set_prompt_text("hello agent".into());
        assert!(app.agent_view_owns_enter());
        app.handle_key_event(key(KeyCode::Enter));
        assert_eq!(app.prompt_input.text, "hello agent", "given back");
        assert!(app.notifications.current().unwrap().message.contains("cannot be resumed"));
        // Steering while the view is open targets the agent, not the main
        // session's queue.
        let main_queue = claurst_query::CommandQueue::new();
        app.command_queue = Some(main_queue.clone());
        app.steer("steered text".into());
        assert!(main_queue.is_empty(), "the main session got nothing");
        assert!(app.pending_steers.is_empty());
    }

    /// `x` stops a running agent through its cancel token (its siblings
    /// keep theirs), and dismisses a finished row.
    #[test]
    fn x_stops_a_running_agent_and_dismisses_a_finished_row() {
        let r = registry();
        let mut app = app_with(r.clone());
        let now = chrono::Utc::now();
        for (i, id) in ["a", "b"].iter().enumerate() {
            r.register_at(
                AgentSpec::new(*id, format!("agent {id}"), AgentKind::Background),
                CostTracker::new(),
                now + chrono::Duration::milliseconds(i as i64),
            );
            r.set_cancel_token(id, Default::default());
        }
        app.handle_key_event(key(KeyCode::Down));
        app.handle_key_event(key(KeyCode::Char('x')));
        assert!(r.cancel_token("a").unwrap().is_cancelled(), "selected agent stopped");
        assert!(!r.cancel_token("b").unwrap().is_cancelled(), "sibling untouched");
        assert_eq!(app.notifications.current().unwrap().message, "Stopping agent a.");
        // Its loop would now end it; a finished row is dismissed by x.
        r.finish("a", AgentStatus::Stopped, None);
        app.handle_key_event(key(KeyCode::Char('x')));
        assert!(r.get("a").is_none(), "dismissed");
        assert!(r.get("b").is_some());
    }

    /// Ctrl+X Ctrl+K pressed twice within 3 s stops every running
    /// background (and team) agent, not sync agents the main turn waits on;
    /// a press outside the window only re-arms.
    #[test]
    fn ctrl_x_ctrl_k_twice_within_3s_stops_all_background_agents() {
        let r = registry();
        let mut app = app_with(r.clone());
        for (id, kind) in [
            ("bg1", AgentKind::Background),
            ("bg2", AgentKind::Background),
            ("team1", AgentKind::Team),
            ("sync1", AgentKind::Sync),
        ] {
            r.register(AgentSpec::new(id, id, kind), CostTracker::new());
            r.set_cancel_token(id, Default::default());
        }
        let cancelled = |id: &str| r.cancel_token(id).unwrap().is_cancelled();
        let t0 = Instant::now();
        assert_eq!(app.stop_all_agents_chord(t0), 0, "first press only arms");
        assert!(app.notifications.current().unwrap().message.contains("again within 3 s to stop all 3"));
        assert!(!cancelled("bg1"));
        // Too late: re-arms instead.
        let late = t0 + STOP_ALL_WINDOW + Duration::from_millis(1);
        assert_eq!(app.stop_all_agents_chord(late), 0);
        assert!(!cancelled("bg1"));
        // Within the window of the new arming: stops all background agents.
        assert_eq!(app.stop_all_agents_chord(late + Duration::from_millis(2_900)), 3);
        assert!(cancelled("bg1") && cancelled("bg2") && cancelled("team1"));
        assert!(!cancelled("sync1"), "a sync agent belongs to the main turn (Esc)");
        assert!(app.stop_all_armed_at.is_none(), "disarmed after use");

        // Through the real key path: the chord, twice; Ctrl+K alone would
        // open the command palette, the chord must not.
        let r = registry();
        let mut app = app_with(r.clone());
        r.register(AgentSpec::new("bg", "bg", AgentKind::Background), CostTracker::new());
        r.set_cancel_token("bg", Default::default());
        for _ in 0..2 {
            app.handle_key_event(key_with(KeyCode::Char('x'), KeyModifiers::CONTROL));
            app.handle_key_event(key_with(KeyCode::Char('k'), KeyModifiers::CONTROL));
        }
        assert!(r.cancel_token("bg").unwrap().is_cancelled());
        assert!(!app.command_palette.visible);
    }

    /// Ctrl+B moves the main turn's foreground job to the background.
    #[tokio::test]
    async fn ctrl_b_signals_the_foreground_job() {
        let r = registry();
        let mut app = app_with(r);
        let jobs = claurst_core::foreground_jobs::global_foreground_jobs();
        let guard = jobs.register("agent: tui ctrl-b test");
        app.handle_key_event(key_with(KeyCode::Char('b'), KeyModifiers::CONTROL));
        tokio::time::timeout(std::time::Duration::from_secs(1), guard.backgrounded())
            .await
            .expect("Ctrl+B signalled the foreground job");
        assert!(app
            .notifications
            .current()
            .unwrap()
            .message
            .contains("agent: tui ctrl-b test"));
        drop(guard);
        // Nothing in the foreground: Ctrl+B says so (and types nothing).
        app.handle_key_event(key_with(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert_eq!(
            app.notifications.current().unwrap().message,
            "Nothing is running in the foreground."
        );
        assert!(app.prompt_input.text.is_empty());
    }

    /// A tool context for a resumable agent whose model never answers (a
    /// loopback listener that accepts and holds every connection), so its
    /// turn stays in progress until it is interrupted or stopped.
    async fn hanging_context() -> ResumeContext {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let mut config = Config {
            provider: Some("llama-cpp".to_string()),
            model: Some("test-model".to_string()),
            max_retries: Some(0),
            ..Default::default()
        };
        config.provider_configs.insert(
            "llama-cpp".to_string(),
            ProviderConfig {
                api_key: Some("test-key".to_string()),
                api_base: Some(format!("http://{address}/v1")),
                ..Default::default()
            },
        );
        let client_config = claurst_api::client::ClientConfig {
            api_key: "test-key".to_string(),
            ..Default::default()
        };
        let ctx = claurst_tools::ToolContext {
            working_dir: std::env::temp_dir(),
            permission_mode: claurst_core::config::PermissionMode::Default,
            permission_handler: Arc::new(claurst_core::permissions::AutoPermissionHandler {
                mode: claurst_core::config::PermissionMode::Default,
            }),
            cost_tracker: CostTracker::new(),
            session_id: "tui-agent-view-test".to_string(),
            file_history: Arc::new(parking_lot::Mutex::new(
                claurst_core::file_history::FileHistory::new(),
            )),
            current_turn: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            non_interactive: true,
            mcp_manager: None,
            config: config.clone(),
            managed_agent_config: None,
            completion_notifier: None,
            pending_permissions: None,
            permission_manager: None,
            user_question_tx: None,
            cancel_token: Default::default(),
            batch_rejection: Default::default(),
        };
        let query_config = claurst_query::QueryConfig {
            model: "llama-cpp/test-model".to_string(),
            max_turns: 3,
            provider_registry: Some(Arc::new(claurst_api::ProviderRegistry::from_config(
                &config,
                client_config.clone(),
            ))),
            is_subagent: true,
            ..Default::default()
        };
        ResumeContext {
            client: Arc::new(claurst_api::AnthropicClient::new(client_config).unwrap()),
            tools: Arc::new(Vec::new()),
            ctx,
            config: query_config,
            worktree: None,
            parent_token: None,
        }
    }

    async fn wait_until(what: &str, check: impl Fn() -> bool) {
        for _ in 0..500 {
            if check() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}");
    }

    /// T5 + T3 + T9 through the TUI: messaging a finished agent from its
    /// view resumes it (same id); a second message waits grey in its
    /// transcript; Esc interrupts only that agent's turn (the main session's
    /// running turn is not cancelled) and the queued message goes in at
    /// once; `x` then stops it; Esc with no turn left leaves the view.
    #[tokio::test(flavor = "multi_thread")]
    async fn view_resumes_queues_interrupts_and_never_touches_the_main_turn() {
        let r = registry();
        let mut app = app_with(r.clone());
        let session = agent(&r, "res-1", "resumable helper", AgentKind::Sync);
        r.finish("res-1", AgentStatus::Done, Some("first result".into()));
        session.set_resume_context(hanging_context().await);
        open_first_row(&mut app);
        // A main-session turn is running meanwhile.
        app.query_in_flight = true;
        app.is_streaming = true;

        type_text(&mut app, "please continue");
        app.handle_key_event(key(KeyCode::Enter));
        assert_eq!(app.notifications.current().unwrap().message, "Resuming resumable helper.");
        assert!(app.prompt_input.text.is_empty());
        wait_until("the resumed turn", || session.turn_in_progress()).await;
        let e = r.get("res-1").unwrap();
        assert_eq!(e.status, AgentStatus::Running, "same entry, running again");
        assert_eq!(e.kind, AgentKind::Background);

        type_text(&mut app, "second note");
        app.handle_key_event(key(KeyCode::Enter));
        assert!(app.notifications.current().unwrap().message.starts_with("Queued for resumable helper"));
        assert_eq!(session.pending_messages(), ["second note"]);
        // The resumed loop delivered the first message (its forwarder adds it
        // to the transcript right after).
        wait_until("first message in the transcript", || {
            session
                .transcript()
                .lock()
                .messages
                .iter()
                .any(|m| m.get_all_text() == "please continue")
        })
        .await;
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let screen = buffer_lines(terminal.backend().buffer()).join("\n");
        assert!(screen.contains("please continue"), "{screen}");
        assert!(screen.contains("\u{276f} second note  (queued"), "grey queued line:\n{screen}");

        // Esc: interrupts the agent's turn only; the queued note goes in.
        app.handle_key_event(key(KeyCode::Esc));
        assert!(!app.cancel_requested, "the main session's turn is not cancelled");
        assert!(app.agent_view.is_some(), "first Esc interrupts, it does not leave");
        wait_until("the note delivered", || session.pending_messages().is_empty()).await;
        wait_until("the next turn", || session.turn_in_progress()).await;
        assert_eq!(r.get("res-1").unwrap().status, AgentStatus::Running);

        // x on its row stops it.
        app.handle_key_event(key(KeyCode::Down));
        assert!(app.agents_panel.focused);
        app.handle_key_event(key(KeyCode::Char('x')));
        wait_until("stopped", || {
            r.get("res-1").is_some_and(|e| e.status == AgentStatus::Stopped)
        })
        .await;
        app.handle_key_event(key(KeyCode::Esc)); // leave the panel
        assert!(!app.agents_panel.focused);
        wait_until("run ended", || !session.is_running()).await;
        app.handle_key_event(key(KeyCode::Esc));
        assert!(app.agent_view.is_none(), "no turn left: Esc leaves");
        assert!(!app.cancel_requested, "still never cancelled the main turn");
        let transcript = session.transcript().lock();
        let users: Vec<String> = transcript
            .messages
            .iter()
            .filter(|m| m.role == claurst_core::types::Role::User)
            .map(|m| m.get_all_text())
            .collect();
        assert_eq!(users, ["find the bug in parser.rs", "please continue", "second note"]);
    }

    /// T9: Esc with nothing queued interrupts the turn and the agent ends
    /// (stopped, history kept); the next Esc leaves the view.
    #[tokio::test(flavor = "multi_thread")]
    async fn esc_interrupts_the_agent_turn_then_leaves() {
        let r = registry();
        let mut app = app_with(r.clone());
        let session = agent(&r, "esc-1", "esc helper", AgentKind::Background);
        r.finish("esc-1", AgentStatus::Done, None);
        session.set_resume_context(hanging_context().await);
        open_first_row(&mut app);
        app.query_in_flight = true;
        type_text(&mut app, "go on");
        app.handle_key_event(key(KeyCode::Enter));
        wait_until("turn", || session.turn_in_progress()).await;
        app.handle_key_event(key(KeyCode::Esc));
        assert!(app.agent_view.is_some());
        assert!(app.notifications.current().unwrap().message.starts_with("Interrupted esc helper"));
        wait_until("stopped", || {
            r.get("esc-1").is_some_and(|e| e.status == AgentStatus::Stopped)
        })
        .await;
        wait_until("idle", || !session.is_running()).await;
        assert!(session.history().unwrap().iter().any(|m| m.get_all_text() == "go on"), "history kept");
        app.handle_key_event(key(KeyCode::Esc));
        assert!(app.agent_view.is_none());
        assert!(!app.cancel_requested);
    }

    /// Ctrl+Enter in the view: the agent's turn is interrupted and the
    /// message is delivered at once; the agent keeps running.
    #[tokio::test(flavor = "multi_thread")]
    async fn ctrl_enter_sends_now() {
        let r = registry();
        let mut app = app_with(r.clone());
        let session = agent(&r, "now-1", "now helper", AgentKind::Background);
        r.finish("now-1", AgentStatus::Done, None);
        session.set_resume_context(hanging_context().await);
        open_first_row(&mut app);
        type_text(&mut app, "start");
        app.handle_key_event(key(KeyCode::Enter));
        wait_until("turn", || session.turn_in_progress()).await;
        type_text(&mut app, "urgent change");
        app.handle_key_event(key_with(KeyCode::Enter, KeyModifiers::CONTROL));
        assert_eq!(
            app.notifications.current().unwrap().message,
            "Sent to now helper now (its turn was interrupted)."
        );
        assert!(app.prompt_input.text.is_empty());
        wait_until("delivered", || {
            session
                .transcript()
                .lock()
                .messages
                .iter()
                .any(|m| m.get_all_text() == "urgent change")
        })
        .await;
        wait_until("next turn", || session.turn_in_progress()).await;
        assert_eq!(r.get("now-1").unwrap().status, AgentStatus::Running, "kept running");
        r.cancel("now-1");
        wait_until("idle", || !session.is_running()).await;
    }

    /// I1: Ctrl+B on an idle prompt is consumed: no "b" is typed (it used
    /// to fall through to text entry when nothing was in the foreground).
    #[test]
    fn ctrl_b_on_an_idle_prompt_types_nothing() {
        let mut app = app_with(registry());
        app.handle_key_event(key_with(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert_eq!(app.prompt_input.text, "", "no stray b");
        app.set_prompt_text("draft".into());
        app.handle_key_event(key_with(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert_eq!(app.prompt_input.text, "draft", "the draft is untouched");
        // Vim normal mode: no `b` motion either (the cursor stays).
        app.prompt_input.vim_enabled = true;
        app.prompt_input.vim_mode = crate::prompt_input::VimMode::Normal;
        let cursor = app.prompt_input.cursor;
        app.handle_key_event(key_with(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert_eq!(app.prompt_input.cursor, cursor);
        assert_eq!(app.prompt_input.text, "draft");
    }

    /// M5: the view does not rebuild the agent's transcript every frame: an
    /// unchanged (finished) transcript is built once; a change rebuilds it.
    #[test]
    fn the_agent_view_body_is_cached_between_frames() {
        let r = registry();
        let mut app = app_with(r.clone());
        let session = agent(&r, "c1", "cached agent", AgentKind::Background);
        feed(
            session.transcript(),
            vec![QueryEvent::MessageCommitted(Message::assistant("a reply"))],
        );
        open_first_row(&mut app);
        let builds = || crate::render::AGENT_VIEW_BUILDS.with(|n| n.get());
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let before = builds();
        for _ in 0..5 {
            app.frame_count += 1;
            terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        }
        assert_eq!(builds() - before, 1, "five frames, one build");
        feed(session.transcript(), vec![QueryEvent::MessageCommitted(Message::assistant("another"))]);
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        assert_eq!(builds() - before, 2, "a change rebuilds");
        let screen = buffer_lines(terminal.backend().buffer()).join("\n");
        assert!(screen.contains("another"), "{screen}");
        // The transcript is not locked while the frame renders: the
        // forwarder side can take it right after (no lock held by render).
        assert!(session.transcript().lock().messages.len() >= 3);
    }

    /// Review "cannot verify" 3: the confirming Enter for /compact works
    /// while a slash suggestion is still selected.
    #[test]
    fn compact_confirmation_works_with_a_suggestion_selected() {
        let r = registry();
        let mut app = app_with(r.clone());
        agent(&r, "s1", "helper", AgentKind::Background);
        open_first_row(&mut app);
        app.set_prompt_text("/compact".into());
        let select_compact = |app: &mut App| {
            let index = app
                .prompt_input
                .suggestions
                .iter()
                .position(|s| s.text == "/compact")
                .expect("a /compact suggestion");
            app.prompt_input.suggestion_index = Some(index);
        };
        select_compact(&mut app);
        assert!(app.agent_view_owns_enter(), "first Enter asks for confirmation");
        app.handle_key_event(key(KeyCode::Enter));
        assert_eq!(app.agent_view.as_ref().unwrap().pending_main_command.as_deref(), Some("/compact"));
        // The popup is still open with /compact selected.
        if !app.prompt_input.suggestions.is_empty() {
            select_compact(&mut app);
        }
        assert!(
            !app.agent_view_owns_enter(),
            "the confirming Enter goes to the main session even with the suggestion selected"
        );
    }

    /// Review "cannot verify" 4: main-session messages arriving while the
    /// agent view is open do not touch the view's scroll state; the main
    /// conversation's saved position counts them.
    #[test]
    fn main_messages_do_not_disturb_the_agent_view_scroll() {
        let r = registry();
        let mut app = app_with(r.clone());
        agent(&r, "v1", "viewed", AgentKind::Background);
        // The main conversation was scrolled up before opening the view.
        app.auto_scroll = false;
        app.scroll_offset = 5;
        app.new_messages_while_scrolled = 0;
        open_first_row(&mut app);
        assert!(app.auto_scroll, "the view starts at the bottom");
        // The user scrolls the agent view up a little.
        app.auto_scroll = false;
        app.scroll_offset = 2;
        app.push_message(Message::user("main prompt"));
        app.push_message(Message::assistant("main answer"));
        assert_eq!(app.scroll_offset, 2, "the view's scroll is untouched");
        assert_eq!(app.new_messages_while_scrolled, 0, "no pill in the agent view");
        app.close_agent_view();
        assert_eq!(app.scroll_offset, 5, "main position restored");
        assert!(!app.auto_scroll);
        assert_eq!(app.new_messages_while_scrolled, 2, "main counted its new messages");
    }

    /// M7: a running agent with input queued shows the waiting state.
    #[test]
    fn a_waiting_agent_row_says_input_is_queued() {
        let r = registry();
        let app = app_with(r.clone());
        r.register(AgentSpec::new("w1", "waiter", AgentKind::Background), CostTracker::new());
        r.set_status("w1", AgentStatus::Waiting);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let panel = app.agents_panel.last_area.get();
        let lines = buffer_lines(terminal.backend().buffer());
        assert!(
            lines[panel.y as usize].contains("◐ waiter  waiting: input queued"),
            "{:?}",
            lines[panel.y as usize]
        );
        // While its tool runs the row shows both the tool and the queue.
        r.set_activity("w1", claurst_core::agent_registry::AgentActivity::Tool("Bash".into()));
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let lines = buffer_lines(terminal.backend().buffer());
        assert!(
            lines[panel.y as usize].contains("◐ waiter  Bash · input queued"),
            "{:?}",
            lines[panel.y as usize]
        );
    }

    /// Re-review note: the body cache keyed on the NUMBER of expanded
    /// thinking blocks, so collapsing one and expanding another between two
    /// frames showed a stale body. It keys on the set now.
    #[test]
    fn swapping_expanded_thinking_blocks_rebuilds_the_view() {
        let r = registry();
        let mut app = app_with(r.clone());
        let session = agent(&r, "t1", "thinker", AgentKind::Background);
        let first = "Plan A\nFIRST BODY line";
        let second = "Plan B\nSECOND BODY line";
        let reply = Message::assistant_blocks(vec![
            ContentBlock::Thinking { thinking: first.into(), signature: String::new() },
            ContentBlock::Text { text: "middle".into() },
            ContentBlock::Thinking { thinking: second.into(), signature: String::new() },
            ContentBlock::Text { text: "done".into() },
        ]);
        feed(session.transcript(), vec![QueryEvent::MessageCommitted(reply)]);
        open_first_row(&mut app);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        app.thinking_expanded.insert(thinking_hash(first));
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let screen = buffer_lines(terminal.backend().buffer()).join("\n");
        assert!(screen.contains("FIRST BODY") && !screen.contains("SECOND BODY"), "{screen}");
        // Same count, other block: the body must follow.
        app.thinking_expanded.clear();
        app.thinking_expanded.insert(thinking_hash(second));
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let screen = buffer_lines(terminal.backend().buffer()).join("\n");
        assert!(screen.contains("SECOND BODY") && !screen.contains("FIRST BODY"), "{screen}");
    }

    /// Re-review note: "N earlier steps not kept" was drawn above the
    /// turn's prompt; the dropped steps came after it.
    #[test]
    fn the_dropped_steps_marker_follows_the_prompt() {
        let r = registry();
        let mut app = app_with(r.clone());
        let session = agent(&r, "s1", "stepper", AgentKind::Background);
        session.transcript().lock().dropped_steps = 7;
        feed(
            session.transcript(),
            vec![QueryEvent::MessageCommitted(Message::assistant("kept step reply"))],
        );
        open_first_row(&mut app);
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let lines = buffer_lines(terminal.backend().buffer());
        let row = |needle: &str| {
            lines
                .iter()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{needle} not on screen: {lines:#?}"))
        };
        let prompt = row("find the bug in parser.rs");
        let marker = row("7 earlier steps not kept");
        let kept = row("kept step reply");
        assert!(prompt < marker && marker < kept, "prompt {prompt}, marker {marker}, kept step {kept}");
    }

    /// Final wave M2: `/now <message>` in an agent's view sends now (the
    /// Ctrl+Enter path), from terminals that cannot send Ctrl+Enter.
    #[test]
    fn slash_now_sends_now_in_the_agent_view() {
        let r = registry();
        let mut app = app_with(r.clone());
        let session = agent(&r, "n1", "now target", AgentKind::Background);
        // A run in progress (no turn yet): the message is queued for it.
        let _start = session.begin_run(tokio_util::sync::CancellationToken::new());
        open_first_row(&mut app);
        type_text(&mut app, "/now stop and summarize");
        assert!(app.agent_view_owns_enter(), "the view handles /now itself");
        app.handle_key_event(key(KeyCode::Enter));
        assert!(app.prompt_input.text.is_empty(), "taken from the prompt");
        assert_eq!(session.pending_messages(), ["stop and summarize"], "sent without the /now");
        type_text(&mut app, "/now");
        app.handle_key_event(key(KeyCode::Enter));
        assert!(app.status_message.as_deref().unwrap_or_default().starts_with("Usage: /now"));
        // Outside an agent's view, /now explains where it works.
        app.close_agent_view();
        assert!(app.intercept_slash_command("now"));
        assert!(app.status_message.as_deref().unwrap_or_default().contains("agent's view"));
    }

    /// A transcript of about 2 MiB (the store's bound): 200 turns of a
    /// markdown reply, a tool call with input and a result each.
    fn big_transcript(transcript: &AgentTranscript) {
        let reply = "Here is what I found in the parser:

- `parse_expr` handles **binary** operators
- precedence climbing in `climb()`

```rust
fn climb(&mut self, min: u8) -> Expr { todo_free_example() }
```
".repeat(18);
        for turn in 0..200 {
            transcript.push_user(format!("step {turn}: keep going"));
            for call in 0..3 {
                let id = format!("t{turn}-{call}");
                feed(
                    transcript,
                    vec![
                        QueryEvent::MessageCommitted(Message::assistant(reply.clone())),
                        QueryEvent::ToolStart {
                            tool_name: "Bash".into(),
                            tool_id: id.clone(),
                            input_json: format!(r#"{{"command":"cargo test -p crate{turn} -- case{call}"}}"#),
                        },
                        QueryEvent::ToolEnd {
                            tool_name: "Bash".into(),
                            tool_id: id,
                            result: "test result: ok. 12 passed; 0 failed
all good
finished".into(),
                            is_error: false,
                        },
                    ],
                );
            }
        }
    }

    /// Final wave I4: while the agent runs and nothing new arrives, frames
    /// do not rebuild the body (the spinner is drawn apart from it).
    #[test]
    fn a_running_agent_view_does_not_rebuild_without_new_content() {
        let r = registry();
        let mut app = app_with(r.clone());
        let session = agent(&r, "run1", "busy viewer", AgentKind::Background);
        session.transcript().on_running();
        feed(session.transcript(), vec![QueryEvent::MessageCommitted(Message::assistant("partial reply text"))]);
        open_first_row(&mut app);
        let builds = || crate::render::AGENT_VIEW_BUILDS.with(|n| n.get());
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let before = builds();
        let mut spinners = std::collections::HashSet::new();
        for _ in 0..20 {
            app.frame_count += 1;
            terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
            let screen = buffer_lines(terminal.backend().buffer()).join("
");
            let line = screen.lines().find(|l| l.contains("working")).map(str::to_string);
            spinners.insert(line);
        }
        assert_eq!(builds(), before, "no rebuild while running without new content");
        assert!(spinners.len() > 1, "the spinner still moves: {spinners:?}");
        app.close_agent_view();
        open_first_row(&mut app);
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        assert_eq!(builds(), before + 1, "reopened: built again (the cache was cleared on close)");
    }

    /// Final wave I4 timing (release build, `--ignored`): ms per frame for
    /// the agent view of a ~2 MiB transcript while the agent runs.
    #[test]
    #[ignore]
    fn agent_view_render_timing() {
        let r = registry();
        let mut app = app_with(r.clone());
        let session = agent(&r, "timing", "timing agent", AgentKind::Background);
        big_transcript(session.transcript());
        session.transcript().on_running();
        let bytes = session.transcript().lock().bytes();
        open_first_row(&mut app);
        let mut terminal = Terminal::new(TestBackend::new(150, 46)).unwrap();
        let first = std::time::Instant::now();
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let first_ms = first.elapsed().as_secs_f64() * 1000.0;
        let frames = 60;
        let started = std::time::Instant::now();
        for _ in 0..frames {
            app.frame_count += 1;
            terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        }
        let per_frame = started.elapsed().as_secs_f64() * 1000.0 / frames as f64;
        println!(
            "AGENT-VIEW-TIMING transcript_bytes={bytes} first_frame_ms={first_ms:.2} running_frame_ms={per_frame:.3} frames={frames}"
        );
    }

    fn stream_delta(text: &str) -> QueryEvent {
        QueryEvent::Stream(AnthropicStreamEvent::ContentBlockDelta {
            index: 0,
            delta: ContentDelta::TextDelta { text: text.into() },
        })
    }

    /// Residual pass FW-1 timing (release build, `--ignored`): ms per frame
    /// for the agent view of a ~2 MiB transcript while the agent STREAMS
    /// text (a delta between every two frames).
    #[test]
    #[ignore]
    fn agent_view_streaming_render_timing() {
        let r = registry();
        let mut app = app_with(r.clone());
        let session = agent(&r, "stream-timing", "streaming agent", AgentKind::Background);
        big_transcript(session.transcript());
        session.transcript().on_running();
        let bytes = session.transcript().lock().bytes();
        open_first_row(&mut app);
        let mut terminal = Terminal::new(TestBackend::new(150, 46)).unwrap();
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let frames = 60;
        let started = std::time::Instant::now();
        for i in 0..frames {
            feed(session.transcript(), vec![stream_delta(&format!("token {i} of the streamed reply, "))]);
            app.frame_count += 1;
            terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        }
        let per_frame = started.elapsed().as_secs_f64() * 1000.0 / frames as f64;
        println!(
            "AGENT-VIEW-STREAMING-TIMING transcript_bytes={bytes} streaming_frame_ms={per_frame:.3} frames={frames}"
        );
    }
    /// Residual pass FW-1: while the agent streams text, frames do not
    /// rebuild the committed body; the streamed text still shows at once.
    #[test]
    fn a_streaming_agent_view_does_not_rebuild_its_committed_body() {
        let r = registry();
        let mut app = app_with(r.clone());
        let session = agent(&r, "stream1", "streaming viewer", AgentKind::Background);
        session.transcript().on_running();
        feed(session.transcript(), vec![QueryEvent::MessageCommitted(Message::assistant("first committed reply"))]);
        open_first_row(&mut app);
        let builds = || crate::render::AGENT_VIEW_BUILDS.with(|n| n.get());
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let before = builds();
        for i in 0..10 {
            feed(session.transcript(), vec![stream_delta(&format!("chunk{i} "))]);
            app.frame_count += 1;
            terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        }
        assert_eq!(builds(), before, "streaming text never rebuilds the committed body");
        let screen = buffer_lines(terminal.backend().buffer()).join("\n");
        assert!(screen.contains("chunk9"), "the streamed text is drawn live:\n{screen}");
        assert!(screen.contains("first committed reply"), "{screen}");
        // A committed change (a tool call starts) rebuilds once.
        feed(
            session.transcript(),
            vec![QueryEvent::ToolStart {
                tool_name: "Bash".into(),
                tool_id: "s-1".into(),
                input_json: r#"{"command":"ls"}"#.into(),
            }],
        );
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        assert_eq!(builds(), before + 1);
    }

    /// Residual pass FW-2: scrolled into the middle of a long turn, the
    /// agent view pins that turn's prompt (its header) over the first row,
    /// as stock claurst does.
    #[test]
    fn the_agent_view_pins_the_turn_header_when_scrolled_into_a_turn() {
        let r = registry();
        let mut app = app_with(r.clone());
        let session = agent(&r, "sticky1", "sticky viewer", AgentKind::Background);
        session.transcript().push_user("the sticky prompt of this turn");
        let long: String = (0..120).map(|i| format!("line {i} of a long reply\n\n")).collect();
        feed(session.transcript(), vec![QueryEvent::MessageCommitted(Message::assistant(long))]);
        open_first_row(&mut app);
        app.auto_scroll = false;
        app.scroll_offset = 60;
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let area = app.last_msg_area.get();
        let rows = buffer_lines(terminal.backend().buffer());
        let first = rows[area.y as usize].trim_end().to_string();
        // The turn's header item: the first line of its prompt block.
        let header: String = crate::messages::render_transcript_user_message(
            &Message::user("the sticky prompt of this turn"),
            None,
            area.width,
        )[0]
        .spans
        .iter()
        .map(|s| s.content.to_string())
        .collect();
        assert_eq!(first, header.trim_end(), "row 0 is the turn header:\n{}", rows.join("\n"));
        let below = &rows[area.y as usize + 1..area.y as usize + 4];
        assert!(below.iter().any(|r| r.contains("of a long reply")), "the reply goes on below it: {below:?}");
    }

    #[test]
    fn command_names() {
        assert_eq!(command_name("/compact"), Some("compact"));
        assert_eq!(command_name("  /model gpt"), Some("model"));
        assert_eq!(command_name("/"), None);
        assert_eq!(command_name("hello /compact"), None);
    }
}
