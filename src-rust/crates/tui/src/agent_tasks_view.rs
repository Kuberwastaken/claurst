//! `/tasks`: the live list of the session's agents (Claude Code's /tasks).
//!
//! Lists every agent the registry knows: running ones first (oldest first),
//! then finished ones, newest first, including those that already left the
//! panel after their 30 s (the registry keeps a bounded history of them).
//! Each row reads like a panel row (status, name, activity, elapsed, tokens,
//! kind); rows that left the panel say so.
//!
//! Keys: Up/Down select, Enter opens the agent's live transcript view (see
//! `agent_view.rs`; a message typed there resumes a finished agent), `x`
//! stops a running agent or dismisses a finished row, Esc / q closes. It
//! opens at once, also while the main session's turn is running.

use crate::agents_panel::{one_line, row_line};
use crate::app::App;
use crate::overlays::centered_rect;
use chrono::{DateTime, Utc};
use claurst_core::agent_registry::{AgentEntry, AgentRegistry, AgentTreeRow};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;

/// One row of the list.
#[derive(Debug, Clone)]
pub struct AgentTaskRow {
    pub entry: AgentEntry,
    /// Still in the live registry (shown in the panel while running and for
    /// its retention after the end); `false`: it left the panel.
    pub in_panel: bool,
}

/// The rows to show: running agents first (oldest first), then finished
/// ones, newest end first.
pub fn agent_task_rows(registry: &AgentRegistry, now: DateTime<Utc>) -> Vec<AgentTaskRow> {
    let live: std::collections::HashSet<String> =
        registry.snapshot().into_iter().map(|e| e.id).collect();
    let mut rows: Vec<AgentTaskRow> = registry
        .known()
        .into_iter()
        .map(|entry| AgentTaskRow {
            in_panel: live.contains(&entry.id),
            entry,
        })
        .collect();
    rows.sort_by(|a, b| {
        let a_done = a.entry.status.is_terminal();
        let b_done = b.entry.status.is_terminal();
        a_done.cmp(&b_done).then_with(|| {
            if a_done {
                let end = |r: &AgentTaskRow| r.entry.ended_at.unwrap_or(now);
                end(b).cmp(&end(a))
            } else {
                a.entry.started_at.cmp(&b.entry.started_at)
            }
        })
        .then_with(|| a.entry.id.cmp(&b.entry.id))
    });
    rows
}

/// A background shell task (a Bash command started in the background, or
/// moved there with Ctrl+B) shown in its own section of `/tasks`.
#[derive(Debug, Clone)]
pub struct ShellTaskRow {
    pub id: String,
    pub name: String,
    pub running: bool,
    pub status: String,
    pub started_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    /// The last line of its output, if any.
    pub last_line: Option<String>,
}

/// Background shell tasks of the task registry that are not agents (those
/// have their own rows): running first, then the most recent; at most 20.
pub fn shell_task_rows(registry: &AgentRegistry) -> Vec<ShellTaskRow> {
    // Summaries only: the tasks' output is never copied (the list is
    // drawn every frame while open).
    let mut rows: Vec<ShellTaskRow> = claurst_core::tasks::global_registry()
        .summaries()
        .into_iter()
        .filter(|t| !t.name.starts_with("subagent:") && registry.get_known(&t.id).is_none())
        .map(|t| ShellTaskRow {
            running: t.is_running(),
            status: t.status.to_string(),
            last_line: t.last_output_line,
            id: t.id,
            name: t.name,
            started_at: t.started_at,
            completed_at: t.completed_at,
        })
        .collect();
    rows.sort_by(|a, b| b.running.cmp(&a.running).then(b.started_at.cmp(&a.started_at)));
    rows.truncate(20);
    rows
}

/// The ids of all rows in list order (agents, then shell tasks).
fn row_ids(agents: &[AgentTaskRow], shells: &[ShellTaskRow]) -> Vec<String> {
    agents
        .iter()
        .map(|r| r.entry.id.clone())
        .chain(shells.iter().map(|r| r.id.clone()))
        .collect()
}

/// State of the `/tasks` list.
#[derive(Debug, Default)]
pub struct AgentTasksView {
    pub visible: bool,
    /// The selected agent (selection follows the agent, not the row).
    selected_id: Option<String>,
    /// Row of the selection when last resolved (a neighbour is selected
    /// when that agent goes away).
    last_index: usize,
    /// Feedback for the last key (x: "Stopping …", "Dismissed …"), drawn
    /// inside the list: toasts are hidden while it is open.
    pub message: Option<(String, std::time::Instant)>,
}

impl AgentTasksView {
    pub fn open(&mut self) {
        self.visible = true;
        self.selected_id = None;
        self.last_index = 0;
        self.message = None;
    }

    pub fn close(&mut self) {
        self.visible = false;
        self.message = None;
    }

    /// The selected row's index among `ids` (all rows, in list order).
    pub fn selected_index(&self, ids: &[String]) -> Option<usize> {
        if ids.is_empty() {
            return None;
        }
        self.selected_id
            .as_deref()
            .and_then(|id| ids.iter().position(|r| r == id))
            .or(Some(self.last_index.min(ids.len() - 1)))
    }

    fn select(&mut self, ids: &[String], index: usize) {
        if let Some(id) = ids.get(index) {
            self.selected_id = Some(id.clone());
            self.last_index = index;
        }
    }
}

impl App {
    /// `/tasks` (alias `/bashes`): open the agent list. Works while a turn
    /// is running (see [`App::run_immediate_slash_command`]).
    pub fn open_agent_tasks(&mut self) {
        self.close_agent_view();
        self.agents_panel.blur();
        self.agent_tasks.open();
    }

    /// `/tasklist`: open (or close) the team task list, the same as Ctrl+T.
    pub fn toggle_team_task_list(&mut self) {
        self.agent_tasks.close();
        self.tasks_overlay.toggle();
    }

    /// Slash commands that act at once even while the main session's turn
    /// is running (other slash commands wait for the turn to end). Returns
    /// `true` when `input` was such a command and it ran.
    pub fn run_immediate_slash_command(&mut self, input: &str) -> bool {
        let Some(rest) = input.trim_start().strip_prefix('/') else {
            return false;
        };
        let name = rest.split_whitespace().next().unwrap_or_default();
        match name {
            "tasks" | "bashes" => {
                self.open_agent_tasks();
                true
            }
            // Panel actions bound to key chords some browser terminals
            // keep for themselves (Ctrl+T, Ctrl+X Ctrl+K, Ctrl+B).
            "tasklist" | "team-tasks" => {
                self.toggle_team_task_list();
                true
            }
            "stopall" => {
                self.stop_all_agents_command(std::time::Instant::now());
                true
            }
            "bg" => {
                self.move_foreground_to_background();
                true
            }
            _ => false,
        }
    }

    /// Keys of the open `/tasks` list. Returns `true` when consumed; keys
    /// with Ctrl/Alt (Ctrl+C, …) are left to the global handlers.
    pub fn handle_agent_tasks_key(&mut self, key: KeyEvent) -> bool {
        if !self.agent_tasks.visible
            || key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return false;
        }
        let registry = self.agents_panel.registry().clone();
        let rows = agent_task_rows(&registry, Utc::now());
        let shells = shell_task_rows(&registry);
        let ids = row_ids(&rows, &shells);
        let current = self.agent_tasks.selected_index(&ids);
        // A shell task row (after the agents).
        let shell = current
            .and_then(|i| i.checked_sub(rows.len()))
            .and_then(|i| shells.get(i));
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => self.agent_tasks.close(),
            KeyCode::Up => {
                if let Some(i) = current {
                    self.agent_tasks.select(&ids, i.saturating_sub(1));
                }
            }
            KeyCode::Down => {
                if let Some(i) = current {
                    self.agent_tasks.select(&ids, (i + 1).min(ids.len() - 1));
                }
            }
            KeyCode::Enter if shell.is_some() => {
                let task = shell.expect("checked");
                let text = format!(
                    "{}: {}",
                    one_line(&task.name),
                    task.last_line.as_deref().map(one_line).unwrap_or_else(|| "(no output yet)".to_string())
                );
                self.agent_tasks.message = Some((text, std::time::Instant::now()));
            }
            KeyCode::Char('x') if shell.is_some() => {
                let task = shell.expect("checked");
                let name = one_line(&task.name);
                let message = match claurst_tools::monitor_tool::stop_agent_or_task(&task.id) {
                    claurst_tools::monitor_tool::StopOutcome::Stopped(_) => format!("Stopping {name}."),
                    claurst_tools::monitor_tool::StopOutcome::NotRunning(reason) => reason,
                    claurst_tools::monitor_tool::StopOutcome::NotFound => format!("{name} is gone."),
                };
                self.agent_tasks.message = Some((message, std::time::Instant::now()));
            }
            KeyCode::Enter => {
                if let Some(row) = current.and_then(|i| rows.get(i)) {
                    let id = row.entry.id.clone();
                    self.agent_tasks.close();
                    if !self.open_agent_view(&id) {
                        // No live transcript (an old row): stay in the list.
                        self.agent_tasks.open();
                        self.agent_tasks.selected_id = Some(id);
                    }
                }
            }
            KeyCode::Char('x') => {
                if let Some(row) = current.and_then(|i| rows.get(i)) {
                    let (id, name) = (row.entry.id.clone(), one_line(&row.entry.name));
                    let message = if !row.entry.status.is_terminal() {
                        if registry.cancel(&id) {
                            format!("Stopping {name}.")
                        } else {
                            format!("{name} cannot be stopped from here.")
                        }
                    } else if row.in_panel {
                        registry.dismiss(&id);
                        format!("Dismissed {name}.")
                    } else {
                        registry.forget(&id);
                        format!("Dismissed {name}.")
                    };
                    self.agent_tasks.message = Some((message, std::time::Instant::now()));
                }
            }
            _ => {}
        }
        true
    }
}

/// Draw the `/tasks` list over the screen.
pub fn render_agent_tasks(frame: &mut Frame, app: &App, area: Rect) {
    if !app.agent_tasks.visible {
        return;
    }
    let now = Utc::now();
    let rows = agent_task_rows(app.agents_panel.registry(), now);
    let shells = shell_task_rows(app.agents_panel.registry());
    let ids = row_ids(&rows, &shells);
    let selected = app.agent_tasks.selected_index(&ids);
    let running = rows.iter().filter(|r| !r.entry.status.is_terminal()).count();

    let width = 110u16.min(area.width.saturating_sub(2));
    let height = 24u16.min(area.height.saturating_sub(2));
    let dialog = centered_rect(width, height, area);
    frame.render_widget(Clear, dialog);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(
            " Agents ({} running, {} finished) ",
            running,
            rows.len() - running
        ))
        .border_style(Style::default().fg(Color::Cyan));
    frame.render_widget(block, dialog);

    let inner = Rect {
        x: dialog.x + 1,
        y: dialog.y + 1,
        width: dialog.width.saturating_sub(2),
        height: dialog.height.saturating_sub(4),
    };
    let dim = Style::default().fg(Color::DarkGray);
    let mut lines: Vec<Line<'static>> = Vec::new();
    if rows.is_empty() && shells.is_empty() {
        lines.push(Line::from(Span::styled("  No agents in this session yet.", dim)));
    } else {
        // All rows (agents, a section header, shell tasks) as lines, with
        // the line of the selected row; then the window that shows it.
        let mut all: Vec<Line<'static>> = Vec::new();
        let mut selected_line = 0;
        for (i, row) in rows.iter().enumerate() {
            let tree_row = AgentTreeRow {
                entry: row.entry.clone(),
                depth: 0,
                child_count: 0,
            };
            let is_selected = selected == Some(i);
            let mut line = row_line(&tree_row, now, is_selected);
            if !row.in_panel {
                line.spans.push(Span::styled("  · left the panel", dim));
            }
            if is_selected {
                selected_line = all.len();
            }
            all.push(line);
        }
        if !shells.is_empty() {
            all.push(Line::from(Span::styled(
                format!("  Background commands ({})", shells.len()),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            )));
            for (j, task) in shells.iter().enumerate() {
                let is_selected = selected == Some(rows.len() + j);
                let end = task.completed_at.unwrap_or(now);
                let line = Line::from(vec![
                    Span::raw(" "),
                    Span::styled(
                        if task.running { "●" } else { "✓" },
                        Style::default().fg(if task.running { Color::Green } else { Color::DarkGray }),
                    ),
                    Span::raw(" $ "),
                    Span::raw(one_line(&task.name).chars().take(60).collect::<String>()),
                    Span::styled(format!("  {}", task.status), dim),
                    Span::styled(
                        format!("  {}", crate::agents_panel::format_elapsed(end - task.started_at)),
                        dim,
                    ),
                    Span::styled("  [shell]", dim),
                ]);
                let line = if is_selected {
                    selected_line = all.len();
                    line.style(Style::default().add_modifier(Modifier::REVERSED))
                } else {
                    line
                };
                all.push(line);
            }
        }
        let viewport = (inner.height as usize).max(1);
        let start = if selected_line >= viewport { selected_line + 1 - viewport } else { 0 };
        lines.extend(all.into_iter().skip(start).take(viewport));
    }
    frame.render_widget(Paragraph::new(lines), inner);

    if let Some(text) = crate::tasks_overlay::live_message(&app.agent_tasks.message) {
        let message_area = Rect {
            x: dialog.x + 1,
            y: dialog.y + dialog.height.saturating_sub(3),
            width: dialog.width.saturating_sub(2),
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {}", one_line(text)),
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            ))),
            message_area,
        );
    }
    let hint_area = Rect {
        x: dialog.x + 1,
        y: dialog.y + dialog.height.saturating_sub(2),
        width: dialog.width.saturating_sub(2),
        height: 1,
    };
    let key = Style::default().fg(Color::DarkGray).add_modifier(Modifier::BOLD);
    let hint = Line::from(vec![
        Span::styled("↑↓ ", key),
        Span::raw("select  "),
        Span::styled("enter ", key),
        Span::raw("open transcript  "),
        Span::styled("x ", key),
        Span::raw("stop / dismiss  "),
        Span::styled("esc ", key),
        Span::raw("close  "),
        Span::styled("/tasklist /stopall /bg", key),
    ]);
    frame.render_widget(Paragraph::new(hint), hint_area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents_panel::AgentsPanelState;
    use claurst_core::agent_registry::{AgentKind, AgentSpec, AgentStatus, DEFAULT_RETENTION};
    use claurst_core::config::Config;
    use claurst_core::cost::CostTracker;
    use claurst_query::AgentSession;
    use crossterm::event::{KeyEventKind, KeyEventState};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::sync::Arc;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn screen(app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(120, 34)).unwrap();
        terminal.draw(|f| crate::render::render_app(f, app)).unwrap();
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn agent(r: &Arc<AgentRegistry>, id: &str, name: &str) -> Arc<AgentSession> {
        let spec = AgentSpec::new(id, name, AgentKind::Background);
        let tracker = CostTracker::new();
        let session = AgentSession::new(r.clone(), spec.clone(), tracker.clone(), "the task");
        r.register(spec, tracker);
        session.attach();
        session
    }

    /// /tasks lists running agents and finished ones, including those that
    /// left the panel; Enter opens the transcript view; x stops a running
    /// agent and dismisses finished rows; it opens immediately (also mid-turn).
    /// Final wave I3: every chord-only panel action has a slash command that
    /// runs at once, also mid-turn.
    #[test]
    fn slash_commands_for_the_chord_only_actions_run_mid_turn() {
        let r = Arc::new(AgentRegistry::new(DEFAULT_RETENTION));
        let mut app = App::new(Config::default(), CostTracker::new());
        app.agents_panel = AgentsPanelState::with_registry(r.clone());
        app.is_streaming = true; // a main turn is running
        // /tasklist toggles the team task list.
        assert!(app.run_immediate_slash_command("/tasklist"));
        assert!(app.tasks_overlay.visible);
        assert!(app.run_immediate_slash_command("/tasklist"));
        assert!(!app.tasks_overlay.visible);
        // /stopall asks for confirmation, then stops the background agents.
        agent(&r, "s1", "stop me one");
        let token = tokio_util::sync::CancellationToken::new();
        r.set_cancel_token("s1", token.clone());
        assert!(app.run_immediate_slash_command("/stopall"));
        assert!(!token.is_cancelled(), "the first /stopall only asks");
        assert!(app.run_immediate_slash_command("/stopall"));
        assert!(token.is_cancelled(), "the second stops");
        // /bg signals the foreground job.
        let jobs = claurst_core::foreground_jobs::global_foreground_jobs();
        let job = jobs.register("agent: fw slash bg".to_string());
        assert!(app.run_immediate_slash_command("/bg"));
        assert!(
            futures::FutureExt::now_or_never(job.backgrounded()).is_some(),
            "the foreground job was signalled to move"
        );
        // Through the normal (idle) path too.
        app.is_streaming = false;
        assert!(app.intercept_slash_command_with_args("tasklist", ""));
        assert!(app.tasks_overlay.visible);
    }

    /// Final wave M3: background shell tasks (Ctrl+B'd or run_in_background
    /// Bash) are listed in their own section; x stops one, Enter shows its
    /// last output line.
    #[test]
    fn background_shell_tasks_are_listed_and_can_be_stopped() {
        let r = Arc::new(AgentRegistry::new(DEFAULT_RETENTION));
        let mut app = App::new(Config::default(), CostTracker::new());
        app.agents_panel = AgentsPanelState::with_registry(r.clone());
        let token = tokio_util::sync::CancellationToken::new();
        let mut task = claurst_core::tasks::BackgroundTask::new("sleep 300 && echo m3-shell".to_string());
        task.cancel_token = Some(token.clone());
        let id = task.id.clone();
        let _ = claurst_core::tasks::global_registry().register(task);
        claurst_core::tasks::global_registry().append_output(&id, "first line of m3 output");
        app.open_agent_tasks();
        let text = screen(&app);
        assert!(text.contains("Background commands ("), "{text}");
        assert!(text.contains("$ sleep 300 && echo m3-shell") && text.contains("[shell]"), "{text}");
        // Select it (other tests' shell tasks share the process registry,
        // so select by id rather than by counting rows).
        assert!(shell_task_rows(&r).iter().any(|s| s.id == id));
        app.agent_tasks.selected_id = Some(id.clone());
        app.handle_key_event(key(KeyCode::Enter));
        let text = screen(&app);
        assert!(text.contains("first line of m3 output"), "{text}");
        app.handle_key_event(key(KeyCode::Char('x')));
        assert!(token.is_cancelled(), "x stops the shell task");
        let text = screen(&app);
        assert!(text.contains("Stopping sleep 300"), "{text}");
    }

    #[test]
    fn tasks_lists_agents_opens_transcripts_and_stops_or_dismisses() {
        let r = Arc::new(AgentRegistry::new(DEFAULT_RETENTION));
        let mut app = App::new(Config::default(), CostTracker::new());
        app.agents_panel = AgentsPanelState::with_registry(r.clone());

        // An agent that finished long ago and left the panel.
        agent(&r, "gone", "early bird");
        r.finish("gone", AgentStatus::Done, Some("all done".into()));
        r.prune_expired(Utc::now() + DEFAULT_RETENTION + chrono::Duration::seconds(5));
        assert!(app.agents_panel.rows(Utc::now()).is_empty(), "not in the panel any more");
        // A running agent, and one that just finished.
        agent(&r, "busy", "busy bee");
        let token = tokio_util::sync::CancellationToken::new();
        r.set_cancel_token("busy", token.clone());
        agent(&r, "fresh", "fresh finish");
        r.finish("fresh", AgentStatus::Done, None);

        app.is_streaming = true; // a main turn is running
        assert!(app.run_immediate_slash_command("/tasks"));
        assert!(app.agent_tasks.visible);
        assert!(!app.run_immediate_slash_command("/compact"));
        let text = screen(&app);
        assert!(text.contains("Agents (1 running, 2 finished)"), "{text}");
        let row = |needle: &str| {
            text.lines()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing:\n{text}"))
        };
        assert!(row("busy bee") < row("fresh finish") && row("fresh finish") < row("early bird"), "{text}");
        assert!(text.lines().nth(row("early bird")).unwrap().contains("left the panel"), "{text}");

        // x on the running row stops it (its token), the row stays; the
        // feedback is drawn inside the list.
        app.handle_key_event(key(KeyCode::Char('x')));
        assert!(token.is_cancelled());
        let text = screen(&app);
        assert!(text.contains("Stopping busy bee."), "{text}");
        // Down twice to the old agent; Enter opens its transcript view.
        app.handle_key_event(key(KeyCode::Down));
        app.handle_key_event(key(KeyCode::Down));
        app.handle_key_event(key(KeyCode::Enter));
        assert!(!app.agent_tasks.visible);
        assert_eq!(app.agent_view().map(|v| v.agent_id.as_str()), Some("gone"));
        app.close_agent_view();

        // Back in /tasks: x dismisses the finished rows (live and history).
        app.open_agent_tasks();
        app.handle_key_event(key(KeyCode::Down));
        app.handle_key_event(key(KeyCode::Char('x')));
        assert!(r.get("fresh").is_none(), "dismissed");
        // The selection moved to its neighbour, the history row.
        app.handle_key_event(key(KeyCode::Char('x')));
        assert!(r.get_known("gone").is_none(), "history row dismissed");
        app.handle_key_event(key(KeyCode::Esc));
        assert!(!app.agent_tasks.visible);
    }
}
