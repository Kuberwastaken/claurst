//! Task list overlay (Ctrl+T): the shared task list, live.
//!
//! Shows:
//! - Title with counts: "Tasks (N pending, M in_progress, K completed)"
//! - The tasks grouped by state (pending, in progress, completed, other),
//!   one line each: status badge, subject, owner (agent name), team and the
//!   tasks blocking it (unfinished blockers in red, finished ones dimmed).
//! - Scrollable list if it does not fit
//!
//! The list is refreshed every frame while open, from the same store the
//! model writes with TaskCreate / TaskUpdate (`claurst_tools::TASK_STORE`).
//!
//! Keyboard:
//! - Arrow up/down: navigate task list
//! - Enter: toggle status (pending→in_progress→completed→pending); a task
//!   whose blockers are not completed cannot be moved to in_progress
//! - Escape/Q (or Ctrl+T again): close overlay

use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;
use std::sync::Arc;

use crate::overlays::centered_rect;
use claurst_tools::TaskStatus;

// ---------------------------------------------------------------------------
// Helper functions for TaskStatus (defined in cc_tools)
// ---------------------------------------------------------------------------

/// Get the status badge symbol shown in the list.
fn status_badge(status: &TaskStatus) -> &'static str {
    match status {
        TaskStatus::Pending => "⏳",
        TaskStatus::InProgress => "🟡",
        TaskStatus::Completed => "✅",
        TaskStatus::Deleted => "🗑",
        TaskStatus::Running => "▶",
        TaskStatus::Failed => "❌",
    }
}

/// Cycle to next status in the UI flow: pending→in_progress→completed→pending.
/// Running, Failed, and Deleted are treated specially (skip to Pending when cycling).
pub fn next_status(status: &TaskStatus) -> TaskStatus {
    match status {
        TaskStatus::Pending => TaskStatus::InProgress,
        TaskStatus::InProgress => TaskStatus::Completed,
        TaskStatus::Completed | TaskStatus::Running | TaskStatus::Failed | TaskStatus::Deleted => TaskStatus::Pending,
    }
}

/// Section a task is listed under (also its sort order).
fn section(status: &TaskStatus) -> u8 {
    match status {
        TaskStatus::Pending => 0,
        TaskStatus::InProgress => 1,
        TaskStatus::Completed => 2,
        _ => 3, // Deleted, Running, Failed
    }
}

fn section_title(section: u8) -> &'static str {
    match section {
        0 => "Pending",
        1 => "In progress",
        2 => "Completed",
        _ => "Other",
    }
}

// ---------------------------------------------------------------------------
// Task display model (minimal version for the overlay)
// ---------------------------------------------------------------------------

/// One blocker of a listed task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockerDisplay {
    pub id: String,
    pub subject: String,
    /// The blocker is completed (it no longer blocks).
    pub done: bool,
}

#[derive(Debug, Clone)]
pub struct TaskDisplay {
    pub id: String,
    pub subject: String,
    pub status: TaskStatus,
    /// Owner shown in the list: the agent's name when the owner is a known
    /// agent, else the owner text.
    pub owner: Option<String>,
    /// Team the task belongs to.
    pub team: Option<String>,
    /// The tasks it is blocked by (missing, i.e. deleted, ones are left out).
    pub blocked_by: Vec<BlockerDisplay>,
}

impl TaskDisplay {
    /// Blockers not completed yet.
    pub fn open_blockers(&self) -> usize {
        self.blocked_by.iter().filter(|b| !b.done).count()
    }
}

/// The name to show for an owner: the stored name, else the name of the
/// agent with that id in the live registry, else the owner text.
fn owner_label(task: &claurst_tools::Task) -> Option<String> {
    let owner = task.owner.as_deref()?;
    Some(
        task.owner_name
            .clone()
            .or_else(|| {
                claurst_core::agent_registry::global_agent_registry()
                    .get_known(owner)
                    .map(|e| e.name)
            })
            .unwrap_or_else(|| owner.to_string()),
    )
}

// ---------------------------------------------------------------------------
// Tasks overlay state
// ---------------------------------------------------------------------------

/// State for the tasks progress overlay (Ctrl+T).
pub struct TasksOverlay {
    pub visible: bool,
    pub tasks: Vec<TaskDisplay>,
    pub selected_idx: usize,
    pub scroll_offset: u16,
    /// Timestamp of last refresh to debounce reloads.
    pub last_refresh: Option<std::time::Instant>,
    /// A message shown inside the list (e.g. why a task cannot start), with
    /// when it was set; it fades after [`OVERLAY_MESSAGE_SECS`]. Toasts are
    /// not drawn while a dialog is open, so the list shows its own.
    pub message: Option<(String, std::time::Instant)>,
}

/// How long a message stays inside the task list or the `/tasks` list.
pub const OVERLAY_MESSAGE_SECS: u64 = 8;

/// The message to draw now: set less than [`OVERLAY_MESSAGE_SECS`] ago.
pub fn live_message(message: &Option<(String, std::time::Instant)>) -> Option<&str> {
    message
        .as_ref()
        .filter(|(_, at)| at.elapsed() < std::time::Duration::from_secs(OVERLAY_MESSAGE_SECS))
        .map(|(text, _)| text.as_str())
}

impl TasksOverlay {
    /// Create a new overlay in hidden state.
    pub fn new() -> Self {
        Self {
            visible: false,
            tasks: Vec::new(),
            selected_idx: 0,
            scroll_offset: 0,
            last_refresh: None,
            message: None,
        }
    }

    /// Toggle visibility (open/close). Opening loads the list at once.
    pub fn toggle(&mut self) {
        self.visible = !self.visible;
        if self.visible {
            self.refresh_tasks(&claurst_tools::TASK_STORE);
        } else {
            self.scroll_offset = 0;
            self.selected_idx = 0;
        }
    }

    /// Close the overlay.
    pub fn close(&mut self) {
        self.message = None;
        self.visible = false;
        self.scroll_offset = 0;
        self.selected_idx = 0;
    }

    /// Update the task list from the global task store.
    /// Converts tasks from the cc_tools task store to display models.
    ///
    /// This should be called periodically (e.g., every frame) to keep the
    /// overlay in sync with the global task state.
    pub fn refresh_tasks(&mut self, task_store: &Arc<dashmap::DashMap<String, claurst_tools::Task>>) {
        // Copy the tasks out first: resolving blockers reads other entries,
        // which must not happen while iterating the map.
        let all: Vec<claurst_tools::Task> = task_store.iter().map(|e| e.value().clone()).collect();
        let selected_id = self.tasks.get(self.selected_idx).map(|t| t.id.clone());
        self.tasks.clear();

        for task in &all {
            if task.status == TaskStatus::Deleted {
                continue;
            }
            let blocked_by = task
                .blocked_by
                .iter()
                .filter_map(|id| all.iter().find(|t| &t.id == id))
                .map(|b| BlockerDisplay {
                    id: b.id.clone(),
                    subject: b.subject.clone(),
                    done: b.status == TaskStatus::Completed,
                })
                .collect();
            self.tasks.push(TaskDisplay {
                id: task.id.clone(),
                subject: task.subject.clone(),
                status: task.status.clone(),
                owner: owner_label(task),
                team: task.team.clone(),
                blocked_by,
            });
        }

        // Sort: pending first, then in_progress, then completed
        self.tasks.sort_by(|a, b| {
            section(&a.status)
                .cmp(&section(&b.status))
                .then_with(|| a.subject.cmp(&b.subject))
                .then_with(|| a.id.cmp(&b.id))
        });

        // Keep the selection on the same task when it moved (e.g. it changed
        // state); else clamp it to the list.
        if let Some(index) = selected_id.and_then(|id| self.tasks.iter().position(|t| t.id == id)) {
            self.selected_idx = index;
        }
        if self.tasks.is_empty() {
            self.selected_idx = 0;
        } else if self.selected_idx >= self.tasks.len() {
            self.selected_idx = self.tasks.len() - 1;
        }

        self.last_refresh = Some(std::time::Instant::now());
    }

    /// Navigate to previous task in the list.
    pub fn select_prev(&mut self) {
        if !self.tasks.is_empty() {
            if self.selected_idx == 0 {
                self.selected_idx = self.tasks.len() - 1;
            } else {
                self.selected_idx -= 1;
            }
            self.ensure_visible();
        }
    }

    /// Navigate to next task in the list.
    pub fn select_next(&mut self) {
        if !self.tasks.is_empty() {
            self.selected_idx = (self.selected_idx + 1) % self.tasks.len();
            self.ensure_visible();
        }
    }

    /// Ensure the selected item is within the scrolling viewport. The
    /// renderer also keeps the selected line in view (section headers take
    /// lines too); this keeps the offset sensible between frames.
    fn ensure_visible(&mut self) {
        const VIEWPORT_HEIGHT: usize = 20;
        if self.selected_idx < self.scroll_offset as usize {
            self.scroll_offset = self.selected_idx as u16;
        } else if self.selected_idx >= self.scroll_offset as usize + VIEWPORT_HEIGHT {
            self.scroll_offset = (self.selected_idx - VIEWPORT_HEIGHT + 1) as u16;
        }
    }

    /// Get the status of the currently selected task, if any.
    pub fn selected_status(&self) -> Option<TaskStatus> {
        self.tasks.get(self.selected_idx).map(|t| t.status.clone())
    }

    /// Cycle the selected task's status to the next state.
    /// Returns the new status if successful.
    pub fn cycle_selected_status(&mut self) -> Option<TaskStatus> {
        if let Some(task) = self.tasks.get_mut(self.selected_idx) {
            task.status = next_status(&task.status);
            Some(task.status.clone())
        } else {
            None
        }
    }

    /// Cycle the selected task's status and persist it to the global task
    /// store. Returns the task ID and new status, `Ok(None)` with no task
    /// selected, or the reason when refused (a task with unfinished
    /// blockers cannot move to in_progress).
    pub fn cycle_and_persist_status(&mut self) -> Result<Option<(String, TaskStatus)>, String> {
        let Some(task) = self.tasks.get(self.selected_idx) else {
            return Ok(None);
        };
        let task_id = task.id.clone();
        let new_status = next_status(&task.status);

        // Update the global task store (blocker rule applies).
        claurst_tools::tasks::set_status_checked(&task_id, new_status.clone())?;

        // Update local display
        if let Some(local_task) = self.tasks.get_mut(self.selected_idx) {
            local_task.status = new_status.clone();
        }

        Ok(Some((task_id, new_status)))
    }

    /// Get statistics for the title bar.
    fn stats(&self) -> (usize, usize, usize) {
        let pending = self.tasks.iter().filter(|t| matches!(t.status, TaskStatus::Pending)).count();
        let in_progress = self
            .tasks
            .iter()
            .filter(|t| matches!(t.status, TaskStatus::InProgress))
            .count();
        let completed = self
            .tasks
            .iter()
            .filter(|t| matches!(t.status, TaskStatus::Completed))
            .count();
        (pending, in_progress, completed)
    }
}

impl Default for TasksOverlay {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// One task's line: badge, subject, owner, team, blockers.
fn task_line(task: &TaskDisplay, selected: bool) -> Line<'static> {
    let dim = Style::default().fg(Color::DarkGray);
    let mut spans = vec![
        Span::raw("  "),
        Span::styled(
            format!("[{}]", status_badge(&task.status)),
            Style::default().fg(Color::Yellow),
        ),
        Span::raw(" "),
        Span::raw(crate::agents_panel::one_line(&task.subject)),
    ];
    match &task.owner {
        Some(owner) => spans.push(Span::styled(
            format!("  · {}", crate::agents_panel::one_line(owner)),
            Style::default().fg(Color::Cyan),
        )),
        None => spans.push(Span::styled("  · unowned", dim)),
    }
    if let Some(team) = &task.team {
        spans.push(Span::styled(
            format!("  [team {}]", crate::agents_panel::one_line(team)),
            dim,
        ));
    }
    if !task.blocked_by.is_empty() {
        let open = task.open_blockers();
        spans.push(Span::styled(
            "  blocked by: ",
            if open > 0 { Style::default().fg(Color::Red) } else { dim },
        ));
        for (i, blocker) in task.blocked_by.iter().enumerate() {
            if i > 0 {
                spans.push(Span::styled(", ", dim));
            }
            let style = if blocker.done {
                dim.add_modifier(Modifier::CROSSED_OUT)
            } else {
                Style::default().fg(Color::Red)
            };
            spans.push(Span::styled(crate::agents_panel::one_line(&blocker.subject), style));
        }
    }
    let line = Line::from(spans);
    if selected {
        line.style(Style::default().add_modifier(Modifier::BOLD | Modifier::REVERSED))
    } else {
        line
    }
}

/// The overlay's lines (section headers and task lines) and the line index
/// of the selected task.
fn overlay_lines(overlay: &TasksOverlay) -> (Vec<Line<'static>>, usize) {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut selected_line = 0;
    let mut current_section = None;
    for (i, task) in overlay.tasks.iter().enumerate() {
        let sec = section(&task.status);
        if current_section != Some(sec) {
            current_section = Some(sec);
            let count = overlay.tasks.iter().filter(|t| section(&t.status) == sec).count();
            lines.push(Line::from(Span::styled(
                format!("{} ({})", section_title(sec), count),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            )));
        }
        if i == overlay.selected_idx {
            selected_line = lines.len();
        }
        lines.push(task_line(task, i == overlay.selected_idx));
    }
    (lines, selected_line)
}

/// Render the tasks overlay into the frame.
pub fn render_tasks_overlay(frame: &mut Frame, overlay: &TasksOverlay, area: Rect) {
    if !overlay.visible {
        return;
    }

    let dialog_width = 100u16.min(area.width.saturating_sub(2));
    let dialog_height = 28u16.min(area.height.saturating_sub(2));
    let dialog_area = centered_rect(dialog_width, dialog_height, area);

    frame.render_widget(Clear, dialog_area);

    // Get statistics for title
    let (pending, in_progress, completed) = overlay.stats();
    let title_text = format!("Tasks ({} pending, {} in_progress, {} completed)",
                             pending, in_progress, completed);

    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" {} ", title_text))
        .border_style(Style::default().fg(Color::Cyan));

    frame.render_widget(block, dialog_area);

    let inner = Rect {
        x: dialog_area.x + 1,
        y: dialog_area.y + 1,
        width: dialog_area.width.saturating_sub(2),
        height: dialog_area.height.saturating_sub(4), // Leave room for message and hint
    };

    // Build task lines
    let mut lines: Vec<Line<'static>> = Vec::new();

    if overlay.tasks.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (no tasks)",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        let (all, selected_line) = overlay_lines(overlay);
        let viewport_height = (inner.height as usize).max(1);
        // Keep the selected task in view (headers take lines too).
        let mut start = (overlay.scroll_offset as usize).min(all.len().saturating_sub(1));
        if selected_line < start {
            start = selected_line;
        } else if selected_line >= start + viewport_height {
            start = selected_line + 1 - viewport_height;
        }
        let more_below = start + viewport_height < all.len();
        let take = if more_below { viewport_height.saturating_sub(1) } else { viewport_height };
        lines.extend(all.into_iter().skip(start).take(take));

        // Show scroll indicator if needed
        if more_below {
            lines.push(Line::from(Span::styled(
                "  ... more tasks below",
                Style::default().fg(Color::DarkGray).add_modifier(Modifier::ITALIC),
            )));
        }
    }

    frame.render_widget(Paragraph::new(lines), inner);

    // Message line (above the hint), e.g. why a task cannot start.
    if let Some(text) = live_message(&overlay.message) {
        let message_area = Rect {
            x: dialog_area.x + 1,
            y: dialog_area.y + dialog_area.height.saturating_sub(3),
            width: dialog_area.width.saturating_sub(2),
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {}", crate::agents_panel::one_line(text)),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ))),
            message_area,
        );
    }

    // Hint footer
    let hint_area = Rect {
        x: dialog_area.x + 1,
        y: dialog_area.y + dialog_area.height - 2,
        width: dialog_area.width.saturating_sub(2),
        height: 1,
    };

    let hint = Line::from(vec![
        Span::styled("↑↓ ", Style::default().fg(Color::DarkGray)),
        Span::raw("Navigate  "),
        Span::styled("Enter ", Style::default().fg(Color::DarkGray)),
        Span::raw("Toggle  "),
        Span::styled("Esc/Q ", Style::default().fg(Color::DarkGray)),
        Span::raw("Close  "),
        Span::styled("(opened with Ctrl+T or /tasklist)", Style::default().fg(Color::DarkGray)),
    ]);

    frame.render_widget(Paragraph::new(hint), hint_area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn screen(overlay: &TasksOverlay) -> String {
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|f| render_tasks_overlay(f, overlay, f.area()))
            .unwrap();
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

    fn insert(store: &dashmap::DashMap<String, claurst_tools::Task>, id: &str, subject: &str, status: TaskStatus) {
        let now = chrono::Utc::now();
        store.insert(
            id.to_string(),
            claurst_tools::Task {
                id: id.to_string(),
                subject: subject.to_string(),
                description: String::new(),
                status,
                owner: None,
                owner_name: None,
                team: None,
                blocks: vec![],
                blocked_by: vec![],
                metadata: None,
                output: None,
                created_at: now,
                updated_at: now,
            },
        );
    }

    /// T7: Ctrl+T lists the team's tasks by state with owner names, teams
    /// and blockers (open ones distinguished from finished ones).
    #[test]
    fn the_list_groups_by_state_and_shows_owners_teams_and_blockers() {
        let store = Arc::new(dashmap::DashMap::new());
        insert(&store, "t1", "write schema", TaskStatus::Completed);
        insert(&store, "t2", "build api", TaskStatus::Pending);
        insert(&store, "t3", "write docs", TaskStatus::InProgress);
        insert(&store, "t4", "ship it", TaskStatus::Pending);
        insert(&store, "gone", "deleted one", TaskStatus::Deleted);
        {
            let mut t2 = store.get_mut("t2").unwrap();
            t2.blocked_by = vec!["t1".into(), "t3".into()];
            t2.team = Some("alpha".into());
            let mut t3 = store.get_mut("t3").unwrap();
            t3.owner = Some("agent-0@alpha".into());
            t3.owner_name = Some("alice".into());
            t3.team = Some("alpha".into());
        }
        {
            let mut t4 = store.get_mut("t4").unwrap();
            t4.owner = Some("the night shift".into());
        }
        let mut overlay = TasksOverlay::new();
        overlay.visible = true;
        overlay.refresh_tasks(&store);
        assert_eq!(overlay.tasks.len(), 4, "deleted tasks are not listed");
        let text = screen(&overlay);
        assert!(text.contains("Tasks (2 pending, 1 in_progress, 1 completed)"), "{text}");
        let row = |needle: &str| {
            text.lines()
                .position(|l| l.contains(needle))
                .unwrap_or_else(|| panic!("{needle} missing:\n{text}"))
        };
        let (pending, progress, completed) = (row("Pending (2)"), row("In progress (1)"), row("Completed (1)"));
        assert!(pending < row("build api") && row("build api") < progress, "{text}");
        // ("] subject" finds the task's own line, not a blocked-by mention.)
        assert!(progress < row("] write docs") && row("] write docs") < completed, "{text}");
        assert!(completed < row("] write schema"), "{text}");
        let api = text.lines().nth(row("build api")).unwrap();
        assert!(api.contains("· unowned") && api.contains("[team alpha]"), "{api}");
        assert!(api.contains("blocked by: write schema, write docs"), "{api}");
        assert_eq!(overlay.tasks.iter().find(|t| t.id == "t2").unwrap().open_blockers(), 1, "t1 is done, t3 is not");
        let docs = text.lines().nth(row("] write docs")).unwrap();
        assert!(docs.contains("· alice"), "owner shown by agent name: {docs}");
        assert!(text.lines().nth(row("ship it")).unwrap().contains("· the night shift"));
    }

    /// Enter cycles the status through the store's checked path: a blocked
    /// task does not move to in_progress, and the reason is returned.
    #[test]
    fn enter_on_a_blocked_task_is_refused() {
        let store = &claurst_tools::TASK_STORE;
        insert(store, "ov-blocker", "ov blocker", TaskStatus::Pending);
        insert(store, "ov-blocked", "ov blocked", TaskStatus::Pending);
        store.get_mut("ov-blocked").unwrap().blocked_by = vec!["ov-blocker".into()];
        let mut overlay = TasksOverlay::new();
        overlay.visible = true;
        overlay.refresh_tasks(store);
        overlay.selected_idx = overlay.tasks.iter().position(|t| t.id == "ov-blocked").unwrap();
        let refused = overlay.cycle_and_persist_status().unwrap_err();
        assert!(refused.contains("blocked by 1 unfinished task"), "{refused}");
        // The reason is shown inside the list (toasts are hidden under it).
        overlay.message = Some((refused.clone(), std::time::Instant::now()));
        let text = screen(&overlay);
        assert!(text.contains("is blocked by 1 unfinished task"), "{text}");
        assert_eq!(store.get("ov-blocked").unwrap().status, TaskStatus::Pending);
        // Finish the blocker (pending -> in_progress -> completed), then the
        // blocked task can start.
        overlay.refresh_tasks(store);
        overlay.selected_idx = overlay.tasks.iter().position(|t| t.id == "ov-blocker").unwrap();
        assert_eq!(overlay.cycle_and_persist_status().unwrap().unwrap().1, TaskStatus::InProgress);
        overlay.refresh_tasks(store);
        overlay.selected_idx = overlay.tasks.iter().position(|t| t.id == "ov-blocker").unwrap();
        assert_eq!(overlay.cycle_and_persist_status().unwrap().unwrap().1, TaskStatus::Completed);
        overlay.refresh_tasks(store);
        overlay.selected_idx = overlay.tasks.iter().position(|t| t.id == "ov-blocked").unwrap();
        assert_eq!(overlay.cycle_and_persist_status().unwrap().unwrap().1, TaskStatus::InProgress);
        store.remove("ov-blocker");
        store.remove("ov-blocked");
    }

    /// Review finding 3: through the real keys, Enter on a blocked task in
    /// Ctrl+T shows the reason inside the list (a toast would be hidden).
    #[test]
    fn the_refusal_is_visible_while_the_list_is_open() {
        use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
        let store = &claurst_tools::TASK_STORE;
        insert(store, "vis-blocker", "aaa vis blocker", TaskStatus::Pending);
        insert(store, "vis-blocked", "aaa vis blocked", TaskStatus::Pending);
        store.get_mut("vis-blocked").unwrap().blocked_by = vec!["vis-blocker".into()];
        let mut app = crate::app::App::new(
            claurst_core::config::Config::default(),
            claurst_core::cost::CostTracker::new(),
        );
        let key = |code, modifiers| KeyEvent { code, modifiers, kind: KeyEventKind::Press, state: KeyEventState::NONE };
        app.handle_key_event(key(KeyCode::Char('t'), KeyModifiers::CONTROL));
        assert!(app.tasks_overlay.visible);
        let index = app.tasks_overlay.tasks.iter().position(|t| t.id == "vis-blocked").unwrap();
        app.tasks_overlay.selected_idx = index;
        app.handle_key_event(key(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.tasks_overlay.visible, "the list stays open");
        let mut terminal = Terminal::new(TestBackend::new(120, 34)).unwrap();
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let buf = terminal.backend().buffer();
        let text: String = (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>() + "\n")
            .collect();
        assert!(text.contains("is blocked by 1 unfinished task"), "{text}");
        assert_eq!(store.get("vis-blocked").unwrap().status, TaskStatus::Pending);
        store.remove("vis-blocker");
        store.remove("vis-blocked");
    }
}
