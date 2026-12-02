//! Live agent panel, drawn directly under the prompt input.
//!
//! One row per sub-agent from the core agent registry, nested as a tree:
//!
//! ```text
//!  ● explore auth module (+1)  Grep  12s  3.4k tokens  [bg]
//!    ● read config files  thinking  4s  812 tokens
//!  ✓ summarize tests  done  41s  9.1k tokens
//! ```
//!
//! The panel takes no rows when there are no agents, at most
//! [`MAX_VISIBLE_ROWS`] rows, then a `+N more` line. Finished agents stay for
//! the registry's retention (30 s) and then leave; after a successful agent
//! leaves, the footer shows [`TASKS_HINT`] for [`TASKS_HINT_DURATION`].
//!
//! Keys: Down from an empty prompt focuses the panel, Up/Down move, Up on the
//! first row or Esc returns to the prompt, typing returns to the prompt with
//! the keystroke. Enter opens the selected agent's live view (see
//! `agent_view.rs`); `x` stops a running agent (and the agents it started)
//! or dismisses a finished row.

use crate::agents_view::{AgentInfo, AgentRole, AgentStatus as MenuAgentStatus};
use crate::app::App;
use chrono::{DateTime, Duration, Utc};
use claurst_core::agent_registry::{
    global_agent_registry, AgentActivity, AgentEntry, AgentKind, AgentRegistry,
    AgentRegistryEvent, AgentStatus, AgentTreeRow,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use std::cell::Cell;
use std::sync::Arc;
use tokio::sync::broadcast;

/// Agent rows shown before the `+N more` line.
pub const MAX_VISIBLE_ROWS: usize = 8;

/// Footer hint shown after a successful agent leaves the panel.
pub const TASKS_HINT: &str = "/tasks to see agents";

/// How long [`TASKS_HINT`] stays in the footer.
pub const TASKS_HINT_DURATION: Duration = Duration::seconds(30);

/// Longest name / activity / team text before it is cut with an ellipsis.
const NAME_MAX_CHARS: usize = 40;
const ACTIVITY_MAX_CHARS: usize = 32;
const TEAM_MAX_CHARS: usize = 24;

/// Rows the panel needs for `total` agents: 0 when empty, one per agent up
/// to [`MAX_VISIBLE_ROWS`], plus one `+N more` line beyond that.
pub fn panel_height(total: usize) -> u16 {
    match total {
        0 => 0,
        n if n <= MAX_VISIBLE_ROWS => n as u16,
        _ => MAX_VISIBLE_ROWS as u16 + 1,
    }
}

/// Share of the terminal height the panel may take, as a fraction
/// (numerator, denominator). 2/5 keeps the full 8 rows + `+N more` on a
/// 24-row terminal while leaving short terminals room for the prompt.
const MAX_SCREEN_SHARE: (u16, u16) = (2, 5);

/// [`panel_height`] capped to the share of a `terminal_height`-row screen
/// the panel may use (at least 1 row while there are agents).
pub fn panel_height_within(total: usize, terminal_height: u16) -> u16 {
    let natural = panel_height(total);
    if natural == 0 {
        return 0;
    }
    let cap = (terminal_height.saturating_mul(MAX_SCREEN_SHARE.0) / MAX_SCREEN_SHARE.1).max(1);
    natural.min(cap)
}

/// For `total` agents in a panel `height` rows tall: how many agent rows
/// fit, and whether a `+N more` line follows them.
pub fn visible_rows(total: usize, height: u16) -> (usize, bool) {
    let height = height as usize;
    if total == 0 || height == 0 {
        (0, false)
    } else if total <= height && total <= MAX_VISIBLE_ROWS {
        (total, false)
    } else if height >= 2 {
        ((height - 1).min(MAX_VISIBLE_ROWS), true)
    } else {
        // One row only: show the (selected) agent, no room for the count.
        (1, false)
    }
}

/// Index of the first of `shown` agent rows, keeping `selected` in view.
pub fn window_start(total: usize, shown: usize, selected: Option<usize>) -> usize {
    if shown == 0 || total <= shown {
        return 0;
    }
    let last_start = total - shown;
    match selected {
        Some(sel) if sel >= shown => (sel + 1 - shown).min(last_start),
        _ => 0,
    }
}

/// Panel focus, selection and the footer-hint timer.
pub struct AgentsPanelState {
    registry: Arc<AgentRegistry>,
    events: broadcast::Receiver<AgentRegistryEvent>,
    /// The panel owns the keyboard (Up/Down/Enter/x/Esc).
    pub focused: bool,
    /// The selected agent. Selection follows the agent, not the row: when
    /// rows above it are pruned or inserted the highlight stays on it.
    selected_id: Option<String>,
    /// Row index of the selection when last resolved; used to land on a
    /// neighbour when the selected agent leaves.
    last_index: usize,
    tasks_hint_until: Option<DateTime<Utc>>,
    /// Ids of agents that ended `Done` and were still in the registry at
    /// the last tick. If the change subscription lags (events lost), a Done
    /// agent gone from the registry since then still starts the hint.
    done_ids: std::collections::HashSet<String>,
    /// Where the panel was drawn last frame (zero height when empty).
    pub last_area: Cell<Rect>,
}

impl AgentsPanelState {
    /// A panel over the process-wide agent registry.
    pub fn new() -> Self {
        Self::with_registry(global_agent_registry())
    }

    /// A panel over `registry` (tests use a private one).
    pub fn with_registry(registry: Arc<AgentRegistry>) -> Self {
        let events = registry.subscribe();
        Self {
            registry,
            events,
            focused: false,
            selected_id: None,
            last_index: 0,
            tasks_hint_until: None,
            done_ids: std::collections::HashSet::new(),
            last_area: Cell::new(Rect::default()),
        }
    }

    pub fn registry(&self) -> &Arc<AgentRegistry> {
        &self.registry
    }

    /// Rows to show at `now`, in tree order.
    pub fn rows(&self, now: DateTime<Utc>) -> Vec<AgentTreeRow> {
        self.registry.tree(now)
    }

    /// Per-frame upkeep: prune expired agents, start the footer hint when a
    /// successful agent left, keep the selection on a real row.
    pub fn tick(&mut self, now: DateTime<Utc>) {
        self.registry.prune_expired(now);
        let mut lagged = false;
        loop {
            match self.events.try_recv() {
                Ok(AgentRegistryEvent::Removed {
                    status: AgentStatus::Done,
                    ..
                }) => self.tasks_hint_until = Some(now + TASKS_HINT_DURATION),
                Ok(_) => {}
                Err(broadcast::error::TryRecvError::Lagged(_)) => lagged = true,
                Err(broadcast::error::TryRecvError::Empty)
                | Err(broadcast::error::TryRecvError::Closed) => break,
            }
        }
        let snapshot = self.registry.snapshot();
        if lagged {
            let still_there: std::collections::HashSet<&str> =
                snapshot.iter().map(|e| e.id.as_str()).collect();
            if self.done_ids.iter().any(|id| !still_there.contains(id.as_str())) {
                self.tasks_hint_until = Some(now + TASKS_HINT_DURATION);
            }
        }
        self.done_ids = snapshot
            .into_iter()
            .filter(|e| e.status == AgentStatus::Done)
            .map(|e| e.id)
            .collect();
        if self
            .tasks_hint_until
            .is_some_and(|until| now >= until)
        {
            self.tasks_hint_until = None;
        }
        let rows = self.registry.tree(now);
        if rows.is_empty() {
            self.blur();
        } else if let Some(index) = self.selected_index(&rows) {
            // Re-anchor: the same agent at its new row, or the neighbour
            // now at the old row when that agent has left.
            self.select_index(&rows, index);
        }
    }

    /// `true` while the footer should show [`TASKS_HINT`].
    pub fn tasks_hint_visible(&self, now: DateTime<Utc>) -> bool {
        self.tasks_hint_until.is_some_and(|until| now < until)
    }

    /// Focus the panel on its first row.
    pub fn focus(&mut self, rows: &[AgentTreeRow]) {
        self.focused = true;
        self.select_index(rows, 0);
    }

    pub fn blur(&mut self) {
        self.focused = false;
        self.selected_id = None;
        self.last_index = 0;
    }

    /// Id of the selected agent while focused.
    pub fn selected_id(&self) -> Option<&str> {
        if self.focused {
            self.selected_id.as_deref()
        } else {
            None
        }
    }

    /// Row of the selected agent in `rows` while focused. When that agent
    /// is no longer listed, the row now at its last position (clamped).
    pub fn selected_index(&self, rows: &[AgentTreeRow]) -> Option<usize> {
        if !self.focused || rows.is_empty() {
            return None;
        }
        self.selected_id
            .as_deref()
            .and_then(|id| rows.iter().position(|row| row.entry.id == id))
            .or(Some(self.last_index.min(rows.len() - 1)))
    }

    /// Select the agent at `index` in `rows` (no-op when out of range).
    pub fn select_index(&mut self, rows: &[AgentTreeRow], index: usize) {
        if let Some(row) = rows.get(index) {
            self.selected_id = Some(row.entry.id.clone());
            self.last_index = index;
        }
    }

    /// The selected row while focused.
    pub fn selected_row(&self, now: DateTime<Utc>) -> Option<AgentTreeRow> {
        let rows = self.rows(now);
        let index = self.selected_index(&rows)?;
        rows.into_iter().nth(index)
    }
}

impl Default for AgentsPanelState {
    fn default() -> Self {
        Self::new()
    }
}

/// `12s`, `3m 05s`, `1h 02m`.
pub fn format_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.num_seconds().max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// `812`, `3.4k`, `1.2M`.
pub fn format_tokens(tokens: u64) -> String {
    if tokens < 1_000 {
        tokens.to_string()
    } else if tokens < 1_000_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    }
}

/// `true` for Unicode General_Category=Cf (format) characters: bidi
/// embeddings/overrides/isolates (U+202A–U+202E, U+2066–U+2069), zero-width
/// space/joiners and LRM/RLM (U+200B–U+200F), word joiner and invisible
/// operators, BOM (U+FEFF), interlinear annotation, tags, and the rest of
/// the Cf set (Unicode 15.1). They are invisible or reorder the text around
/// them, so text from the model could make a row lie about what it shows.
pub fn is_format_char(c: char) -> bool {
    matches!(
        c as u32,
        0x00AD
            | 0x0600..=0x0605
            | 0x061C
            | 0x06DD
            | 0x070F
            | 0x0890..=0x0891
            | 0x08E2
            | 0x180E
            | 0x200B..=0x200F
            | 0x202A..=0x202E
            | 0x2060..=0x2064
            | 0x2066..=0x206F
            | 0xFEFF
            | 0xFFF9..=0xFFFB
            | 0x110BD
            | 0x110CD
            | 0x13430..=0x1343F
            | 0x1BCA0..=0x1BCA3
            | 0x1D173..=0x1D17A
            | 0xE0001
            | 0xE0020..=0xE007F
    )
}

/// Characters of agent-supplied text looked at per row. A row shows a few
/// dozen columns, so this bounds the per-frame work even for megabytes of
/// text (e.g. a name made of combining marks).
pub const MAX_SCAN_CHARS: usize = 1024;

/// Zero-width characters (combining / non-spacing marks) kept after one
/// visible character; longer runs ("zalgo" text) are cut.
pub const MAX_ZERO_WIDTH_RUN: usize = 2;

/// Make agent-supplied text (names, activities, errors; possibly model
/// output) safe for one panel row: the first non-blank line, trimmed,
/// with control characters (Cc) turned into spaces and format characters
/// (Cf: bidi overrides, zero-width characters, BOM, ...) dropped; runs of
/// zero-width marks are capped and at most [`MAX_SCAN_CHARS`] are read.
pub fn one_line(text: &str) -> String {
    use unicode_width::UnicodeWidthChar;
    // Bounded scan: never walk more than MAX_SCAN_CHARS of the input.
    let mut line = String::new();
    let mut zero_width_run = 0;
    for c in text.chars().take(MAX_SCAN_CHARS) {
        if c == '\n' {
            if line.trim().is_empty() {
                line.clear();
                zero_width_run = 0;
                continue;
            }
            break;
        }
        if is_format_char(c) {
            continue;
        }
        // Control characters (no display width) become a space.
        let c = if c.is_control() { ' ' } else { c };
        match c.width() {
            Some(0) => {
                // A mark with nothing visible before it, or past the run
                // limit, is dropped.
                if line.is_empty() || zero_width_run >= MAX_ZERO_WIDTH_RUN {
                    continue;
                }
                zero_width_run += 1;
            }
            Some(_) => zero_width_run = 0,
            None => continue,
        }
        line.push(c);
    }
    line.trim().to_string()
}

/// Cut `text` to at most `max` terminal columns (by display width, so wide
/// CJK/emoji characters count double) and at most `4 * max` characters (so
/// zero-width characters cannot make it unbounded), ending in `…` when cut.
fn truncate(text: &str, max: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    let char_limit = max.saturating_mul(4).max(1);
    let mut out = String::new();
    // `out` length (bytes) at the last point where it still fit `max - 1`
    // columns, i.e. where an ellipsis can be appended.
    let mut fits_with_ellipsis = 0;
    let mut used = 0;
    let mut cut = false;
    for (count, c) in text.chars().enumerate() {
        let w = c.width().unwrap_or(0);
        if used + w > max || count == char_limit {
            cut = true;
            break;
        }
        used += w;
        out.push(c);
        if used < max {
            fits_with_ellipsis = out.len();
        }
    }
    if !cut {
        return out;
    }
    out.truncate(fits_with_ellipsis);
    out.push('…');
    out
}

fn status_glyph(status: &AgentStatus) -> (&'static str, Color) {
    match status {
        AgentStatus::Running => ("●", Color::Green),
        AgentStatus::Waiting => ("◐", Color::Yellow),
        AgentStatus::Done => ("✓", Color::Green),
        AgentStatus::Failed(_) => ("✗", Color::Red),
        AgentStatus::Stopped => ("■", Color::DarkGray),
    }
}

/// What the activity column says: live activity while running, the end
/// state after.
fn activity_text(entry: &AgentEntry) -> String {
    match &entry.status {
        AgentStatus::Running => entry.activity.to_string(),
        // Waiting: running, with input typed to it not delivered yet. What
        // it is doing meanwhile (its tool, thinking) stays visible.
        AgentStatus::Waiting => match &entry.activity {
            // Not started yet: waiting for a free executor slot.
            queued @ AgentActivity::QueuedForSlot { .. } => queued.to_string(),
            AgentActivity::Starting
            | AgentActivity::WaitingForInput
            | AgentActivity::Finished => "waiting: input queued".to_string(),
            live => format!("{live} \u{00b7} input queued"),
        },
        // Only the (bounded) first line of a possibly huge error is used.
        AgentStatus::Failed(reason) if !reason.is_empty() => {
            format!("failed: {}", one_line(reason))
        }
        other => other.label().to_string(),
    }
}

/// One panel row.
pub fn row_line(row: &AgentTreeRow, now: DateTime<Utc>, selected: bool) -> Line<'static> {
    let e = &row.entry;
    let (glyph, glyph_color) = status_glyph(&e.status);
    let finished = e.status.is_terminal();
    let name_style = if finished {
        Style::default().fg(Color::Gray)
    } else {
        Style::default().fg(Color::White)
    };
    let dim = Style::default().fg(Color::DarkGray);
    let activity_style = match &e.status {
        AgentStatus::Running => Style::default().fg(Color::Cyan),
        AgentStatus::Failed(_) => Style::default().fg(Color::Red),
        _ => dim,
    };

    let mut spans = vec![
        Span::raw(" "),
        Span::styled(glyph, Style::default().fg(glyph_color)),
        Span::raw(" "),
        Span::raw("  ".repeat(row.depth)),
        Span::styled(truncate(&one_line(&e.name), NAME_MAX_CHARS), name_style),
    ];
    if row.child_count > 0 {
        spans.push(Span::styled(format!(" (+{})", row.child_count), dim));
    }
    spans.push(Span::raw("  "));
    spans.push(Span::styled(
        truncate(&one_line(&activity_text(e)), ACTIVITY_MAX_CHARS),
        activity_style,
    ));
    spans.push(Span::styled(
        format!("  {}", format_elapsed(e.elapsed(now))),
        dim,
    ));
    spans.push(Span::styled(
        format!("  {} tokens", format_tokens(e.usage().total_tokens())),
        dim,
    ));
    match e.kind {
        AgentKind::Background => spans.push(Span::styled("  [bg]", dim)),
        AgentKind::Team => spans.push(Span::styled(
            format!(
                "  [team {}]",
                truncate(&one_line(e.team_id.as_deref().unwrap_or("?")), TEAM_MAX_CHARS)
            ),
            dim,
        )),
        AgentKind::Sync => {}
    }

    let line = Line::from(spans);
    if selected {
        line.style(Style::default().add_modifier(Modifier::REVERSED))
    } else {
        line
    }
}

/// Draw the panel for `rows` into `area` ([`panel_height_within`] rows
/// tall); a shorter area shows fewer rows and a larger `+N more`.
pub fn render_agents_panel(
    rows: &[AgentTreeRow],
    state: &AgentsPanelState,
    now: DateTime<Utc>,
    area: Rect,
    buf: &mut Buffer,
) {
    if rows.is_empty() || area.height == 0 {
        return;
    }
    let selected = state.selected_index(rows);
    let (shown, more) = visible_rows(rows.len(), area.height);
    let start = window_start(rows.len(), shown, selected);
    let mut lines: Vec<Line> = rows[start..start + shown]
        .iter()
        .enumerate()
        .map(|(i, row)| row_line(row, now, selected == Some(start + i)))
        .collect();
    if more {
        lines.push(Line::from(Span::styled(
            format!("   +{} more", rows.len() - shown),
            Style::default().fg(Color::DarkGray),
        )));
    }
    Paragraph::new(lines).render(area, buf);
}

/// The `/agents` menu's "Active now" rows, from the registry.
pub fn active_agent_infos(rows: &[AgentTreeRow]) -> Vec<AgentInfo> {
    rows.iter()
        .map(|row| {
            let e = &row.entry;
            AgentInfo {
                id: e.id.clone(),
                name: one_line(&e.name),
                status: match &e.status {
                    AgentStatus::Running => MenuAgentStatus::Running,
                    AgentStatus::Waiting => MenuAgentStatus::WaitingForTool,
                    AgentStatus::Done => MenuAgentStatus::Complete,
                    AgentStatus::Failed(_) => MenuAgentStatus::Failed,
                    AgentStatus::Stopped => MenuAgentStatus::Stopped,
                },
                current_tool: match &e.activity {
                    AgentActivity::Tool(name) => Some(name.clone()),
                    _ => None,
                },
                turns_completed: e.turns,
                is_coordinator: false,
                last_output: Some(one_line(
                    e.result_preview
                        .as_deref()
                        .unwrap_or(&activity_text(e)),
                )),
                agent_role: AgentRole::Normal,
                model_name: (!e.model.is_empty()).then(|| e.model.clone()),
                cost_usd: e.usage().cost_usd,
            }
        })
        .collect()
}

impl App {
    /// Panel key handling. Returns `true` when the key was consumed.
    pub fn handle_agents_panel_key(&mut self, key: KeyEvent) -> bool {
        let now = Utc::now();
        if !self.agents_panel.focused {
            let opens = key.code == KeyCode::Down
                && key.modifiers == KeyModifiers::NONE
                && self.prompt_input.text.is_empty()
                && self.prompt_input.history_pos.is_none()
                && self.prompt_input.suggestions.is_empty()
                && !self.any_modal_open()
                && !self.agents_panel.rows(now).is_empty();
            if opens {
                let rows = self.agents_panel.rows(now);
                self.agents_panel.focus(&rows);
            }
            return opens;
        }
        if self.any_modal_open() {
            self.agents_panel.blur();
            return false;
        }
        // Global shortcuts (Ctrl+C, Alt+…) keep working while focused.
        if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return false;
        }
        let rows = self.agents_panel.rows(now);
        let Some(current) = self.agents_panel.selected_index(&rows) else {
            self.agents_panel.blur();
            return false;
        };
        match key.code {
            KeyCode::Up => {
                if current == 0 {
                    self.agents_panel.blur();
                } else {
                    self.agents_panel.select_index(&rows, current - 1);
                }
                true
            }
            KeyCode::Down => {
                self.agents_panel.select_index(&rows, (current + 1).min(rows.len() - 1));
                true
            }
            KeyCode::Esc => {
                self.agents_panel.blur();
                true
            }
            KeyCode::Enter => {
                // Opening blurs the panel; without a session it stays.
                let id = rows[current].entry.id.clone();
                self.open_agent_view(&id);
                true
            }
            KeyCode::Char('x') => {
                let id = rows[current].entry.id.clone();
                self.stop_or_dismiss_agent(&id);
                true
            }
            KeyCode::Char(_)
            | KeyCode::Backspace
            | KeyCode::Delete
            | KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::Tab
            | KeyCode::BackTab => {
                // Typing or editing goes back to the prompt, keystroke
                // included, so Enter afterwards submits instead of opening
                // an agent.
                self.agents_panel.blur();
                false
            }
            _ => false,
        }
    }

    /// Per-frame panel upkeep; also keeps an open `/agents` menu's "Active
    /// now" list live.
    pub fn tick_agents_panel(&mut self) {
        let now = Utc::now();
        self.agents_panel.tick(now);
        self.tick_agent_view();
        // A dialog opened over a focused panel takes the keyboard; the
        // panel does not grab it back when the dialog closes.
        if self.agents_panel.focused && self.any_modal_open() {
            self.agents_panel.blur();
        }
        if self.agents_menu.visible {
            self.agents_menu.active_agents = active_agent_infos(&self.agents_panel.rows(now));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use claurst_core::agent_registry::{AgentSpec, DEFAULT_RETENTION};
    use claurst_core::config::Config;
    use claurst_core::cost::CostTracker;
    use crossterm::event::{KeyEventKind, KeyEventState};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn t0() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn registry() -> Arc<AgentRegistry> {
        Arc::new(AgentRegistry::new(DEFAULT_RETENTION))
    }

    fn add(r: &AgentRegistry, id: &str, kind: AgentKind, parent: Option<&str>, at: DateTime<Utc>) {
        r.register_at(
            AgentSpec::new(id, format!("agent {id}"), kind).parent(parent.map(String::from)),
            CostTracker::new(),
            at,
        );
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

    fn render_rows(state: &AgentsPanelState, now: DateTime<Utc>, width: u16) -> Vec<String> {
        let rows = state.rows(now);
        let area = Rect::new(0, 0, width, panel_height(rows.len()));
        let mut buf = Buffer::empty(area);
        render_agents_panel(&rows, state, now, area, &mut buf);
        buffer_lines(&buf)
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn app_with(registry: Arc<AgentRegistry>) -> App {
        let mut app = App::new(Config::default(), CostTracker::new());
        app.agents_panel = AgentsPanelState::with_registry(registry);
        app
    }

    #[test]
    fn height_is_zero_when_empty_and_capped_with_more_line() {
        assert_eq!(panel_height(0), 0);
        assert_eq!(panel_height(1), 1);
        assert_eq!(panel_height(8), 8);
        assert_eq!(panel_height(9), 9);
        assert_eq!(panel_height(40), 9);
        // Capped to 2/5 of the screen (24 rows -> 9, the full panel).
        assert_eq!(panel_height_within(40, 24), 9);
        assert_eq!(panel_height_within(3, 24), 3);
        assert_eq!(panel_height_within(40, 15), 6);
        assert_eq!(panel_height_within(40, 2), 1);
        assert_eq!(panel_height_within(0, 2), 0);
        assert_eq!(visible_rows(40, 9), (8, true));
        assert_eq!(visible_rows(5, 9), (5, false));
        assert_eq!(visible_rows(5, 3), (2, true));
        assert_eq!(visible_rows(5, 1), (1, false));
        assert_eq!(visible_rows(0, 4), (0, false));
    }

    /// A tiny terminal with many agents: the panel shrinks, nothing panics,
    /// the prompt keeps its rows.
    #[test]
    fn short_terminal_caps_the_panel_and_keeps_the_prompt() {
        let r = registry();
        let now = Utc::now();
        for i in 0..12 {
            add(&r, &format!("{i:02}"), AgentKind::Background, None, now + Duration::milliseconds(i));
        }
        let app = app_with(r);
        for (w, h) in [(20u16, 6u16), (80, 10), (1, 3)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
            let panel = app.agents_panel.last_area.get();
            assert!(panel.height <= panel_height_within(12, h), "{w}x{h}: {panel:?}");
            // On a 3-row screen the prompt and footer win; the panel may
            // get squeezed to nothing, but drawing must not panic.
            if h >= 6 {
                assert!(panel.height >= 1, "{w}x{h}: agents still shown");
            }
        }
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let panel = app.agents_panel.last_area.get();
        assert_eq!(panel.height, 4, "2/5 of 10 rows");
        let input = app.last_input_area.get();
        assert!(input.height >= 2, "prompt keeps room: {input:?}");
        let lines = buffer_lines(terminal.backend().buffer());
        assert_eq!(lines[panel.y as usize + 3], "   +9 more");
    }

    #[test]
    fn rows_show_tree_status_activity_elapsed_tokens_and_tags() {
        let r = registry();
        let tracker = CostTracker::new();
        tracker.add_usage(1_200, 300, 0, 0);
        r.register_at(
            AgentSpec::new("p", "explore auth", AgentKind::Background),
            tracker,
            t0(),
        );
        r.set_activity("p", AgentActivity::Tool("Grep".into()));
        add(&r, "c", AgentKind::Sync, Some("p"), t0() + Duration::seconds(2));
        r.register_at(
            AgentSpec::new("t", "reviewer", AgentKind::Team).team("alpha"),
            CostTracker::new(),
            t0() + Duration::seconds(3),
        );
        r.finish_at("t", AgentStatus::Done, None, t0() + Duration::seconds(10));
        let state = AgentsPanelState::with_registry(r);
        // 25 s after the team member ended: still inside the 30 s retention.
        let lines = render_rows(&state, t0() + Duration::seconds(35), 100);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], " ● explore auth (+1)  Grep  35s  1.5k tokens  [bg]");
        assert_eq!(lines[1], " ●   agent c  starting  33s  0 tokens");
        assert_eq!(lines[2], " ✓ reviewer  done  7s  0 tokens  [team alpha]");
    }

    #[test]
    fn more_than_eight_agents_show_plus_n_more_and_keep_selection_visible() {
        let r = registry();
        for i in 0..11 {
            add(&r, &format!("{i:02}"), AgentKind::Background, None, t0() + Duration::seconds(i));
        }
        let mut state = AgentsPanelState::with_registry(r);
        let now = t0() + Duration::seconds(20);
        let lines = render_rows(&state, now, 80);
        assert_eq!(lines.len(), 9);
        assert!(lines[0].contains("agent 00"));
        assert!(lines[7].contains("agent 07"));
        assert_eq!(lines[8], "   +3 more");

        let rows = state.rows(now);
        state.focus(&rows);
        state.select_index(&rows, 10);
        let lines = render_rows(&state, now, 80);
        assert!(lines[0].contains("agent 03"), "window scrolled: {lines:?}");
        assert!(lines[7].contains("agent 10"));
        assert_eq!(window_start(11, 8, Some(10)), 3);
        assert_eq!(window_start(11, 8, Some(2)), 0);
        assert_eq!(window_start(5, 5, Some(4)), 0);
        assert_eq!(window_start(5, 0, Some(4)), 0);
    }

    #[test]
    fn tick_prunes_after_retention_and_shows_tasks_hint_for_successes_only() {
        let r = registry();
        add(&r, "ok", AgentKind::Background, None, t0());
        add(&r, "bad", AgentKind::Background, None, t0());
        let mut state = AgentsPanelState::with_registry(r.clone());
        r.finish_at("bad", AgentStatus::Failed("boom".into()), None, t0());
        state.tick(t0() + Duration::seconds(31));
        assert!(r.get("bad").is_none());
        assert!(!state.tasks_hint_visible(t0() + Duration::seconds(31)), "failures give no hint");

        let end = t0() + Duration::seconds(40);
        r.finish_at("ok", AgentStatus::Done, None, end);
        state.tick(end + Duration::seconds(29));
        assert_eq!(state.rows(end + Duration::seconds(29)).len(), 1, "still shown at 29 s");
        let left = end + Duration::seconds(30);
        state.tick(left);
        assert!(state.rows(left).is_empty(), "gone at 30 s");
        assert!(state.tasks_hint_visible(left));
        assert!(state.tasks_hint_visible(left + Duration::seconds(29)));
        state.tick(left + Duration::seconds(30));
        assert!(!state.tasks_hint_visible(left + Duration::seconds(30)));
    }

    /// Full-app render: no agents means no panel rows and the stock layout
    /// (prompt directly above the footer); with agents the rows sit directly
    /// under the prompt input, above the footer.
    #[test]
    fn panel_renders_directly_under_prompt_input_in_full_layout() {
        let r = registry();
        let app = app_with(r.clone());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let input = app.last_input_area.get();
        assert_eq!(app.agents_panel.last_area.get().height, 0);
        assert_eq!(input.y + input.height, 23, "prompt sits right above the footer row");

        let now = Utc::now();
        r.register_at(
            AgentSpec::new("a1", "build the parser", AgentKind::Background),
            CostTracker::new(),
            now,
        );
        r.register_at(
            AgentSpec::new("a2", "write the tests", AgentKind::Background),
            CostTracker::new(),
            now,
        );
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let input_after = app.last_input_area.get();
        let panel = app.agents_panel.last_area.get();
        assert_eq!(panel.height, 2);
        assert_eq!(panel.y, input_after.y + input_after.height, "panel directly under the prompt");
        assert_eq!(panel.y + panel.height, 23, "footer directly under the panel");
        assert_eq!(input_after.height, input.height, "prompt keeps its size");

        let lines = buffer_lines(terminal.backend().buffer());
        assert!(lines[panel.y as usize].contains("build the parser"), "{lines:#?}");
        assert!(lines[panel.y as usize + 1].contains("write the tests"));
        assert!(lines[panel.y as usize].contains("[bg]"));
    }

    /// R3: the team tag is cleaned and cut like every other row text.
    #[test]
    fn long_team_tags_are_truncated() {
        let r = registry();
        let team = format!("{}\u{202e}tail", "t".repeat(100));
        r.register_at(
            AgentSpec::new("m", "member", AgentKind::Team).team(team),
            CostTracker::new(),
            t0(),
        );
        let state = AgentsPanelState::with_registry(r);
        let lines = render_rows(&state, t0(), 200);
        let tag = lines[0].split("[team ").nth(1).expect("team tag").trim_end_matches(']');
        assert_eq!(tag, format!("{}…", "t".repeat(23)), "{:?}", lines[0]);
        assert!(!lines[0].contains('\u{202e}'));
        assert_eq!(lines[0], format!(" ● member  starting  0s  0 tokens  [team {}…]", "t".repeat(23)));
    }

    /// Ruling C2: the slash-command suggestion popup sits directly under the
    /// prompt input; the agent panel goes below the popup while it is open,
    /// and back directly under the prompt once it closes.
    #[test]
    fn suggestion_popup_sits_directly_under_the_prompt_above_the_panel() {
        let r = registry();
        let mut app = app_with(r.clone());
        let now = Utc::now();
        add(&r, "a1", AgentKind::Background, None, now);
        add(&r, "a2", AgentKind::Background, None, now + Duration::milliseconds(1));
        app.set_prompt_text("/co".to_string());
        assert!(!app.prompt_input.suggestions.is_empty(), "typing /co opens suggestions");
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let input = app.last_input_area.get();
        let popup = app.last_suggestions_area.get();
        let panel = app.agents_panel.last_area.get();
        assert!(popup.height > 0);
        assert_eq!(popup.y, input.y + input.height, "popup directly under the prompt");
        assert_eq!(panel.y, popup.y + popup.height, "panel below the popup");
        assert_eq!(panel.height, 2);
        assert_eq!(panel.y + panel.height, 29, "footer directly under the panel");
        let lines = buffer_lines(terminal.backend().buffer());
        assert!(
            lines[popup.y as usize].contains("/co"),
            "the first suggestion is on the row under the prompt: {lines:#?}"
        );
        assert!(lines[panel.y as usize].contains("agent a1"));

        // Popup closed: the panel is directly under the prompt again.
        app.set_prompt_text(String::new());
        terminal.draw(|f| crate::render::render_app(f, &app)).unwrap();
        let input = app.last_input_area.get();
        assert_eq!(app.last_suggestions_area.get().height, 0);
        assert_eq!(app.agents_panel.last_area.get().y, input.y + input.height);
    }

    #[test]
    fn keys_focus_move_and_leave_the_panel() {
        let r = registry();
        let mut app = app_with(r.clone());
        // No agents: Down does not focus.
        app.handle_key_event(key(KeyCode::Down));
        assert!(!app.agents_panel.focused);

        let now = Utc::now();
        add(&r, "a", AgentKind::Background, None, now);
        add(&r, "b", AgentKind::Background, None, now + Duration::milliseconds(1));

        app.handle_key_event(key(KeyCode::Down));
        assert!(app.agents_panel.focused, "Down from an empty prompt focuses");
        assert_eq!(app.agents_panel.selected_id(), Some("a"));
        app.handle_key_event(key(KeyCode::Down));
        assert_eq!(app.agents_panel.selected_id(), Some("b"));
        app.handle_key_event(key(KeyCode::Down));
        assert_eq!(app.agents_panel.selected_id(), Some("b"), "clamped at the last row");
        assert_eq!(app.agents_panel.selected_row(now).unwrap().entry.id, "b");
        app.handle_key_event(key(KeyCode::Up));
        assert_eq!(app.agents_panel.selected_id(), Some("a"));
        app.handle_key_event(key(KeyCode::Up));
        assert!(!app.agents_panel.focused, "Up on the first row returns to the prompt");

        app.handle_key_event(key(KeyCode::Down));
        app.handle_key_event(key(KeyCode::Esc));
        assert!(!app.agents_panel.focused, "Esc returns to the prompt");

        app.handle_key_event(key(KeyCode::Down));
        app.handle_key_event(key(KeyCode::Enter));
        assert_eq!(
            app.notifications.current().unwrap().message,
            "This agent has no live transcript.",
            "an entry without a session cannot be opened"
        );
        assert!(app.agent_view.is_none());
        app.handle_key_event(key(KeyCode::Char('x')));
        assert_eq!(
            app.notifications.current().unwrap().message,
            "agent a cannot be stopped from here.",
            "no cancel token attached"
        );
        assert!(app.agents_panel.focused, "Enter and x keep focus");
        assert!(app.prompt_input.text.is_empty(), "x was not typed into the prompt");

        app.handle_key_event(key(KeyCode::Char('h')));
        assert!(!app.agents_panel.focused, "typing returns to the prompt");
        assert_eq!(app.prompt_input.text, "h", "with the keystroke");

        // Non-empty prompt: Down is the prompt's again.
        app.handle_key_event(key(KeyCode::Down));
        assert!(!app.agents_panel.focused);
    }

    /// Rows A (finished), B, C with C selected; returns the state.
    fn abc_with_c_selected(r: &Arc<AgentRegistry>) -> AgentsPanelState {
        add(r, "a", AgentKind::Background, None, t0());
        add(r, "b", AgentKind::Background, None, t0() + Duration::seconds(1));
        add(r, "c", AgentKind::Background, None, t0() + Duration::seconds(2));
        r.finish_at("a", AgentStatus::Done, None, t0() + Duration::seconds(3));
        let mut state = AgentsPanelState::with_registry(r.clone());
        let rows = state.rows(t0() + Duration::seconds(4));
        state.focus(&rows);
        state.select_index(&rows, 2);
        assert_eq!(state.selected_id(), Some("c"));
        state
    }

    #[test]
    fn selection_follows_the_agent_when_a_row_above_is_pruned() {
        let r = registry();
        let mut state = abc_with_c_selected(&r);
        let later = t0() + Duration::seconds(40);
        state.tick(later);
        assert!(r.get("a").is_none(), "A pruned");
        assert_eq!(state.selected_index(&state.rows(later)), Some(1));
        assert_eq!(state.selected_row(later).unwrap().entry.id, "c", "still C, not B");
    }

    #[test]
    fn selection_follows_the_agent_when_a_child_is_inserted_above() {
        let r = registry();
        let mut state = abc_with_c_selected(&r);
        // B starts a child: tree order is now A, B, B1, C.
        add(&r, "b1", AgentKind::Sync, Some("b"), t0() + Duration::seconds(5));
        let now = t0() + Duration::seconds(6);
        state.tick(now);
        assert_eq!(state.selected_index(&state.rows(now)), Some(3));
        assert_eq!(state.selected_row(now).unwrap().entry.id, "c");
        // Rendering highlights C's row (the 4th line).
        let lines = render_rows(&state, now, 80);
        assert!(lines[3].contains("agent c"));
    }

    #[test]
    fn selection_moves_to_a_neighbour_when_the_selected_agent_leaves() {
        let r = registry();
        let mut state = abc_with_c_selected(&r);
        // Select B, then B finishes and is pruned: land on the agent now
        // at B's row (C), never on nothing.
        let rows = state.rows(t0() + Duration::seconds(4));
        state.select_index(&rows, 1);
        assert_eq!(state.selected_id(), Some("b"));
        r.finish_at("b", AgentStatus::Done, None, t0() + Duration::seconds(5));
        let later = t0() + Duration::seconds(36);
        state.tick(later);
        assert!(r.get("b").is_none());
        assert_eq!(state.selected_row(later).unwrap().entry.id, "c");
        assert_eq!(state.selected_id(), Some("c"), "re-anchored on the neighbour");
        // The last row leaving clamps to the new last row.
        r.finish_at("c", AgentStatus::Done, None, t0() + Duration::seconds(37));
        add(&r, "d", AgentKind::Background, None, t0() + Duration::seconds(38));
        let end = t0() + Duration::seconds(70);
        state.tick(end);
        assert_eq!(state.selected_id(), Some("d"));
    }

    #[test]
    fn editing_keys_paste_and_dialogs_release_the_panel() {
        let r = registry();
        let mut app = app_with(r.clone());
        add(&r, "a", AgentKind::Background, None, Utc::now());
        for code in [
            KeyCode::Backspace,
            KeyCode::Delete,
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::Tab,
        ] {
            app.handle_key_event(key(KeyCode::Down));
            assert!(app.agents_panel.focused);
            app.handle_key_event(key(code));
            assert!(!app.agents_panel.focused, "{code:?} returns to the prompt");
            app.set_prompt_text(String::new());
        }

        app.handle_key_event(key(KeyCode::Down));
        app.handle_paste_data("pasted text".to_string());
        assert!(!app.agents_panel.focused, "paste returns to the prompt");
        assert!(app.prompt_input.text.contains("pasted text"));
        app.set_prompt_text(String::new());

        app.handle_key_event(key(KeyCode::Down));
        app.agents_menu.visible = true;
        app.tick_agents_panel();
        assert!(!app.agents_panel.focused, "a dialog takes the keyboard");
        app.agents_menu.visible = false;
        app.tick_agents_panel();
        assert!(!app.agents_panel.focused, "and the panel does not grab it back");
    }

    #[test]
    fn tick_unfocuses_when_the_last_agent_leaves() {
        let r = registry();
        let mut app = app_with(r.clone());
        let now = Utc::now();
        add(&r, "a", AgentKind::Sync, None, now - Duration::seconds(60));
        app.handle_key_event(key(KeyCode::Down));
        assert!(app.agents_panel.focused);
        r.finish_at("a", AgentStatus::Done, None, now - Duration::seconds(31));
        app.tick_agents_panel();
        assert!(!app.agents_panel.focused);
        assert!(r.get("a").is_none());
        assert!(app.agents_panel.tasks_hint_visible(Utc::now()));
    }

    #[test]
    fn active_now_rows_come_from_the_registry() {
        let r = registry();
        let tracker = CostTracker::new();
        tracker.set_pricing(Some(claurst_core::cost::ModelPricing::SONNET));
        tracker.add_usage(1_000_000, 0, 0, 0);
        r.register_at(
            AgentSpec::new("real-id-1", "indexer", AgentKind::Background).model("anthropic/claude-sonnet-4-5"),
            tracker,
            t0(),
        );
        r.set_activity("real-id-1", AgentActivity::Tool("Bash".into()));
        r.update("real-id-1", |e| e.turns = 3);
        let infos = active_agent_infos(&r.tree(t0()));
        assert_eq!(infos.len(), 1);
        let a = &infos[0];
        assert_eq!(a.id, "real-id-1");
        assert_eq!(a.status, MenuAgentStatus::Running);
        assert_eq!(a.current_tool.as_deref(), Some("Bash"));
        assert_eq!(a.turns_completed, 3);
        assert_eq!(a.model_name.as_deref(), Some("anthropic/claude-sonnet-4-5"));
        assert!((a.cost_usd - 3.0).abs() < 1e-9);
    }

    /// More registry events than the subscription holds between two ticks:
    /// the Removed{Done} event is lost, the hint still starts.
    #[test]
    fn lagged_subscription_still_starts_the_tasks_hint() {
        let r = registry();
        add(&r, "ok", AgentKind::Background, None, t0());
        add(&r, "busy", AgentKind::Background, None, t0());
        r.finish_at("ok", AgentStatus::Done, None, t0());
        let mut state = AgentsPanelState::with_registry(r.clone());
        state.tick(t0() + Duration::seconds(1));
        assert!(!state.tasks_hint_visible(t0() + Duration::seconds(1)));

        r.prune_expired(t0() + Duration::seconds(31));
        assert!(r.get("ok").is_none());
        for i in 0..1_500u32 {
            r.set_activity("busy", AgentActivity::Tool(format!("t{i}")));
        }
        let now = t0() + Duration::seconds(32);
        state.tick(now);
        assert!(state.tasks_hint_visible(now), "hint despite the lost event");
    }

    #[test]
    fn multi_line_names_and_errors_render_on_one_row() {
        let r = registry();
        r.register_at(
            AgentSpec::new("m", "\n  fix\tthe parser\nsecond line", AgentKind::Sync),
            CostTracker::new(),
            t0(),
        );
        r.finish_at(
            "m",
            AgentStatus::Failed("API error 400:\n{\"error\": {\"message\": \"bad\"}}\r".into()),
            None,
            t0() + Duration::seconds(2),
        );
        let state = AgentsPanelState::with_registry(r);
        let lines = render_rows(&state, t0() + Duration::seconds(3), 100);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0], " ✗ fix the parser  failed: API error 400:  2s  0 tokens");
        assert_eq!(one_line("\r\n\x1b[31mred"), "[31mred", "escape becomes a space, then trimmed");
        assert_eq!(one_line(""), "");
    }

    /// Agent names come from model output: bidi overrides and zero-width
    /// characters must not reach the screen, and widths stay exact.
    #[test]
    fn format_characters_are_stripped_from_rows() {
        use unicode_width::UnicodeWidthStr;
        let r = registry();
        r.register_at(
            AgentSpec::new("s", "evil\u{202E}txt.exe\u{200B}\u{2066}x\u{2069}\u{FEFF}", AgentKind::Sync),
            CostTracker::new(),
            t0(),
        );
        r.set_activity("s", AgentActivity::Tool("Ba\u{200D}sh\u{200F}".into()));
        let state = AgentsPanelState::with_registry(r.clone());
        let lines = render_rows(&state, t0() + Duration::seconds(1), 100);
        let expected = " ● eviltxt.exex  Bash  1s  0 tokens";
        assert_eq!(lines[0], expected);
        for bad in ['\u{202E}', '\u{200B}', '\u{2066}', '\u{2069}', '\u{FEFF}', '\u{200D}', '\u{200F}'] {
            assert!(!lines[0].contains(bad), "{bad:?} reached the row");
        }
        assert_eq!(lines[0].width(), expected.width());
        assert_eq!(expected.width(), expected.chars().count());

        // The /agents "Active now" rows get the same treatment.
        let infos = active_agent_infos(&r.tree(t0()));
        assert_eq!(infos[0].name, "eviltxt.exex");
        assert_eq!(infos[0].last_output.as_deref(), Some("Bash"));

        assert!(is_format_char('\u{00AD}') && is_format_char('\u{E0041}'));
        assert!(!is_format_char('a') && !is_format_char('é') && !is_format_char('漢'));
        // Wide characters are cut by display width.
        assert_eq!(truncate("漢字漢字", 5), "漢字…");
    }

    /// A megabyte of combining marks as an agent name renders a bounded row,
    /// fast: the scan, the zero-width run and the cut are all capped.
    #[test]
    fn huge_zero_width_names_render_a_bounded_row() {
        use unicode_width::UnicodeWidthStr;
        let mut name = String::from("x");
        name.push_str(&"\u{0301}".repeat(500_000)); // ~1 MB of U+0301
        name.push_str("tail");
        assert!(name.len() > 1_000_000);

        let started = std::time::Instant::now();
        let clean = one_line(&name);
        assert_eq!(clean, "x\u{0301}\u{0301}", "run cut after 2 marks; tail beyond the scan cap");
        assert!(clean.chars().count() <= MAX_SCAN_CHARS);

        let r = registry();
        r.register_at(AgentSpec::new("z", name, AgentKind::Sync), CostTracker::new(), t0());
        let state = AgentsPanelState::with_registry(r);
        let lines = render_rows(&state, t0() + Duration::seconds(1), 100);
        assert!(lines[0].chars().count() < 120, "bounded row: {} chars", lines[0].chars().count());
        assert!(lines[0].width() <= 100);
        assert!(lines[0].starts_with(" ● x"));
        // Generous bound (debug build, shared CI box): unbounded work on 1 MB
        // per frame would be far slower than this.
        assert!(started.elapsed() < std::time::Duration::from_millis(500));

        // truncate's own caps: zero-width input stops at 4 * max chars.
        let marks = "\u{0301}".repeat(10_000);
        let cut = truncate(&marks, 10);
        assert!(cut.chars().count() <= 41, "{}", cut.chars().count());
        assert!(cut.ends_with('…'));
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abcd", 4), "abcd");
    }

    #[test]
    fn formatting_helpers() {
        assert_eq!(format_elapsed(Duration::seconds(9)), "9s");
        assert_eq!(format_elapsed(Duration::seconds(185)), "3m 05s");
        assert_eq!(format_elapsed(Duration::seconds(3720)), "1h 02m");
        assert_eq!(format_tokens(812), "812");
        assert_eq!(format_tokens(3_449), "3.4k");
        assert_eq!(format_tokens(1_250_000), "1.2M");
        assert_eq!(truncate("abcdef", 4), "abc…");
        assert_eq!(truncate("abc", 4), "abc");
    }
}
