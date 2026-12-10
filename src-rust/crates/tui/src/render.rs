// render.rs â€” All ratatui rendering logic.

use std::cell::RefCell;
use std::rc::Rc;

use crate::agents_view::render_agents_menu;
use crate::app::{App, ContextMenuKind, SystemAnnotation, SystemMessageStyle, ToolStatus, ToolUseBlock};
use crate::ask_user_dialog::render_ask_user_dialog;
use crate::bypass_permissions_dialog::render_bypass_permissions_dialog;
use crate::context_viz::render_context_viz;
use crate::custom_provider_dialog::render_custom_provider_dialog;
use crate::desktop_upsell_startup::render_desktop_upsell_startup;
use crate::device_auth_dialog::render_device_auth_dialog;
use crate::dialog_select::render_dialog_select;
use crate::dialogs::{render_mcp_approval_dialog, render_permission_dialog};
use crate::diff_viewer::render_diff_dialog;
use crate::elicitation_dialog::render_elicitation_dialog;
use crate::export_dialog::render_export_dialog;
use crate::feedback_survey::render_feedback_survey;
use crate::figures;
use crate::file_injection_dialog::render_file_injection_dialog;
use crate::hooks_config_menu::render_hooks_config_menu;
use crate::import_config_dialog::render_import_config_dialog;
use crate::invalid_config_dialog::render_invalid_config_dialog;
use crate::key_input_dialog::render_key_input_dialog;
use crate::mcp_view::render_mcp_view;
use crate::memory_file_selector::render_memory_file_selector;
use crate::memory_update_notification::render_memory_update_notification;
use crate::messages::{
    render_thinking_live_content, render_transcript_assistant_message_tagged,
    render_transcript_assistant_meta, render_transcript_live_text, render_transcript_user_message,
    RenderContext,
};
use crate::model_picker::render_model_picker;
use crate::notifications::{render_notification_banner, Notification, NotificationKind};
use crate::onboarding_dialog::render_onboarding_dialog;
use crate::overage_upsell::render_overage_upsell;
use crate::overlays::{
    render_global_search, render_help_overlay, render_history_search_overlay, render_rewind_flow,
    CLAURST_ACCENT,
};
use crate::plugin_views::render_plugin_hints;
use crate::prompt_input::{input_height, render_prompt_input, InputMode, TypeaheadSource, VimMode};
use crate::rustle::rustle_lines;
use crate::session_branching::render_session_branching;
use crate::session_browser::render_session_browser;
use crate::settings_screen::render_settings_screen;
use crate::stats_dialog::render_stats_dialog;
use crate::tasks_overlay::render_tasks_overlay;
use crate::theme_screen::render_theme_screen;
use crate::transcript_turn::{build_view_turns, ConversationView, TranscriptTurn};
use crate::virtual_list::{VirtualItem, VirtualList};
use crate::voice_mode_notice::render_voice_mode_notice;
use claurst_core::constants::APP_VERSION;
use claurst_core::types::Role;
use ratatui::buffer::Buffer;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Widget, Wrap};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

// Spinner frames matching the TypeScript SpinnerGlyph: platform-specific base
// characters mirrored (forward + reverse) for a smooth pulse effect.
// Windows uses '*' instead of '✳'/'✽' for better font coverage.
#[cfg(target_os = "windows")]
const SPINNER: &[char] = &[
    '\u{00b7}', '\u{2722}', '*', '\u{2736}', '\u{273b}', '\u{273d}', '\u{273d}', '\u{273b}',
    '\u{2736}', '*', '\u{2722}', '\u{00b7}',
];
#[cfg(not(target_os = "windows"))]
const SPINNER: &[char] = &[
    '\u{00b7}', '\u{2722}', '\u{2733}', '\u{2736}', '\u{273b}', '\u{273d}', '\u{273d}', '\u{273b}',
    '\u{2736}', '\u{2733}', '\u{2722}', '\u{00b7}',
];
const CLAUDE_ORANGE: Color = Color::Rgb(233, 30, 99);
const WELCOME_BOX_HEIGHT: u16 = 9;
const STATUS_THINKING: &str = "thinking";
const STATUS_THINKING_ELLIPSIS: &str = "thinking\u{2026}";

fn spinner_char(frame_count: u64) -> char {
    SPINNER[(frame_count as usize) % SPINNER.len()]
}

/// Returns the colour to use for the streaming spinner: claurst red normally,
/// brightening to a hot red when no stream data has arrived for over 3 seconds.
fn spinner_color(app: &App) -> Color {
    if let Some(start) = app.stall_start {
        if start.elapsed() > std::time::Duration::from_secs(3) {
            return Color::Rgb(255, 70, 70);
        }
    }
    CLAUDE_ORANGE
}

fn is_modal_open(app: &App) -> bool {
    app.any_modal_open()
}

// -----------------------------------------------------------------------
// Error modal rendering
// -----------------------------------------------------------------------

/// Render an error modal dialog with wrapped content.
fn render_error_modal(
    frame: &mut Frame,
    area: Rect,
    notification: &Notification,
    _scroll_offset: usize,
    footer_area: Rect,
    is_welcome_screen: bool,
) {
    // When the footer anchor is inside the welcome box (y < WELCOME_BOX_HEIGHT), or explicitly on
    // the welcome screen, center the modal so it doesn't awkwardly overlap the welcome box.
    let anchored_in_welcome_box = footer_area.width > 0 && footer_area.y < WELCOME_BOX_HEIGHT;
    let modal_area = if is_welcome_screen || anchored_in_welcome_box {
        let modal_width = (area.width * 2 / 3).max(40).min(area.width);
        let modal_height = (area.height / 3).max(8).min(area.height.saturating_sub(2));
        Rect {
            x: area.x + (area.width.saturating_sub(modal_width)) / 2,
            y: area.y + (area.height.saturating_sub(modal_height)) / 2,
            width: modal_width,
            height: modal_height,
        }
    } else if footer_area.width > 0 {
        let desired_height = (area.height / 3)
            .max(8)
            .min(area.height.saturating_sub(footer_area.y));
        Rect {
            x: footer_area.x,
            y: footer_area.y,
            width: footer_area.width,
            height: desired_height,
        }
    } else {
        let modal_width = area.width / 2;
        let modal_height = area.height.saturating_sub(4);
        Rect {
            x: area.x + modal_width,
            y: area.y,
            width: modal_width,
            height: modal_height,
        }
    };

    frame.render_widget(Clear, modal_area);

    let modal_block = Block::default()
        .borders(Borders::ALL)
        .border_type(ratatui::widgets::BorderType::Rounded)
        .style(Style::default().fg(Color::Red));
    frame.render_widget(modal_block, modal_area);

    let header_bg_area = Rect {
        x: modal_area.x + 1,
        y: modal_area.y + 1,
        width: modal_area.width.saturating_sub(2),
        height: 1,
    };
    let header_style = Style::default().bg(Color::Rgb(60, 15, 15)).fg(Color::Red);
    let header_para =
        Paragraph::new("  ⚠ Error  ").style(header_style.add_modifier(Modifier::BOLD));
    frame.render_widget(header_para, header_bg_area);

    let sep_area = Rect {
        x: modal_area.x + 1,
        y: modal_area.y + 2,
        width: modal_area.width.saturating_sub(2),
        height: 1,
    };
    let sep_line = Paragraph::new(Line::from(Span::styled(
        "─".repeat(sep_area.width as usize),
        Style::default().fg(Color::Rgb(80, 20, 20)),
    )));
    frame.render_widget(sep_line, sep_area);

    // Chrome: border(1) + header(1) + sep(1) + blank(1) + border(1) = 5 rows
    let body_start_y = modal_area.y + 4;
    let body_height = modal_area.height.saturating_sub(5).max(1);
    let body_area = Rect {
        x: modal_area.x + 2,
        y: body_start_y,
        width: modal_area.width.saturating_sub(4),
        height: body_height,
    };

    let body_para = Paragraph::new(notification.message.as_str())
        .style(Style::default().fg(Color::Rgb(220, 220, 220)))
        .wrap(Wrap { trim: true });
    frame.render_widget(body_para, body_area);
}

// -----------------------------------------------------------------------
// Text truncation helpers
// -----------------------------------------------------------------------

/// Short relative timestamp for the welcome screen's recent-activity list:
/// "just now", "5m ago", "2h ago", "3d ago". Clock skew (mtime in the future)
/// degrades gracefully to "just now".
fn short_relative_time(mtime: std::time::SystemTime) -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(mtime)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    short_relative_secs(secs)
}

/// Formatter split out from [`short_relative_time`] so it can be unit-tested
/// without depending on the wall clock.
fn short_relative_secs(secs: u64) -> String {
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3_600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3_600)
    } else {
        format!("{}d ago", secs / 86_400)
    }
}

/// Build the body lines for the welcome box's "Recent activity" section.
///
/// Renders up to five recent sessions as `<label> <relative-time>` (the label
/// truncated to fit `width`), or a single dimmed "No recent activity" line when
/// there are none. Split out from [`render_welcome_box`] so it can be unit
/// tested from controlled state without the surrounding layout.
fn recent_activity_lines(recent: &[crate::app::RecentSession], width: usize) -> Vec<Line<'static>> {
    if recent.is_empty() {
        return vec![Line::from(Span::styled(
            "No recent activity",
            Style::default().fg(Color::DarkGray),
        ))];
    }

    recent
        .iter()
        .take(5)
        .map(|s| {
            let when = short_relative_time(s.mtime);
            // Reserve room for the trailing " <time>" so the label truncates
            // instead of wrapping onto a second line.
            let label_w = width.saturating_sub(when.chars().count() + 1);
            let label = truncate_end(&s.label, label_w.max(1));
            Line::from(vec![
                Span::styled(label, Style::default().fg(Color::Gray)),
                Span::raw(" "),
                Span::styled(when, Style::default().fg(Color::DarkGray)),
            ])
        })
        .collect()
}

fn truncate_end(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width <= 1 {
        return "\u{2026}".to_string();
    }
    let mut out = String::new();
    let mut width = 0usize;
    for ch in text.chars() {
        let ch_width = UnicodeWidthStr::width(ch.encode_utf8(&mut [0; 4]));
        if width + ch_width >= max_width {
            break;
        }
        out.push(ch);
        width += ch_width;
    }
    out.push('\u{2026}');
    out
}

fn truncate_middle(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width <= 3 {
        return truncate_end(text, max_width);
    }
    let keep_each_side = (max_width.saturating_sub(1)) / 2;
    let left: String = text.chars().take(keep_each_side).collect();
    let right: String = text
        .chars()
        .rev()
        .take(keep_each_side)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{left}\u{2026}{right}")
}

fn truncate_text(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    let mut out = String::new();
    for ch in text.chars() {
        let next = format!("{out}{ch}");
        if next.width() > max_width {
            if max_width > 1 && out.width() < max_width {
                out.push('\u{2026}');
            }
            break;
        }
        out.push(ch);
    }
    out
}

// -----------------------------------------------------------------------
// Startup notice helpers
// -----------------------------------------------------------------------

fn startup_notice_lines(app: &App, width: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let max_width = width.saturating_sub(10) as usize;

    if let Some(summary) = app.away_summary.as_deref() {
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {} ", crate::figures::REFERENCE_MARK),
                Style::default()
                    .fg(CLAUDE_ORANGE)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                truncate_end(summary, max_width),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }

    match &app.bridge_state {
        crate::bridge_state::BridgeConnectionState::Connected { peer_count, .. } => {
            let label = if *peer_count > 0 {
                format!(
                    "Remote session active \u{00b7} {} peer{}",
                    peer_count,
                    if *peer_count == 1 { "" } else { "s" }
                )
            } else {
                "Remote session active".to_string()
            };
            lines.push(Line::from(vec![
                Span::styled(" remote ", Style::default().fg(CLAUDE_ORANGE)),
                Span::styled(label, Style::default().fg(Color::DarkGray)),
            ]));
        }
        crate::bridge_state::BridgeConnectionState::Reconnecting { attempt } => {
            lines.push(Line::from(vec![
                Span::styled(" remote ", Style::default().fg(Color::Yellow)),
                Span::styled(
                    format!("Reconnecting remote session (attempt #{attempt})"),
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
        }
        crate::bridge_state::BridgeConnectionState::Failed { reason } => {
            lines.push(Line::from(vec![
                Span::styled(" remote ", Style::default().fg(Color::Red)),
                Span::styled(
                    truncate_end(reason, max_width),
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
        }
        _ => {}
    }

    if let Some(url) = app.remote_session_url.as_deref() {
        lines.push(Line::from(vec![
            Span::styled(" link ", Style::default().fg(CLAUDE_ORANGE)),
            Span::styled(
                truncate_end(url, max_width),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }

    // Additional directories (from --add-dir)
    for dir in &app.config.additional_dirs {
        lines.push(Line::from(vec![
            Span::styled(" +dir ", Style::default().fg(Color::Cyan)),
            Span::styled(
                truncate_end(&dir.display().to_string(), max_width),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    }

    lines
}

fn render_startup_notices(frame: &mut Frame, app: &App, area: Rect) {
    if area.height == 0 {
        return;
    }
    let lines = startup_notice_lines(app, area.width);
    if lines.is_empty() {
        return;
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
}

#[derive(Clone)]
struct RenderedLineItem {
    line: Line<'static>,
    search_text: String,
    is_header: bool,
    message_index: Option<usize>,
    /// If this line is the clickable header of a thinking block, its hash.
    thinking_hash: Option<u64>,
}

impl VirtualItem for RenderedLineItem {
    fn measure_height(&self, _width: u16) -> u16 {
        1
    }

    fn render(&self, area: Rect, buf: &mut Buffer, _selected: bool) {
        Paragraph::new(vec![self.line.clone()]).render(area, buf);
    }

    fn search_text(&self) -> String {
        self.search_text.clone()
    }

    fn is_section_header(&self) -> bool {
        self.is_header
    }
}

fn flatten_line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.to_string())
        .collect::<Vec<_>>()
        .join("")
}

/// Map a transcript content line index to the screen row it currently occupies
/// inside `pane`, given the current top-row `scroll`. Lines above or below the
/// viewport clamp to the pane's top/bottom row (the highlight extends to the
/// edge, like mouse drags) — the full range still copies from the line cache.
fn project_line_to_pane_row(line: usize, pane: Rect, scroll: usize) -> u16 {
    if pane.height == 0 {
        return pane.y;
    }
    let offset = line.saturating_sub(scroll);
    if offset >= pane.height as usize {
        pane.y.saturating_add(pane.height).saturating_sub(1)
    } else {
        pane.y + offset as u16
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct MessageLinesCacheKey {
    width: u16,
    transcript_version: u64,
    messages_ptr: usize,
    messages_len: usize,
    annotations_ptr: usize,
    annotations_len: usize,
    thinking_expanded: u64,
}

/// Cache-key part for the set of expanded thinking blocks: a hash of the
/// set's contents (order-independent), not its size, so collapsing one
/// block and expanding another between two frames still re-keys the cache.
pub(crate) fn thinking_expanded_key(expanded: &std::collections::HashSet<u64>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut sorted: Vec<u64> = expanded.iter().copied().collect();
    sorted.sort_unstable();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    sorted.hash(&mut hasher);
    hasher.finish()
}

#[derive(Clone)]
struct MessageLinesCache {
    key: MessageLinesCacheKey,
    /// Shared with every frame (never copied whole).
    lines: Rc<Vec<RenderedLineItem>>,
}

/// Cache key for the *committed prefix* served during streaming: all messages
/// before the live (actively-streaming) turn.
///
/// Deliberately keyed by message/annotation identity — NOT by
/// `transcript_version`, which bumps on every streaming token and would churn
/// the entry away each frame (issue #222). During streaming the committed
/// messages do not change, so `messages_ptr`/`messages_len` stay stable and the
/// prefix is a cache hit every frame; when the committed set changes (a turn
/// completes, session switch/fork/revert/compaction) the pointer, length, or
/// `prefix_len` shifts and the entry is rebuilt. `prefix_len` is the number of
/// committed messages that precede the live turn, so growing the transcript by
/// one turn re-keys the prefix cleanly.
#[derive(Clone, Copy, PartialEq, Eq)]
struct CompletedMsgCacheKey {
    width: u16,
    prefix_len: usize,
    messages_ptr: usize,
    messages_len: usize,
    annotations_ptr: usize,
    annotations_len: usize,
    thinking_expanded: u64,
    /// The tool blocks as they are drawn (id, status, sizes, turn): a tool
    /// that starts or ends re-keys the entry; streaming text does not.
    tool_blocks: u64,
    accent: Color,
    /// [`App::messages_epoch`]: the list was cleared, truncated or replaced.
    messages_epoch: u64,
    /// Where the live turn starts, and a cheap identity of its committed
    /// messages (prompt text, each message's content address and size, uuid):
    /// the entry holds the live turn's committed part, so a different turn
    /// at the same list address and length must miss.
    live_turn_start: usize,
    live_turn: u64,
}

/// The committed part of a streaming transcript: every turn before the live
/// one, plus the live turn's committed part (its prompt, its committed
/// replies and its tool calls up to the first one still running). Only the
/// live part ([`LiveTurnPart`]) and the trailing annotations are drawn per
/// frame.
#[derive(Clone)]
struct CompletedMsgCache {
    key: CompletedMsgCacheKey,
    lines: Rc<Vec<RenderedLineItem>>,
    live: Rc<LiveTurnPart>,
    trailing: Rc<Vec<RenderedLineItem>>,
}

thread_local! {
    static MESSAGE_LINES_CACHE: RefCell<Option<MessageLinesCache>> = const { RefCell::new(None) };
    /// Stores rendered lines for the committed prefix (all messages before the
    /// live turn); valid and reused across streaming deltas.
    static COMPLETED_MSG_CACHE: RefCell<Option<CompletedMsgCache>> = const { RefCell::new(None) };
}

// Instrumentation so tests can prove the committed prefix is served from cache
// (a hit) rather than rebuilt on every streaming frame. Compiled out of release
// builds.
#[cfg(test)]
thread_local! {
    static PREFIX_CACHE_HITS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static PREFIX_CACHE_MISSES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn record_prefix_cache_hit() {
    PREFIX_CACHE_HITS.with(|c| c.set(c.get() + 1));
}
#[cfg(test)]
fn record_prefix_cache_miss() {
    PREFIX_CACHE_MISSES.with(|c| c.set(c.get() + 1));
}
#[cfg(not(test))]
#[inline(always)]
fn record_prefix_cache_hit() {}
#[cfg(not(test))]
#[inline(always)]
fn record_prefix_cache_miss() {}

/// Test-only: `(hits, misses)` for the committed-prefix cache.
#[cfg(test)]
fn prefix_cache_counts() -> (u64, u64) {
    (
        PREFIX_CACHE_HITS.with(|c| c.get()),
        PREFIX_CACHE_MISSES.with(|c| c.get()),
    )
}

/// Test-only: reset the render caches and counters so a test starts clean and
/// is not affected by cache state left over from a previous render on this
/// thread.
#[cfg(test)]
fn reset_render_caches() {
    MESSAGE_LINES_CACHE.with(|c| *c.borrow_mut() = None);
    COMPLETED_MSG_CACHE.with(|c| *c.borrow_mut() = None);
    PREFIX_CACHE_HITS.with(|c| c.set(0));
    PREFIX_CACHE_MISSES.with(|c| c.set(0));
}

// -----------------------------------------------------------------------
// Top-level layout
// -----------------------------------------------------------------------

/// Render the entire application into the current frame.
pub fn render_app(frame: &mut Frame, app: &App) {
    let size = frame.area();
    app.last_terminal_width.set(size.width);
    app.last_selectable_area.set(size);

    // Fill the entire frame with a black background so the terminal's default
    // color (blue on Windows) doesn't bleed through cells not covered by widgets.
    frame.render_widget(
        Block::default().style(Style::default().bg(Color::Black).fg(Color::White)),
        size,
    );

    let prompt_focused = app.permission_request.is_none()
        && !app.history_search_overlay.visible
        && !app.agents_panel.focused;
    // Suggestions popup tracks whether the prompt accepts input, not whether
    // it is the focused widget. Text entry is allowed during streaming so the
    // user can queue the next message, so the typeahead popup must follow
    // that same affordance.
    let suggestions_visible =
        app.permission_request.is_none() && !app.history_search_overlay.visible;
    let status_visible = should_render_status_row(app);
    // One blank separator row above the status/input area when status is active,
    // matching the visual breathing room in the TS layout.
    let separator_height: u16 = if status_visible { 1 } else { 0 };
    let status_height: u16 = if status_visible {
        if app.is_streaming {
            // The spinner row is always a short single line.
            1
        } else if let Some(text) = app.status_message.as_deref() {
            // Measure how many terminal rows the message needs so that long
            // error strings (e.g. "Error: overloaded_error (529): …") wrap
            // instead of overflowing the input area.  Cap at 3 lines.
            let usable_width = size.width.max(1) as usize;
            let char_count = text.chars().count();
            char_count.div_ceil(usable_width).clamp(1, 3) as u16
        } else {
            1
        }
    } else {
        0
    };
    let suggestions_height = if suggestions_visible && !app.prompt_input.suggestions.is_empty() {
        app.prompt_input.suggestions.len().min(5) as u16
    } else {
        0
    };
    // The prompt body width is the terminal width minus the prompt prefix
    // ("> ") and the right-margin padding used inside `render_prompt_input`.
    // Keep this in sync with prefix_width=2 + right_pad=2 there.
    let prompt_text_width = size.width.saturating_sub(4);
    // While the `/effort` selector is open it DOCKS into the prompt area, fully
    // replacing the prompt box, so the row budget follows the docked panel height
    // (clamped by the layout below) instead of the prompt's own line count.
    let prompt_height = if app.effort_picker.visible {
        crate::effort_picker::DOCK_HEIGHT
    } else {
        input_height(&app.prompt_input, prompt_text_width) + 1 // +1 for model/mode status line
    };

    // Already stripped and capped to `maxLines` by `App::set_status_line_output`.
    let status_line_height: u16 = app
        .status_line_override
        .as_deref()
        .map_or(0, |text| u16::try_from(text.lines().count().max(1)).unwrap_or(u16::MAX));
    let dock_lines = queued_dock_lines(app);
    let dock_height = u16::try_from(dock_lines.len()).unwrap_or(u16::MAX);
    // Live agent panel: below the prompt, zero rows without agents. The
    // slash-command suggestion popup sits directly under the prompt (as in
    // Claude Code) and the panel goes below the popup while it is open.
    let now = chrono::Utc::now();
    let agent_rows = app.agents_panel.rows(now);
    let agents_panel_height =
        crate::agents_panel::panel_height_within(agent_rows.len(), size.height);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(1),
            Constraint::Length(separator_height),
            Constraint::Length(status_height),
            Constraint::Length(dock_height),
            Constraint::Length(prompt_height),
            Constraint::Length(suggestions_height),
            Constraint::Length(agents_panel_height),
            Constraint::Length(status_line_height),
            Constraint::Length(1),
        ])
        .split(size);
    // Take the dock and agent panel slots out so the indices below keep
    // naming the same rows.
    let dock_area = chunks[3];
    let agents_panel_area = chunks[6];
    app.last_suggestions_area.set(chunks[5]);
    let chunks = [chunks[0], chunks[1], chunks[2], chunks[4], chunks[5], chunks[7], chunks[8]];

    render_messages(frame, app, chunks[0]);
    // chunks[1] is the blank separator — intentionally left empty
    if status_height > 0 {
        render_status_row(frame, app, chunks[2]);
    }
    if dock_height > 0 {
        frame.render_widget(Paragraph::new(dock_lines), dock_area);
    }
    // The `/effort` selector replaces the prompt box while open: render it into
    // the input area (full width) and SKIP the prompt input. The prompt returns
    // when the picker closes on confirm/cancel.
    if app.effort_picker.visible {
        crate::effort_picker::render_effort_picker(
            frame,
            &app.effort_picker,
            chunks[3],
            app.frame_count,
        );
    } else {
        render_input(frame, app, chunks[3], prompt_focused);
    }
    app.last_input_area.set(chunks[3]);
    app.agents_panel.last_area.set(agents_panel_area);
    if agents_panel_area.height > 0 {
        crate::agents_panel::render_agents_panel(
            &agent_rows,
            &app.agents_panel,
            now,
            agents_panel_area,
            frame.buffer_mut(),
        );
    }
    if suggestions_height > 0 {
        render_prompt_suggestions(frame, app, chunks[4]);
    }
    if status_line_height > 0 {
        render_status_line_override(frame, app, chunks[5]);
    }
    render_footer(frame, app, chunks[6]);

    // Overlays (rendered on top in Z-order)

    // Permission dialog (highest priority)
    if let Some(ref pr) = app.permission_request {
        render_permission_dialog(frame, pr, size);
    }

    // Rewind flow (takes over screen)
    if app.rewind_flow.visible {
        render_rewind_flow(frame, &app.rewind_flow, size);
    }

    // Tasks overlay (Ctrl+T)
    if app.tasks_overlay.visible {
        render_tasks_overlay(frame, &app.tasks_overlay, size);
    }

    // `/tasks` agent list
    if app.agent_tasks.visible {
        crate::agent_tasks_view::render_agent_tasks(frame, app, size);
    }

    // New help overlay
    if app.help_overlay.visible {
        render_help_overlay(frame, &app.help_overlay, size);
    } else if app.show_help {
        // Legacy fallback â€” render the simple help overlay
        render_simple_help_overlay(frame, size);
    }

    // History search overlay
    if app.history_search_overlay.visible {
        render_history_search_overlay(
            frame,
            &app.history_search_overlay,
            &app.prompt_input.history,
            size,
        );
    } else if let Some(ref hs) = app.history_search {
        // Legacy history search rendering
        render_legacy_history_search(frame, hs, app, size);
    }

    // Settings screen (highest-priority full-screen overlay)
    if app.settings_screen.visible {
        render_settings_screen(frame, &app.settings_screen, size);
    }

    // Theme picker overlay
    if app.theme_screen.visible {
        render_theme_screen(frame, &app.theme_screen, size);
    }

    if app.stats_dialog.visible {
        render_stats_dialog(&app.stats_dialog, size, frame.buffer_mut());
    }

    if app.mcp_view.visible {
        render_mcp_view(&app.mcp_view, size, frame.buffer_mut());
    }

    if app.agents_menu.visible {
        render_agents_menu(&app.agents_menu, size, frame.buffer_mut());
    }

    if app.diff_viewer.visible {
        let mut state = app.diff_viewer.clone();
        render_diff_dialog(&mut state, size, frame.buffer_mut());
    }

    if app.paste_viewer.visible {
        crate::paste_viewer::render_paste_viewer_buf(&app.paste_viewer, size, frame.buffer_mut());
    }

    if app.global_search.visible {
        render_global_search(&app.global_search, size, frame.buffer_mut());
    }

    if app.feedback_survey.visible {
        render_feedback_survey(&app.feedback_survey, size, frame.buffer_mut());
    }

    if app.memory_file_selector.visible {
        render_memory_file_selector(&app.memory_file_selector, size, frame.buffer_mut());
    }

    if app.hooks_config_menu.visible {
        render_hooks_config_menu(&app.hooks_config_menu, size, frame.buffer_mut());
    }

    // Overage credit upsell banner
    if app.overage_upsell.visible {
        let banner_h = app.overage_upsell.height();
        if size.height > banner_h + 4 {
            let banner_area = Rect {
                x: size.x,
                y: size.y,
                width: size.width,
                height: banner_h,
            };
            render_overage_upsell(&app.overage_upsell, banner_area, frame.buffer_mut());
        }
    }

    // Voice mode availability notice
    if app.voice_mode_notice.visible {
        let notice_h = app.voice_mode_notice.height();
        if size.height > notice_h + 4 {
            let notice_area = Rect {
                x: size.x,
                y: size.y,
                width: size.width,
                height: notice_h,
            };
            render_voice_mode_notice(&app.voice_mode_notice, notice_area, frame.buffer_mut());
        }
    }

    // Memory update notification banner (bottom of message area)
    if app.memory_update_notification.visible {
        let notif_h = app.memory_update_notification.height();
        if size.height > notif_h + 4 {
            // Place at the bottom of the screen, just above the prompt bar area
            let notif_y = size.y + size.height.saturating_sub(notif_h + 4);
            let notif_area = Rect {
                x: size.x,
                y: notif_y,
                width: size.width,
                height: notif_h,
            };
            render_memory_update_notification(
                &app.memory_update_notification,
                notif_area,
                frame.buffer_mut(),
            );
        }
    }

    // Desktop upsell startup modal
    if app.desktop_upsell.visible {
        render_desktop_upsell_startup(&app.desktop_upsell, size, frame.buffer_mut());
    }

    // Import-config preview dialog
    if app.import_config_dialog.visible {
        render_import_config_dialog(frame, &app.import_config_dialog, size);
    }

    // Invalid config/settings dialog (shown when settings.json or AGENTS.md is malformed)
    if app.invalid_config_dialog.visible {
        render_invalid_config_dialog(frame, &app.invalid_config_dialog, size);
    }

    // Bypass-permissions confirmation dialog (topmost — rendered last so it sits above all)
    if app.bypass_permissions_dialog.visible {
        render_bypass_permissions_dialog(frame, &app.bypass_permissions_dialog, size);
    }

    // File injection warning dialog (shown when oversized/binary files detected)
    if app.file_injection_dialog.visible {
        render_file_injection_dialog(frame, &app.file_injection_dialog, size);
    }

    // AskUserQuestion dialog — renders above bypass-permissions so the model's
    // question is never obscured by the startup confirmation prompt.
    if app.ask_user_dialog.visible {
        render_ask_user_dialog(&app.ask_user_dialog, size, frame.buffer_mut());
    }

    // First-launch onboarding dialog (shown after bypass dialog, below elicitation)
    if app.onboarding_dialog.visible {
        render_onboarding_dialog(frame, &app.onboarding_dialog, size);
    }

    // The `/effort` selector is NOT an overlay — it docks into the prompt input
    // area (see the input dispatch above), replacing the prompt box while open.

    // Import-config source picker
    if app.import_config_picker.visible {
        render_dialog_select(frame, &app.import_config_picker, size);
    }

    // Connect-a-provider dialog (/connect command)
    if app.connect_dialog.visible {
        render_dialog_select(frame, &app.connect_dialog, size);
    }

    // API key input dialog (opened from /connect for key-based providers)
    if app.key_input_dialog.visible {
        render_key_input_dialog(frame, &app.key_input_dialog, size);
    }

    // Custom provider URL + API key dialog.
    if app.custom_provider_dialog.visible {
        render_custom_provider_dialog(frame, &app.custom_provider_dialog, size);
    }

    // "Free" composite-provider setup dialog (Zen + OpenRouter).
    if app.free_mode_dialog.visible {
        crate::free_mode_dialog::render_free_mode_dialog(frame, &app.free_mode_dialog, size);
    }

    // Device code / browser auth dialog (GitHub Copilot, Anthropic OAuth)
    if app.device_auth_dialog.visible {
        render_device_auth_dialog(frame, &app.device_auth_dialog, size);
    }

    // Ctrl+K command palette
    if app.command_palette.visible {
        render_dialog_select(frame, &app.command_palette, size);
    }

    // MCP elicitation dialog (highest priority modal — rendered last to sit on top)
    if app.elicitation.visible {
        render_elicitation_dialog(&app.elicitation, size, frame.buffer_mut());
    }

    // Model picker overlay
    if app.model_picker.visible {
        render_model_picker(&app.model_picker, size, frame.buffer_mut());
    }

    // Session browser overlay
    if app.session_browser.visible {
        render_session_browser(&app.session_browser, size, frame.buffer_mut());
    }

    // Session branching overlay
    if app.session_branching.visible {
        render_session_branching(&app.session_branching, size, frame.buffer_mut());
    }

    // Export format picker dialog
    if app.export_dialog.visible {
        render_export_dialog(frame, &app.export_dialog, size);
    }

    // Context visualization overlay
    if app.context_viz.visible {
        render_context_viz(
            frame,
            &app.context_viz,
            size,
            app.context_used_tokens,
            app.context_window_size,
            app.rate_limit_5h_pct,
            app.rate_limit_7day_pct,
            app.cost_usd,
        );
    }

    // MCP approval dialog
    if app.mcp_approval.visible {
        render_mcp_approval_dialog(&app.mcp_approval, size, frame.buffer_mut());
    }

    // Always show error modals on top of everything (highest priority)
    if let Some(notif) = app.notifications.current() {
        if notif.kind == NotificationKind::Error {
            let is_welcome_screen = app.messages.is_empty()
                && app.streaming_text.is_empty()
                && app.streaming_thinking.is_empty()
                && app.tool_use_blocks.is_empty()
                && app.system_annotations.is_empty();
            render_error_modal(
                frame,
                size,
                notif,
                app.error_modal_scroll_offset,
                app.footer_right_column_area.get(),
                is_welcome_screen,
            );
            return; // Don't render other overlays/notifications when error modal is showing
        }
    }

    let modal_active = is_modal_open(app);

    // Render non-error notifications as toast banners (unless another modal is open)
    if !modal_active && app.notifications.current().is_some() {
        render_notification_banner(frame, &app.notifications, size);
    }

    // ---- Text selection highlight (topmost post-pass) ---------------------
    // Restrict the selectable area to the transcript pane (last_msg_area)
    // so keyboard and mouse selection can't roam over the prompt box,
    // status bar, or other UI chrome. Falls back to the full frame when
    // the transcript is empty (welcome screen).
    let selectable = {
        let msg = app.last_msg_area.get();
        if msg.width > 0 && msg.height > 0 {
            msg
        } else {
            size
        }
    };
    app.last_selectable_area.set(selectable);
    apply_selection_highlight(frame, app);
    cache_selectable_row_text(frame, app);
    render_context_menu(frame, app);

    // Apply the active theme palette last, over everything rendered above,
    // so overlays and widgets are remapped consistently in a single pass.
    crate::theme::apply_theme_pass(frame.buffer_mut());
}

/// Snapshot the rendered text of every row inside the selectable area into
/// `app.last_row_text` so that subsequent double/triple-clicks can locate
/// word and paragraph boundaries (issue #149 follow-up).
fn cache_selectable_row_text(frame: &mut Frame, app: &App) {
    let selectable_area = app.last_selectable_area.get();
    if selectable_area.width == 0 || selectable_area.height == 0 {
        app.last_row_text.borrow_mut().clear();
        return;
    }
    let buf = frame.buffer_mut();
    let max_row = selectable_area
        .y
        .saturating_add(selectable_area.height)
        .saturating_sub(1);
    let max_col = selectable_area
        .x
        .saturating_add(selectable_area.width)
        .saturating_sub(1);
    let mut cache = app.last_row_text.borrow_mut();
    cache.clear();
    for row in selectable_area.y..=max_row {
        let mut s = String::new();
        for col in selectable_area.x..=max_col {
            if let Some(cell) = buf.cell_mut((col, row)) {
                let sym = cell.symbol();
                if sym.is_empty() || sym == "\0" {
                    s.push(' ');
                } else {
                    s.push_str(sym);
                }
            }
        }
        cache.insert(row, s);
    }
}

/// Post-render pass: invert colours on selected cells and extract the
/// selection text into `app.selection_text`.
fn apply_selection_highlight(frame: &mut Frame, app: &App) {
    // Keyboard selection mode: the anchor/focus screen rows come from the
    // renderer's projection of the content lines (kb_anchor_line / kb_cursor_line),
    // not from mouse-driven selection_anchor/focus. The column spans the full
    // pane width (line selection).
    let (anchor, focus) = if app.kb_select_mode {
        let area = app.last_selectable_area.get();
        if area.width == 0 || area.height == 0 {
            return;
        }
        if app.kb_terminal_width != app.last_terminal_width.get() {
            return;
        }
        let first = app.kb_anchor_line.min(app.kb_cursor_line);
        let last = app.kb_anchor_line.max(app.kb_cursor_line);
        let top = app.last_render_scroll_offset.get() as usize;
        if last < top || first >= top.saturating_add(area.height as usize) {
            return;
        }
        let right = area.x.saturating_add(area.width).saturating_sub(1);
        let (anchor_col, focus_col) = if app.kb_anchor_line <= app.kb_cursor_line {
            (area.x, right)
        } else {
            (right, area.x)
        };
        (
            (anchor_col, app.kb_anchor_screen_row.get()),
            (focus_col, app.kb_cursor_screen_row.get()),
        )
    } else {
        match (app.selection_anchor, app.selection_focus) {
            (Some(a), Some(f)) => (a, f),
            _ => return,
        }
    };

    let selectable_area = app.last_selectable_area.get();
    if selectable_area.width == 0 || selectable_area.height == 0 {
        return;
    }

    // Validate selection is within selectable bounds
    if anchor.0 < selectable_area.x
        || anchor.0 >= selectable_area.x.saturating_add(selectable_area.width)
        || anchor.1 < selectable_area.y
        || anchor.1 >= selectable_area.y.saturating_add(selectable_area.height)
    {
        return;
    }

    let max_row = selectable_area
        .y
        .saturating_add(selectable_area.height)
        .saturating_sub(1);
    let max_col = selectable_area
        .x
        .saturating_add(selectable_area.width)
        .saturating_sub(1);

    // Clamp anchor and focus to selectable bounds
    let anchor = (
        anchor.0.clamp(selectable_area.x, max_col),
        anchor.1.clamp(selectable_area.y, max_row),
    );
    let focus = (
        focus.0.clamp(selectable_area.x, max_col),
        focus.1.clamp(selectable_area.y, max_row),
    );

    // When anchor == focus, show a cursor bar on the single cell so the
    // user sees the selection entry point immediately (review point #10).
    if anchor == focus {
        if let Some(cell) = frame.buffer_mut().cell_mut((anchor.0, anchor.1)) {
            cell.set_style(
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Rgb(200, 200, 200)),
            );
        }
        *app.selection_text.borrow_mut() = String::new();
        return;
    }

    // Normalise so start ≤ end (row-major order).
    let (start, end) = if (anchor.1, anchor.0) <= (focus.1, focus.0) {
        (anchor, focus)
    } else {
        (focus, anchor)
    };

    let buf = frame.buffer_mut();
    let mut text = String::new();
    let last_row = end.1.min(max_row);
    for row in start.1..=last_row {
        let col_from = if row == start.1 {
            start.0
        } else {
            selectable_area.x
        };
        let col_to = if row == end.1 { end.0 } else { max_col };
        for col in col_from..=col_to {
            if let Some(cell) = buf.cell_mut((col, row)) {
                let sym = cell.symbol().to_owned();
                text.push_str(if sym.is_empty() || sym == "\0" {
                    " "
                } else {
                    &sym
                });
                // Highlight: white background, black foreground
                let new_style = Style::default()
                    .fg(Color::Black)
                    .bg(Color::Rgb(200, 200, 200));
                cell.set_style(new_style);
            }
        }
        if row < last_row {
            // Trim trailing spaces from line before newline
            while text.ends_with(' ') {
                text.pop();
            }
            text.push('\n');
        }
    }
    while text.ends_with(|c: char| c.is_whitespace()) {
        text.pop();
    }
    *app.selection_text.borrow_mut() = text;
}

/// Render a right-click context menu at the specified position.
fn render_context_menu(frame: &mut Frame, app: &App) {
    if let Some(menu) = app.context_menu_state {
        let selection_present = !app.selection_text.borrow().trim().is_empty();
        let items: Vec<(&str, bool)> = match menu.kind {
            ContextMenuKind::Message { message_index } => vec![
                ("Copy", app.messages.get(message_index).is_some()),
                ("Fork new chat", app.messages.get(message_index).is_some()),
            ],
            ContextMenuKind::Selection => vec![("Copy", selection_present)],
        };

        let menu_height = (items.len() as u16).saturating_add(2);
        let menu_width = items
            .iter()
            .map(|(label, _)| label.len())
            .max()
            .unwrap_or(4)
            .saturating_add(4) as u16;

        // Clamp menu position to screen bounds
        let screen = frame.area();
        let menu_x = menu.x.min(screen.width.saturating_sub(menu_width + 1));
        let menu_y = menu.y.min(screen.height.saturating_sub(menu_height + 1));

        let menu_area = Rect {
            x: menu_x,
            y: menu_y,
            width: menu_width,
            height: menu_height,
        };

        // Draw menu background with border
        let menu_block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .style(Style::default().fg(Color::White).bg(Color::Rgb(24, 24, 30)))
            .border_style(Style::default().fg(CLAURST_ACCENT));
        menu_block.render(menu_area, frame.buffer_mut());

        // Render menu items
        let inner = Rect {
            x: menu_area.x + 1,
            y: menu_area.y + 1,
            width: menu_area.width.saturating_sub(2),
            height: menu_area.height.saturating_sub(2),
        };

        for (idx, (label, enabled)) in items.iter().enumerate() {
            if idx >= inner.height as usize {
                break;
            }

            let y = inner.y + idx as u16;
            let is_selected = idx == menu.selected_index;

            let fg_color = if *enabled {
                if is_selected {
                    Color::Black
                } else {
                    Color::White
                }
            } else {
                Color::DarkGray
            };

            let bg_color = if is_selected {
                if *enabled {
                    CLAURST_ACCENT
                } else {
                    Color::Rgb(24, 24, 30)
                }
            } else {
                Color::Rgb(24, 24, 30)
            };

            let style = Style::default().fg(fg_color).bg(bg_color);
            let padded_label = format!(
                " {:<width$} ",
                label,
                width = menu_width.saturating_sub(2) as usize
            );

            if let Some(cell) = frame.buffer_mut().cell_mut((inner.x, y)) {
                cell.set_symbol(&padded_label[0..1.min(padded_label.len())]);
                cell.set_style(style);
            }

            for (col_offset, ch) in padded_label.chars().enumerate() {
                if col_offset >= inner.width as usize {
                    break;
                }
                if let Some(cell) = frame
                    .buffer_mut()
                    .cell_mut((inner.x + col_offset as u16, y))
                {
                    cell.set_symbol(&ch.to_string());
                    cell.set_style(style);
                }
            }
        }
    }
}

// -----------------------------------------------------------------------
// Messages pane
// -----------------------------------------------------------------------

fn render_messages(frame: &mut Frame, app: &App, area: Rect) {
    // An open agent view replaces the main conversation in this pane.
    if let Some(view) = app.agent_view.as_ref() {
        render_agent_transcript(frame, app, view, area);
        return;
    }

    // Reserve space at the top for plugin hint banners
    let hint_height = if app.plugin_hints.iter().any(|h| h.is_visible()) {
        3u16
    } else {
        0
    };

    let (hint_area, content_area) = if hint_height > 0 && area.height > hint_height + 2 {
        let splits = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(hint_height), Constraint::Min(1)])
            .split(area);
        (Some(splits[0]), splits[1])
    } else {
        (None, area)
    };

    // Render plugin hint banner if there is one
    if let Some(ha) = hint_area {
        render_plugin_hints(frame, &app.plugin_hints, ha);
    }

    // The rich two-column welcome box is a full welcome SCREEN, shown only while
    // the transcript is empty. Once a conversation starts it is NOT kept as a
    // fixed header (which permanently ate ~9 rows, issue #310); instead a compact
    // banner is prepended to the transcript (see `welcome_banner_lines`) so it
    // scrolls away with the content and the conversation reclaims the space.
    let transcript_empty = app.messages.is_empty()
        && app.streaming_text.is_empty()
        && app.streaming_thinking.is_empty()
        && app.tool_use_blocks.is_empty()
        && app.system_annotations.is_empty();

    if transcript_empty {
        app.last_msg_area.set(Rect::default());
        app.message_row_map.borrow_mut().clear();
        app.thinking_row_map.borrow_mut().clear();
        render_welcome_box(frame, app, content_area);
        // Startup notices (remote session, +dir, away summary) sit just below
        // the welcome box on the empty screen.
        let notice_lines = startup_notice_lines(app, content_area.width);
        if !notice_lines.is_empty() && content_area.height > WELCOME_BOX_HEIGHT {
            let notices_area = Rect {
                x: content_area.x,
                y: content_area.y + WELCOME_BOX_HEIGHT,
                width: content_area.width,
                height: content_area.height - WELCOME_BOX_HEIGHT,
            };
            render_startup_notices(frame, app, notices_area);
        }
        return;
    }

    // Active conversation: the whole content area is the (scrollable) transcript.
    // The welcome box is no longer on screen, so clear the anchor rect used to
    // position error modals against its right column.
    app.footer_right_column_area.set(Rect::default());
    let msg_area = content_area;

    // Store the actual message pane bounds for mouse event handling (text selection, scrolling).
    app.last_msg_area.set(msg_area);

    let parts = render_message_segments(app, msg_area.width);
    let segments: Vec<&[RenderedLineItem]> = parts.iter().map(|p| p.as_slice()).collect();
    render_transcript_lines(frame, app, msg_area, &segments, true);
}

/// Draw transcript `lines` into `msg_area` with the pane's scrolling,
/// search highlight, keyboard selection, scrollbar and new-message
/// indicator. `track_messages` maps screen rows to main-session messages
/// (for the message context menu); an agent's view does not.
///
/// The content is given as consecutive `segments` (borrowed, never copied
/// whole): only the rows in view are cloned for drawing, so a long cached
/// transcript costs the same per frame as a short one.
fn render_transcript_lines(
    frame: &mut Frame,
    app: &App,
    msg_area: Rect,
    segments: &[&[RenderedLineItem]],
    track_messages: bool,
) {
    let total: usize = segments.iter().map(|s| s.len()).sum();
    let all = || segments.iter().flat_map(|s| s.iter());

    // Compute total virtual height and apply scroll clamping.
    // When auto_scroll is on we always show the tail; otherwise we respect
    // the user's scroll_offset.
    let content_height = total.min(u16::MAX as usize) as u16;
    let visible_height = msg_area.height; // no borders, full height available
    let max_scroll = content_height.saturating_sub(visible_height) as usize;
    let scroll = if app.auto_scroll {
        max_scroll
    } else {
        max_scroll.saturating_sub(app.scroll_offset)
    };
    // Only the rows in view are cloned for drawing.
    let window: Vec<RenderedLineItem> = all()
        .skip(scroll)
        .take(msg_area.height as usize)
        .cloned()
        .collect();
    // The sticky turn header (as stock's VirtualList pins it): the last
    // header entirely above the viewport is drawn over its first row.
    let sticky: Option<RenderedLineItem> = if scroll > 0 {
        all().take(scroll).filter(|item| item.is_header).last().cloned()
    } else {
        None
    };

    // Highlight search matches in transcript when global search is active
    let highlight = |mut item: RenderedLineItem| -> RenderedLineItem {
        if !(app.global_search.visible && !app.global_search.query.is_empty()) {
            return item;
        }
        let query_lc = app.global_search.query.to_lowercase();
        if item.search_text.to_lowercase().contains(query_lc.as_str()) {
            // Re-render the line with yellow highlight on matching spans
            let highlighted_spans: Vec<Span<'static>> = item
                .line
                .spans
                .into_iter()
                .map(|span| {
                    if span.content.to_lowercase().contains(query_lc.as_str()) {
                        Span::styled(
                            span.content,
                            span.style.bg(Color::Rgb(60, 50, 0)).fg(Color::Yellow),
                        )
                    } else {
                        span
                    }
                })
                .collect();
            item.line = ratatui::text::Line::from(highlighted_spans);
        }
        item
    };
    let window: Vec<RenderedLineItem> = window.into_iter().map(highlight).collect();
    let sticky = sticky.map(highlight);

    // Publish the max meaningful scroll offset so the next scroll event can
    // clamp `scroll_offset` against it (the content height is only known here,
    // at render time). Prevents unbounded inflation when scrolling past the top
    // (#223).
    app.last_max_scroll.set(max_scroll);
    app.total_message_lines.set(content_height as usize);
    // scroll_offset counts lines above the bottom (0 = at bottom).
    // ratatui scroll() takes an absolute top-row index, so convert:
    //   top_row = max_scroll - scroll_offset  (clamped to [0, max_scroll])

    let mut visible_rows: std::collections::HashMap<u16, usize> = std::collections::HashMap::new();
    let mut thinking_rows: std::collections::HashMap<u16, u64> = std::collections::HashMap::new();
    for (idx, item) in window.iter().enumerate() {
        let screen_row = msg_area.y.saturating_add(idx as u16);
        if let Some(message_index) = item.message_index.filter(|_| track_messages) {
            visible_rows.insert(screen_row, message_index);
        }
        if let Some(hash) = item.thinking_hash {
            thinking_rows.insert(screen_row, hash);
        }
    }
    *app.message_row_map.borrow_mut() = visible_rows;
    *app.thinking_row_map.borrow_mut() = thinking_rows;

    // No border — messages render directly into the area.
    let mut list = VirtualList::new();
    list.viewport_height = msg_area.height;
    list.sticky_bottom = app.auto_scroll;

    // Populate the content-line cache for keyboard selection mode. The
    // cursor/anchor are content line indices; this cache is the source of
    // truth for copy (so selections extending past the viewport copy in
    // full). Must run before `lines` is moved into the list widget.
    if app.kb_select_mode && app.kb_terminal_width == app.last_terminal_width.get() {
        let texts: Vec<String> = all().map(|item| flatten_line_text(&item.line)).collect();
        *app.kb_line_text.borrow_mut() = texts;
    }

    // Track scroll offset for selection validation
    app.last_render_scroll_offset.set(scroll as u16);

    // The window starts at the first row in view. With a sticky header it
    // goes first, one row above the viewport, so the list pins it over row
    // 0 exactly as it pinned it over the full list.
    list.sticky_bottom = false;
    let pinned = sticky.is_some();
    let mut items = Vec::with_capacity(window.len() + 1);
    items.extend(sticky);
    items.extend(window);
    list.set_items(items);
    list.scroll_offset = if pinned { 1 } else { 0 };

    // Project the keyboard selection's content lines to screen rows so
    // apply_selection_highlight (the topmost post-pass in render_app) can
    // highlight the visible part. Clamping to the pane edge mirrors how
    // mouse drags clamp: the highlight visibly extends to the edge while
    // copy reads the full content range from the line cache.
    if app.kb_select_mode {
        app.kb_anchor_screen_row.set(project_line_to_pane_row(
            app.kb_anchor_line,
            msg_area,
            scroll,
        ));
        app.kb_cursor_screen_row.set(project_line_to_pane_row(
            app.kb_cursor_line,
            msg_area,
            scroll,
        ));
    }

    list.render(msg_area, frame.buffer_mut());

    // Scrollbar: thin vertical strip flush with the right edge — no arrow
    // caps, no visible track, muted thumb color. Mirrors Windows Terminal /
    // most modern terminal scrollbars rather than ratatui's chunky default.
    if content_height > visible_height {
        use ratatui::widgets::{Scrollbar, ScrollbarOrientation, ScrollbarState};

        // ratatui 0.29's Scrollbar maps `position` over `content_length - 1`,
        // not over a 0..=max_scroll range. Passing `content_height` directly
        // makes the thumb top out at `content / (content + viewport)` of the
        // track when fully scrolled — i.e. it never reaches the bottom.
        // Fix: tell ratatui the content length is the number of distinct
        // scroll positions (`max_scroll + 1`), keeping `viewport_content_length`
        // for the proportional thumb size.
        let content_len = max_scroll + 1;
        let mut scrollbar_state = ScrollbarState::new(content_len)
            .position(scroll.min(max_scroll))
            .viewport_content_length(visible_height as usize);

        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(None)
            .thumb_symbol("\u{2590}") // ▐ right half block — thin vertical strip
            .thumb_style(Style::default().fg(Color::Rgb(110, 110, 130)));

        frame.render_stateful_widget(scrollbar, msg_area, &mut scrollbar_state);
    }

    // “â†” N new messages” indicator when scrolled up and new messages arrived.
    if app.new_messages_while_scrolled > 0 && msg_area.height > 4 && msg_area.width > 20 {
        let indicator = format!(
            " \u{2193} {} new message{} ",
            app.new_messages_while_scrolled,
            if app.new_messages_while_scrolled == 1 {
                ""
            } else {
                "s"
            }
        );
        let ind_len = indicator.len() as u16;
        let ind_x = msg_area
            .x
            .saturating_add(msg_area.width.saturating_sub(ind_len + 2));
        let ind_y = msg_area.y + msg_area.height.saturating_sub(1);
        let ind_area = Rect {
            x: ind_x,
            y: ind_y,
            width: ind_len.min(msg_area.width.saturating_sub(2)),
            height: 1,
        };
        let ind_line = Line::from(vec![Span::styled(
            indicator,
            Style::default()
                .fg(Color::Black)
                .bg(CLAUDE_ORANGE)
                .add_modifier(Modifier::BOLD),
        )]);
        frame.render_widget(Paragraph::new(vec![ind_line]), ind_area);
    }
}

/// The open agent view: the agent's conversation (from its transcript
/// store) drawn by the same transcript renderer as the main session, with a
/// header line and its undelivered messages in grey at the end.
fn render_agent_transcript(
    frame: &mut Frame,
    app: &App,
    view: &crate::agent_view::AgentViewState,
    area: Rect,
) {
    app.footer_right_column_area.set(Rect::default());
    app.last_msg_area.set(area);
    let parts = agent_transcript_items(app, view, area.width);
    let segments: Vec<&[RenderedLineItem]> = parts.iter().map(|p| p.as_slice()).collect();
    render_transcript_lines(frame, app, area, &segments, false);
}

/// Forget the agent view's cached body (the view was closed).
pub(crate) fn clear_agent_view_cache() {
    AGENT_VIEW_CACHE.with(|cache| *cache.borrow_mut() = None);
}

/// What the agent view's cached body depends on.
#[derive(Clone, PartialEq)]
struct AgentViewCacheKey {
    agent_id: String,
    /// The transcript's committed revision: streaming text does not change
    /// it, so a streaming agent is served from cache.
    version: u64,
    width: u16,
    /// The expanded thinking blocks (the set's contents, not its size).
    expanded: u64,
    accent: Color,
}

struct AgentViewCache {
    key: AgentViewCacheKey,
    /// The committed part of the view (markers and the conversation up to
    /// the live part of its last turn), shared with each frame.
    body: Rc<Vec<RenderedLineItem>>,
    /// The live part's inputs (`None`: no turn to split; the body is then
    /// the whole conversation, built from a copy each time it changes).
    live: Option<Rc<LiveTurnPart>>,
    /// The annotations after the last message.
    trailing: Rc<Vec<RenderedLineItem>>,
}

thread_local! {
    static AGENT_VIEW_CACHE: std::cell::RefCell<Option<AgentViewCache>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    /// Body rebuilds of the agent view (tests check the cache with it).
    pub(crate) static AGENT_VIEW_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The agent's conversation, built from a copy of its transcript: the
/// committed items, the live part's inputs and the trailing annotations
/// (see [`build_committed_split`]); without a turn, the whole conversation
/// as the committed items.
fn agent_transcript_body(
    app: &App,
    state: &claurst_query::TranscriptState,
    width: u16,
) -> (Vec<RenderedLineItem>, Option<LiveTurnPart>, Vec<RenderedLineItem>) {
    use claurst_query::{NoteKind, ToolCallStatus};
    let tool_blocks: Vec<ToolUseBlock> = state
        .tool_calls
        .iter()
        .map(|call| ToolUseBlock {
            id: call.id.clone(),
            name: call.name.clone(),
            turn_index: state.kept_turn_index(call),
            status: match call.status {
                ToolCallStatus::Running => ToolStatus::Running,
                ToolCallStatus::Done => ToolStatus::Done,
                ToolCallStatus::Error => ToolStatus::Error,
            },
            output_preview: call.output_preview.clone(),
            input_json: call.input_json.clone(),
        })
        .collect();
    let annotations: Vec<SystemAnnotation> = state
        .notes
        .iter()
        .map(|note| SystemAnnotation {
            after_index: note.after_index,
            text: note.text.clone(),
            style: match note.kind {
                NoteKind::Info => SystemMessageStyle::Info,
                NoteKind::Warning | NoteKind::Error => SystemMessageStyle::Warning,
            },
        })
        .collect();
    let conversation = ConversationView {
        messages: &state.messages,
        tool_use_blocks: &tool_blocks,
        streaming_text: &state.streaming_text,
        streaming_thinking: &state.streaming_thinking,
        is_streaming: state.running,
        turn_metadata: &[],
        system_annotations: &annotations,
    };
    // Fixed frame for the committed part: it never depends on the
    // animation (running tool calls are in the live part).
    match build_committed_split(app, &conversation, width, 0) {
        Some((items, live, trailing)) => (items, Some(live), trailing),
        None => (build_view_items(app, &conversation, width, 0), None, Vec::new()),
    }
}

/// Index in the agent view's `body` right after the prompt of the oldest
/// kept turn (where the "N earlier steps not kept" marker belongs), or 0
/// when the transcript has no user message.
fn first_prompt_end(
    state: &claurst_query::TranscriptState,
    body: &[RenderedLineItem],
    width: u16,
) -> usize {
    let Some(user_index) = state.messages.iter().position(|m| m.role == Role::User) else {
        return 0;
    };
    let prompt_lines = render_transcript_user_message(&state.messages[user_index], None, width).len();
    body.iter()
        .position(|item| item.is_header && item.message_index == Some(user_index))
        .map(|start| (start + prompt_lines).min(body.len()))
        .unwrap_or(0)
}

/// Lines of the agent view (see [`render_agent_transcript`]): the live
/// header, the cached body (rebuilt only when the transcript, the width, the
/// expanded thinking or the accent change, never for the animation), and the
/// live tail (spinner status line, undelivered messages).
fn agent_transcript_items(
    app: &App,
    view: &crate::agent_view::AgentViewState,
    width: u16,
) -> Vec<Rc<Vec<RenderedLineItem>>> {
    // A live entry, or the history row of an agent that left the panel.
    let entry = app.agents_panel.registry().get_known(&view.agent_id);
    let dim = Style::default().fg(Color::DarkGray);
    let mut items = Vec::new();

    // Header: whose conversation this is and how it stands.
    let name = crate::agents_panel::one_line(&view.name);
    let state_text = match &entry {
        Some(e) if e.status.is_terminal() => e.status.to_string(),
        Some(e) => format!("{} \u{00b7} {}", e.status.label(), e.activity),
        None => "no longer listed".to_string(),
    };
    push_rendered_items(
        &mut items,
        vec![Line::from(vec![
            Span::styled("  agent ", dim),
            Span::styled(
                name,
                Style::default().fg(app.accent_color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("  {}", crate::agents_panel::one_line(&state_text)), dim),
            Span::styled(
                "   esc interrupts its turn \u{00b7} esc / \u{2190} goes back",
                dim,
            ),
        ])],
        None,
        false,
    );

    // The committed body (the agent's conversation up to the live part of
    // its last turn) is rebuilt only when the transcript's committed
    // revision, the width, the expanded thinking blocks or the accent
    // change: streaming text and the animation are drawn per frame. The
    // transcript lock is held only to copy what is needed, never while
    // rendering, so the agent's event forwarder is not held up.
    let transcript = view.session.transcript().clone();
    let (committed, running, status, live_text, live_thinking) = {
        let state = transcript.lock();
        (
            transcript.committed_version(),
            state.running,
            state.status.clone().filter(|_| state.running),
            state.streaming_text.clone(),
            state.streaming_thinking.clone(),
        )
    };
    let key = AgentViewCacheKey {
        agent_id: view.agent_id.clone(),
        version: committed,
        width,
        expanded: thinking_expanded_key(&app.thinking_expanded),
        accent: app.accent_color,
    };
    let cached = AGENT_VIEW_CACHE.with(|cache| {
        cache
            .borrow()
            .as_ref()
            .filter(|c| c.key == key)
            .map(|c| (c.body.clone(), c.live.clone(), c.trailing.clone()))
    });
    let (body, live, trailing) = match cached {
        Some(hit) => hit,
        None => {
            let snapshot = transcript.lock().clone();
            let (body, live, trailing) = agent_view_static_body(app, &snapshot, width);
            #[cfg(test)]
            AGENT_VIEW_BUILDS.with(|n| n.set(n.get() + 1));
            let (body, live, trailing) = (Rc::new(body), live.map(Rc::new), Rc::new(trailing));
            AGENT_VIEW_CACHE.with(|cache| {
                *cache.borrow_mut() = Some(AgentViewCache {
                    key,
                    body: body.clone(),
                    live: live.clone(),
                    trailing: trailing.clone(),
                });
            });
            (body, live, trailing)
        }
    };
    // The live part of the last turn: streaming text, live thinking,
    // running tool calls (with their spinners).
    let live_items = match &live {
        Some(live) => {
            let text = Some(live_text.as_str()).filter(|t| !t.is_empty());
            let thinking = Some(live_thinking.as_str()).filter(|t| !t.is_empty());
            let active = running || live.any_running();
            live_turn_items(live, text, thinking, active, app.frame_count, width)
        }
        None => Vec::new(),
    };

    // Live tail: the status line with a spinner while the agent runs, and
    // the messages not delivered yet.
    let mut tail = Vec::new();
    if running {
        let line = status
            .as_deref()
            .map(crate::agents_panel::one_line)
            .unwrap_or_else(|| "working".to_string());
        push_rendered_items(
            &mut tail,
            vec![Line::from(vec![
                Span::styled(format!("  {} ", spinner_char(app.frame_count)), Style::default().fg(app.accent_color)),
                Span::styled(line, dim),
            ])],
            None,
            false,
        );
    }
    let pending = view.session.pending_messages();
    if !pending.is_empty() {
        let grey = Style::default().fg(Color::DarkGray);
        let lines: Vec<Line<'static>> = pending
            .iter()
            .map(|text| {
                Line::from(vec![
                    Span::styled("  \u{276f} ", grey),
                    Span::styled(crate::agents_panel::one_line(text), grey),
                    Span::styled(
                        "  (queued: delivered after its current tool calls)",
                        grey.add_modifier(Modifier::DIM),
                    ),
                ])
            })
            .collect();
        push_rendered_items(&mut tail, lines, None, false);
        push_blank_item(&mut tail);
    }
    vec![Rc::new(items), body, Rc::new(live_items), trailing, Rc::new(tail)]
}

/// The static part of the agent view: the dropped-turns marker, a blank
/// line, and the conversation with the dropped-steps marker after the
/// oldest kept prompt.
fn agent_view_static_body(
    app: &App,
    snapshot: &claurst_query::TranscriptState,
    width: u16,
) -> (Vec<RenderedLineItem>, Option<LiveTurnPart>, Vec<RenderedLineItem>) {
    let dim = Style::default().fg(Color::DarkGray);
    let mut items = Vec::new();
    let (body, live, trailing) = agent_transcript_body(app, snapshot, width);
    let steps_marker_at = first_prompt_end(snapshot, &body, width);
    let dropped_turns = snapshot.dropped_turns;
    let dropped_steps = snapshot.dropped_steps;
    // Whole turns dropped came before everything kept: their marker goes
    // on top.
    if dropped_turns > 0 {
        push_rendered_items(
            &mut items,
            vec![Line::from(Span::styled(
                format!(
                    "  \u{2026} {} earlier turn{} not kept",
                    dropped_turns,
                    if dropped_turns == 1 { "" } else { "s" }
                ),
                dim,
            ))],
            None,
            false,
        );
    }
    push_blank_item(&mut items);
    // Steps dropped from the oldest kept turn came after its prompt and
    // before its kept steps: their marker goes right after that prompt.
    let mut body = body;
    if dropped_steps > 0 {
        let marker = Line::from(Span::styled(
            format!(
                "  \u{2026} {} earlier step{} not kept",
                dropped_steps,
                if dropped_steps == 1 { "" } else { "s" }
            ),
            dim,
        ));
        let mut marker_items = Vec::new();
        push_rendered_items(&mut marker_items, vec![marker], None, false);
        let at = steps_marker_at.min(body.len());
        body.splice(at..at, marker_items);
    }
    items.extend(body);
    (items, live, trailing)
}

fn push_rendered_items(
    items: &mut Vec<RenderedLineItem>,
    lines: Vec<Line<'static>>,
    message_index: Option<usize>,
    mark_first_header: bool,
) {
    for (index, line) in lines.into_iter().enumerate() {
        items.push(RenderedLineItem {
            search_text: flatten_line_text(&line),
            is_header: mark_first_header && index == 0,
            message_index,
            thinking_hash: None,
            line,
        });
    }
}

/// Push tagged lines from `render_transcript_assistant_message_tagged`.
/// Lines with `Some(hash)` become clickable thinking headers.
fn push_rendered_items_tagged(
    items: &mut Vec<RenderedLineItem>,
    tagged: Vec<(Line<'static>, Option<u64>)>,
    message_index: Option<usize>,
) {
    for (line, thinking_hash) in tagged {
        items.push(RenderedLineItem {
            search_text: flatten_line_text(&line),
            is_header: false,
            message_index,
            thinking_hash,
            line,
        });
    }
}

fn push_blank_item(items: &mut Vec<RenderedLineItem>) {
    push_rendered_items(items, vec![Line::from("")], None, false);
}

/// The live thinking block: its shimmering header with the reasoning
/// `heading`, then the thinking streamed so far.
fn render_live_thinking_lines(
    heading: Option<String>,
    live_thinking: &str,
    frame_count: u64,
    width: u16,
) -> Vec<Line<'static>> {
    let mut header_spans = vec![Span::raw("  ▼ ")];
    header_spans.extend(shimmer_spans("Thinking", frame_count));
    if let Some(heading) = heading {
        header_spans.push(Span::styled(
            format!(": {}", heading),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        ));
    }
    let mut lines = vec![Line::from(header_spans)];
    lines.extend(render_thinking_live_content(live_thinking, width));
    lines
}

fn append_turn_items(
    items: &mut Vec<RenderedLineItem>,
    turn: &TranscriptTurn<'_>,
    ctx: &RenderContext,
    frame_count: u64,
    accent: Color,
) {
    let live = append_turn_committed_items(items, turn, ctx, frame_count, accent);
    items.extend(live_turn_items(
        &live,
        turn.live_text,
        turn.live_thinking,
        turn.active,
        frame_count,
        ctx.width,
    ));
}

/// What a turn's live part needs besides the streaming text, taken from its
/// committed part (see [`append_turn_committed_items`]).
#[derive(Debug, Clone, Default)]
struct LiveTurnPart {
    /// The turn's tool calls from the first one still running on (drawn each
    /// frame: their spinners move).
    blocks: Vec<ToolUseBlock>,
    /// Row-to-message mapping of the live sections.
    primary_message_index: usize,
    /// The reasoning heading of the committed replies (used when the live
    /// thinking has none).
    committed_heading: Option<String>,
    /// The turn's metadata line (drawn once the turn is no longer active).
    meta_line: Option<Line<'static>>,
    /// The turn has committed replies or tool calls.
    has_committed_content: bool,
}

impl LiveTurnPart {
    fn any_running(&self) -> bool {
        self.blocks.iter().any(|b| b.status == ToolStatus::Running)
    }
}

/// The committed part of a turn: its prompt, its committed replies and its
/// tool calls up to the first one still running. Everything after that (the
/// running calls, live thinking, the "Thinking" shimmer, the streaming text,
/// the metadata line) is the live part, drawn by [`live_turn_items`]; the
/// two together are exactly the turn as one pass would draw it.
fn append_turn_committed_items(
    items: &mut Vec<RenderedLineItem>,
    turn: &TranscriptTurn<'_>,
    ctx: &RenderContext,
    frame_count: u64,
    accent: Color,
) -> LiveTurnPart {
    let width = ctx.width;
    push_rendered_items(
        items,
        render_transcript_user_message(turn.user_message, turn.metadata, width),
        Some(turn.user_index),
        true,
    );

    enum SectionContent {
        Plain(Vec<Line<'static>>),
        Tagged(Vec<(Line<'static>, Option<u64>)>),
    }

    let mut sections: Vec<(SectionContent, Option<usize>)> = Vec::new();
    for (message_index, message) in &turn.assistant_messages {
        let tagged = render_transcript_assistant_message_tagged(message, ctx);
        if !tagged.is_empty() {
            sections.push((SectionContent::Tagged(tagged), Some(*message_index)));
        }
    }

    let first_running = turn
        .tool_blocks
        .iter()
        .position(|b| b.status == ToolStatus::Running)
        .unwrap_or(turn.tool_blocks.len());
    for block in &turn.tool_blocks[..first_running] {
        let mut lines = Vec::new();
        render_tool_block_lines(&mut lines, block, frame_count);
        if !lines.is_empty() {
            sections.push((
                SectionContent::Plain(lines),
                Some(turn.primary_message_index()),
            ));
        }
    }

    let has_committed_sections = !sections.is_empty();
    if has_committed_sections {
        push_blank_item(items);
        let total_sections = sections.len();
        for (index, (content, message_index)) in sections.into_iter().enumerate() {
            match content {
                SectionContent::Plain(lines) => {
                    push_rendered_items(items, lines, message_index, false)
                }
                SectionContent::Tagged(tagged) => {
                    push_rendered_items_tagged(items, tagged, message_index)
                }
            }
            if index + 1 < total_sections {
                push_blank_item(items);
            }
        }
    }

    // The heading of the committed replies, as `reasoning_heading` falls
    // back to it when the live thinking has none.
    let committed_heading = TranscriptTurn {
        live_thinking: None,
        live_text: None,
        tool_blocks: Vec::new(),
        assistant_messages: turn.assistant_messages.clone(),
        ..*turn
    }
    .reasoning_heading();

    LiveTurnPart {
        blocks: turn.tool_blocks[first_running..].iter().map(|b| (*b).clone()).collect(),
        primary_message_index: turn.primary_message_index(),
        committed_heading,
        meta_line: render_transcript_assistant_meta(turn.metadata, accent),
        has_committed_content: !turn.assistant_messages.is_empty() || !turn.tool_blocks.is_empty(),
    }
}

/// The live part of a turn (see [`append_turn_committed_items`]): its
/// running tool calls, live thinking, the "Thinking" shimmer, the streaming
/// text and, once the turn is no longer active, its metadata line. Its cost
/// depends on the streaming text, never on the rest of the transcript.
fn live_turn_items(
    live: &LiveTurnPart,
    live_text: Option<&str>,
    live_thinking: Option<&str>,
    active: bool,
    frame_count: u64,
    width: u16,
) -> Vec<RenderedLineItem> {
    let primary = Some(live.primary_message_index);
    let mut sections: Vec<Vec<Line<'static>>> = Vec::new();
    for block in &live.blocks {
        let mut lines = Vec::new();
        render_tool_block_lines(&mut lines, block, frame_count);
        if !lines.is_empty() {
            sections.push(lines);
        }
    }

    if active {
        if let Some(text) = live_thinking {
            let heading = crate::transcript_turn::reasoning_heading(text)
                .or_else(|| live.committed_heading.clone());
            sections.push(render_live_thinking_lines(heading, text, frame_count, width));
        }
    }

    // Show a "Thinking" shimmer when the turn is active but no text or
    // thinking content has arrived yet — gives visual feedback that the
    // model is working (especially for providers without thinking support).
    if active && live_text.is_none() && live_thinking.is_none() && !live.any_running() {
        let mut spans = vec![Span::raw("  ")];
        spans.extend(shimmer_spans("Thinking", frame_count));
        sections.push(vec![Line::from(spans)]);
    }

    if let Some(text) = live_text {
        let lines = render_transcript_live_text(text, width);
        if !lines.is_empty() {
            sections.push(lines);
        }
    }

    if !active {
        if let Some(meta_line) = live.meta_line.clone() {
            let has_visible = live.has_committed_content || live_text.is_some() || live_thinking.is_some();
            if has_visible {
                sections.push(vec![meta_line]);
            }
        }
    }

    let mut items = Vec::new();
    if !sections.is_empty() {
        // The separator after the committed sections, or the blank that
        // opens the turn's sections when it has none: a blank either way.
        push_blank_item(&mut items);
        let total_sections = sections.len();
        for (index, lines) in sections.into_iter().enumerate() {
            push_rendered_items(&mut items, lines, primary, false);
            if index + 1 < total_sections {
                push_blank_item(&mut items);
            }
        }
    }
    push_blank_item(&mut items);
    items
}

/// Append rendered items for the transcript messages in `[start, end)` to
/// `items`, mirroring the single linear pass used by the full transcript build.
///
/// System annotations are emitted at the top of each landed index exactly as
/// the full pass does; `emit_end_annotations` additionally flushes the
/// annotations anchored at `end` (used when `end` is the true message count so
/// trailing annotations are not lost).
///
/// Splitting the pass at a turn boundary is byte-identical to building the whole
/// range in one shot: `range(0, k, false)` followed by `range(k, total, true)`
/// produces exactly the same items as `range(0, total, true)` whenever `k` is an
/// index the linear pass lands on (i.e. a turn's user index). This is what lets
/// the streaming path serve the committed prefix from cache and rebuild only the
/// live tail without any risk of ghosting.
#[allow(clippy::too_many_arguments)]
fn build_message_items_range(
    app: &App,
    view: &ConversationView<'_>,
    width: u16,
    ctx: &RenderContext,
    turn_map: &std::collections::HashMap<usize, &TranscriptTurn<'_>>,
    start: usize,
    end: usize,
    emit_end_annotations: bool,
    frame_count: u64,
    items: &mut Vec<RenderedLineItem>,
) {
    let mut index = start;
    while index < end {
        for ann in view
            .system_annotations
            .iter()
            .filter(|ann| ann.after_index == index)
        {
            let mut lines = Vec::new();
            render_system_annotation_lines(&mut lines, ann, width as usize);
            push_rendered_items(items, lines, None, false);
        }

        let message = &view.messages[index];
        if message.role == Role::User {
            if let Some(&turn) = turn_map.get(&index) {
                append_turn_items(items, turn, ctx, frame_count, app.accent_color);
                index = turn.end_message_index + 1;
                continue;
            }
        }

        let tagged = render_transcript_assistant_message_tagged(message, ctx);
        push_rendered_items_tagged(items, tagged, Some(index));
        push_blank_item(items);
        index += 1;
    }

    if emit_end_annotations {
        for ann in view
            .system_annotations
            .iter()
            .filter(|ann| ann.after_index == end)
        {
            let mut lines = Vec::new();
            render_system_annotation_lines(&mut lines, ann, width as usize);
            push_rendered_items(items, lines, None, false);
        }
    }
}

/// Build the full transcript item list from scratch (no caching). Used for the
/// non-streaming path, the streaming fallback, and as the correctness reference
/// in tests.
fn build_all_items(app: &App, width: u16) -> Vec<RenderedLineItem> {
    let mut items = Vec::new();
    // Prepend the compact welcome banner as ordinary scrollable content so it
    // scrolls away with the conversation instead of sitting in a fixed header
    // (issue #310).
    push_rendered_items(&mut items, welcome_banner_lines(app, width), None, false);
    items.extend(build_view_items(app, &ConversationView::of_app(app), width, app.frame_count));
    items
}

/// The transcript items of any conversation (the main session's or a
/// sub-agent's), built from scratch: no welcome banner, no caching.
/// `frame_count` drives the animated parts (spinners, shimmer); the agent
/// view passes a fixed value so its cached body does not depend on the frame.
fn build_view_items(
    app: &App,
    view: &ConversationView<'_>,
    width: u16,
    frame_count: u64,
) -> Vec<RenderedLineItem> {
    // Build `tool_names` and the render context ONCE per rebuild and lend them
    // to every message renderer (issue #222).
    let tool_names = build_tool_names(view.messages);
    let ctx = RenderContext {
        width,
        highlight: true,
        show_thinking: false,
        tool_names: &tool_names,
        expanded_thinking: &app.thinking_expanded,
    };
    let turns = build_view_turns(view);
    let mut turn_map = std::collections::HashMap::new();
    for turn in &turns {
        turn_map.insert(turn.user_index, turn);
    }

    let total = view.messages.len();
    let mut items = Vec::new();
    build_message_items_range(app, view, width, &ctx, &turn_map, 0, total, true, frame_count, &mut items);

    if total == 0 && !view.tool_use_blocks.is_empty() {
        for block in view.tool_use_blocks {
            let mut lines = Vec::new();
            render_tool_block_lines(&mut lines, block, frame_count);
            push_rendered_items(&mut items, lines, None, false);
            push_blank_item(&mut items);
        }
    }

    items
}

/// The transcript's items as one list (tests compare it with a full build).
#[cfg(test)]
fn render_message_items(app: &App, width: u16) -> Vec<RenderedLineItem> {
    render_message_segments(app, width)
        .iter()
        .flat_map(|part| part.iter().cloned())
        .collect()
}

/// The transcript's items as consecutive parts. Cached parts are shared
/// (`Rc`), so a frame never copies the whole transcript: while streaming,
/// only the live part of the live turn is built per frame.
fn render_message_segments(app: &App, width: u16) -> Vec<Rc<Vec<RenderedLineItem>>> {
    let streaming =
        app.is_streaming || !app.streaming_text.is_empty() || !app.streaming_thinking.is_empty();
    let has_running_tool_blocks = app
        .tool_use_blocks
        .iter()
        .any(|block| block.status == ToolStatus::Running);
    let cacheable = !streaming && !has_running_tool_blocks;

    if !cacheable {
        // Live content is on screen. Instead of re-rendering the whole backlog
        // every frame (the O(messages^2) hot path from issue #222), serve the
        // committed prefix from cache and rebuild only the live tail.
        return render_streaming_items(app, width);
    }

    // Fast path: nothing live — use the full-result cache (ptr-stable check).
    let full_key = MessageLinesCacheKey {
        width,
        transcript_version: app.transcript_version.get(),
        messages_ptr: app.messages.as_ptr() as usize,
        messages_len: app.messages.len(),
        annotations_ptr: app.system_annotations.as_ptr() as usize,
        annotations_len: app.system_annotations.len(),
        thinking_expanded: thinking_expanded_key(&app.thinking_expanded),
    };
    if let Some(lines) = MESSAGE_LINES_CACHE.with(|cache| {
        cache
            .borrow()
            .as_ref()
            .filter(|c| c.key == full_key)
            .map(|c| c.lines.clone())
    }) {
        return vec![lines];
    }

    let items = Rc::new(build_all_items(app, width));
    MESSAGE_LINES_CACHE.with(|cache| {
        *cache.borrow_mut() = Some(MessageLinesCache {
            key: full_key,
            lines: items.clone(),
        });
    });
    vec![items]
}

/// A cheap identity of the live turn's committed messages: the prompt's
/// text (bounded) and, per message, its uuid and the address and size of
/// its content. O(messages of the live turn), no rendering.
fn live_turn_key(messages: &[claurst_core::types::Message], start: usize) -> u64 {
    use claurst_core::types::MessageContent;
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for (i, m) in messages.iter().enumerate().skip(start) {
        m.uuid.hash(&mut h);
        match &m.content {
            MessageContent::Text(text) => {
                (text.as_ptr() as usize, text.len()).hash(&mut h);
                if i == start {
                    text.get(..text.len().min(4096)).unwrap_or(text).hash(&mut h);
                }
            }
            MessageContent::Blocks(blocks) => {
                (blocks.as_ptr() as usize, blocks.len()).hash(&mut h);
                if i == start {
                    m.get_all_text().chars().take(4096).collect::<String>().hash(&mut h);
                }
            }
        }
    }
    h.finish()
}

/// Drop the main transcript's render caches (the message list was cleared,
/// truncated or replaced).
pub(crate) fn clear_message_caches() {
    MESSAGE_LINES_CACHE.with(|c| *c.borrow_mut() = None);
    COMPLETED_MSG_CACHE.with(|c| *c.borrow_mut() = None);
}

/// A cheap signature of the tool blocks as drawn (no rendering).
fn tool_blocks_key(blocks: &[ToolUseBlock]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    blocks.len().hash(&mut h);
    for b in blocks {
        b.id.hash(&mut h);
        match b.status {
            ToolStatus::Running => 0u8,
            ToolStatus::Done => 1,
            ToolStatus::Error => 2,
        }
        .hash(&mut h);
        b.turn_index.hash(&mut h);
        b.input_json.len().hash(&mut h);
        b.output_preview.as_ref().map(String::len).hash(&mut h);
    }
    h.finish()
}

/// The committed items of a transcript whose last turn is live: every turn
/// before it, the annotations at its start and its committed part; with the
/// live part's inputs and the trailing annotations. `None` when there is no
/// turn (nothing to split).
fn build_committed_split(
    app: &App,
    view: &ConversationView<'_>,
    width: u16,
    frame_count: u64,
) -> Option<(Vec<RenderedLineItem>, LiveTurnPart, Vec<RenderedLineItem>)> {
    let tool_names = build_tool_names(view.messages);
    let ctx = RenderContext {
        width,
        highlight: true,
        show_thinking: false,
        tool_names: &tool_names,
        expanded_thinking: &app.thinking_expanded,
    };
    let turns = build_view_turns(view);
    let last = turns.last()?;
    let split_idx = last.user_index;
    let mut turn_map = std::collections::HashMap::new();
    for turn in &turns {
        turn_map.insert(turn.user_index, turn);
    }
    let mut items = Vec::new();
    build_message_items_range(
        app, view, width, &ctx, &turn_map, 0, split_idx, false, frame_count, &mut items,
    );
    // The annotations the single pass draws before the live turn's prompt.
    for ann in view.system_annotations.iter().filter(|ann| ann.after_index == split_idx) {
        let mut lines = Vec::new();
        render_system_annotation_lines(&mut lines, ann, width as usize);
        push_rendered_items(&mut items, lines, None, false);
    }
    let live = append_turn_committed_items(&mut items, last, &ctx, frame_count, app.accent_color);
    // The live turn runs to the end: the annotations after the last message
    // follow it.
    let total = view.messages.len();
    let mut trailing = Vec::new();
    for ann in view.system_annotations.iter().filter(|ann| ann.after_index == total) {
        let mut lines = Vec::new();
        render_system_annotation_lines(&mut lines, ann, width as usize);
        push_rendered_items(&mut trailing, lines, None, false);
    }
    Some((items, live, trailing))
}

/// Render the transcript while there is live content on screen.
///
/// The only part of the transcript that changes between streaming frames is the
/// last turn (its live text/thinking and any running tool blocks). Every earlier
/// turn is already committed and byte-identical to a full rebuild, so we serve
/// that committed prefix from `COMPLETED_MSG_CACHE` and rebuild only the live
/// tail. Because `build_message_items_range` splits the exact same linear pass
/// at a turn boundary, `prefix ++ tail` is identical to `build_all_items` — no
/// ghosting, no missing content.
fn render_streaming_items(app: &App, width: u16) -> Vec<Rc<Vec<RenderedLineItem>>> {
    // The live turn starts at the last user message.
    let live_turn_start = app
        .messages
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    // The committed part is keyed by identity and the drawn tool blocks
    // (NOT by `transcript_version`, which bumps on every streaming token and
    // would churn the entry away each frame, issue #222): during streaming
    // it is served from cache every frame after the first, and only the live
    // part of the live turn is built.
    let key = CompletedMsgCacheKey {
        width,
        prefix_len: 0,
        messages_ptr: app.messages.as_ptr() as usize,
        messages_len: app.messages.len(),
        annotations_ptr: app.system_annotations.as_ptr() as usize,
        annotations_len: app.system_annotations.len(),
        thinking_expanded: thinking_expanded_key(&app.thinking_expanded),
        tool_blocks: tool_blocks_key(&app.tool_use_blocks),
        accent: app.accent_color,
        messages_epoch: app.messages_epoch,
        live_turn_start,
        live_turn: live_turn_key(&app.messages, live_turn_start),
    };
    let cached = COMPLETED_MSG_CACHE.with(|cache| {
        cache.borrow().as_ref().filter(|c| c.key == key).cloned()
    });
    let entry = match cached {
        Some(entry) => {
            record_prefix_cache_hit();
            entry
        }
        None => {
            record_prefix_cache_miss();
            // Without a turn (e.g. tool-blocks-only welcome state) there is no
            // stable part to reuse: a full rebuild.
            let Some((lines, live, trailing)) =
                build_committed_split(app, &ConversationView::of_app(app), width, app.frame_count)
            else {
                return vec![Rc::new(build_all_items(app, width))];
            };
            let entry = CompletedMsgCache {
                key,
                lines: Rc::new(lines),
                live: Rc::new(live),
                trailing: Rc::new(trailing),
            };
            COMPLETED_MSG_CACHE.with(|cache| *cache.borrow_mut() = Some(entry.clone()));
            entry
        }
    };

    // The welcome banner leads the transcript and scrolls away with content
    // (issue #310); it is drawn outside the cache, so banner ++ committed ++
    // live ++ trailing stays identical to `build_all_items`.
    let mut banner = Vec::new();
    push_rendered_items(&mut banner, welcome_banner_lines(app, width), None, false);
    let live_text = Some(app.streaming_text.as_str()).filter(|t| !t.is_empty());
    let live_thinking = Some(app.streaming_thinking.as_str()).filter(|t| !t.is_empty());
    let active = app.is_streaming || entry.live.any_running();
    let live = live_turn_items(&entry.live, live_text, live_thinking, active, app.frame_count, width);
    vec![Rc::new(banner), entry.lines, Rc::new(live), entry.trailing]
}

// â”€â”€ Welcome / startup screen â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

/// Render the two-column orange round-bordered welcome box (matches TS LogoV2).
fn render_welcome_box(frame: &mut Frame, app: &App, area: Rect) {
    // --- Box dimensions ---
    // The box should be at most the full area width, and a fixed height.
    let box_width = area.width;
    let box_height: u16 = WELCOME_BOX_HEIGHT;
    if area.height < box_height || box_width < 30 {
        // Too small: fall back to a single line
        let line = Line::from(vec![
            Span::styled(
                "Claurst ",
                Style::default()
                    .fg(CLAUDE_ORANGE)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("v{}", APP_VERSION),
                Style::default().fg(Color::DarkGray),
            ),
        ]);
        frame.render_widget(Paragraph::new(vec![line]), area);
        return;
    }
    let box_area = Rect {
        x: area.x,
        y: area.y,
        width: box_width,
        height: box_height,
    };

    // Outer border with title "Claurst vX.Y"
    let accent = app.accent_color;
    let outer_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(accent))
        .title(Line::from(vec![
            Span::styled(
                " Claurst ",
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("v{} ", APP_VERSION),
                Style::default().fg(Color::DarkGray),
            ),
        ]));
    frame.render_widget(outer_block, box_area);

    // Inner area (inside the border)
    let inner = Rect {
        x: box_area.x + 1,
        y: box_area.y + 1,
        width: box_area.width.saturating_sub(2),
        height: box_area.height.saturating_sub(2),
    };

    // Split inner into left | divider(1) | right
    // Left width: ~28 chars or half the inner width, whichever is smaller
    let left_w = (inner.width / 2)
        .clamp(22, 32)
        .min(inner.width.saturating_sub(3));
    let right_w = inner.width.saturating_sub(left_w + 1);
    let h_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(left_w),
            Constraint::Length(1),
            Constraint::Length(right_w),
        ])
        .split(inner);

    // Store the right column area for error modal positioning
    app.footer_right_column_area.set(h_chunks[2]);

    // Draw vertical divider in accent color
    let divider_lines: Vec<Line> = (0..inner.height)
        .map(|_| Line::from(Span::styled("\u{2502}", Style::default().fg(accent))))
        .collect();
    frame.render_widget(Paragraph::new(divider_lines), h_chunks[1]);

    // --- Left column ---
    let username = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|u| !u.is_empty());
    let welcome_msg = if let Some(ref name) = username {
        format!("Welcome back {}!", name)
    } else {
        "Welcome back!".to_string()
    };
    let rustle = rustle_lines(&app.rustle_current_pose);
    let mut left_lines: Vec<Line> = Vec::new();
    left_lines.push(Line::from(Span::styled(
        welcome_msg,
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD),
    )));
    left_lines.push(Line::from(""));
    // Center mascot in left column
    let mascot_indent = left_w.saturating_sub(11) / 2;
    let pad = " ".repeat(mascot_indent as usize);
    for cl in &rustle {
        let mut spans = vec![Span::raw(pad.clone())];
        spans.extend(cl.spans.iter().cloned());
        left_lines.push(Line::from(spans));
    }
    frame.render_widget(
        Paragraph::new(left_lines).wrap(Wrap { trim: false }),
        h_chunks[0],
    );

    // --- Right column ---
    let tip_text = claurst_core::tips::select_tip(0)
        .map(|t| t.content.to_string())
        .unwrap_or_else(|| "Edit AGENTS.md to add instructions for Claurst".to_string());

    let mut right_lines: Vec<Line> = Vec::new();
    right_lines.push(Line::from(Span::styled(
        "Tips for getting started",
        Style::default().fg(accent).add_modifier(Modifier::BOLD),
    )));
    // Word-wrap the tip text into the right column width
    let right_w_usize = right_w.saturating_sub(1) as usize;
    for chunk in tip_text
        .chars()
        .collect::<Vec<_>>()
        .chunks(right_w_usize.max(1))
    {
        right_lines.push(Line::from(chunk.iter().collect::<String>()));
    }
    right_lines.push(Line::from(""));
    right_lines.push(Line::from(Span::styled(
        "Recent activity",
        Style::default().fg(accent).add_modifier(Modifier::BOLD),
    )));
    right_lines.extend(recent_activity_lines(&app.recent_sessions, right_w_usize));

    frame.render_widget(
        Paragraph::new(right_lines).wrap(Wrap { trim: false }),
        h_chunks[2],
    );
}

/// Build the compact welcome banner shown at the very top of the transcript.
///
/// Unlike the full two-column welcome box (which is a whole welcome *screen*
/// rendered only while the transcript is empty), this banner is prepended to the
/// message list as ordinary scrollable content, so it scrolls away with the
/// conversation instead of occupying a permanent fixed header (issue #310). It
/// carries the greeting the box led with plus a getting-started hint and any
/// startup notices, in just a few rows.
///
/// Deliberately free of disk/IO or per-frame state (no `select_tip`, which reads
/// the tip history from disk) so it is cheap to rebuild every streaming frame and
/// byte-identical between the full and cached-prefix render paths.
fn welcome_banner_lines(app: &App, width: u16) -> Vec<Line<'static>> {
    let accent = app.accent_color;

    let username = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|u| !u.is_empty());
    let greeting = match username {
        Some(ref name) => format!("Welcome back, {}!", name),
        None => "Welcome to Claurst".to_string(),
    };

    // Too narrow for a bordered box: fall back to a single title line + notices.
    if width < 24 {
        let mut lines = vec![Line::from(vec![
            Span::styled(
                "Claurst ",
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("v{}", APP_VERSION),
                Style::default().fg(Color::DarkGray),
            ),
        ])];
        lines.extend(startup_notice_lines(app, width));
        lines.push(Line::from(""));
        return lines;
    }

    let box_w = width as usize;
    let inner_w = box_w.saturating_sub(4); // "│ " + content + " │"

    // Top border with an embedded title: ╭─ Claurst vX.Y ─…─╮
    // Span widths: "╭─"=2, " Claurst "=9, "v{ver} "=ver+2, dashes=fill, "╮"=1.
    let used = 2 + 9 + (APP_VERSION.len() + 2) + 1;
    let fill = box_w.saturating_sub(used);
    let top = Line::from(vec![
        Span::styled("\u{256d}\u{2500}", Style::default().fg(accent)),
        Span::styled(
            " Claurst ",
            Style::default().fg(accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!("v{} ", APP_VERSION),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            format!("{}\u{256e}", "\u{2500}".repeat(fill)),
            Style::default().fg(accent),
        ),
    ]);

    let content_row = |text: String, style: Style| -> Line<'static> {
        let text = truncate_end(&text, inner_w);
        let pad = inner_w.saturating_sub(UnicodeWidthStr::width(text.as_str()));
        Line::from(vec![
            Span::styled("\u{2502} ", Style::default().fg(accent)),
            Span::styled(text, style),
            Span::raw(" ".repeat(pad)),
            Span::styled(" \u{2502}", Style::default().fg(accent)),
        ])
    };

    let bottom = Line::from(Span::styled(
        format!(
            "\u{2570}{}\u{256f}",
            "\u{2500}".repeat(box_w.saturating_sub(2))
        ),
        Style::default().fg(accent),
    ));

    let mut lines = vec![
        top,
        content_row(
            greeting,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        content_row(
            "/help for commands  \u{00b7}  ? for shortcuts".to_string(),
            Style::default().fg(Color::Gray),
        ),
        bottom,
    ];
    lines.extend(startup_notice_lines(app, width));
    lines.push(Line::from(""));
    lines
}

// â”€â”€ Per-message rendering â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

/// Build a tool_use_id → tool_name lookup from all messages in the transcript.
/// This allows ToolResult blocks to dispatch to tool-specific renderers.
fn build_tool_names(
    messages: &[claurst_core::types::Message],
) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for msg in messages {
        for block in msg.content_blocks() {
            if let claurst_core::types::ContentBlock::ToolUse { id, name, .. } = block {
                map.insert(id.clone(), name.clone());
            }
        }
    }
    map
}

// â”€â”€ System annotation (compact boundary, info notices) â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

fn render_system_annotation_lines(
    lines: &mut Vec<Line<'static>>,
    ann: &SystemAnnotation,
    width: usize,
) {
    // Compact boundary: show âœ» prefix with dimmed text
    if ann.style == SystemMessageStyle::Compact {
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {} ", figures::TEARDROP_ASTERISK),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                ann.text.clone(),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::DIM),
            ),
        ]));
        lines.push(Line::from(""));
        return;
    }

    let (text_color, border_color) = match ann.style {
        SystemMessageStyle::Info => (Color::DarkGray, Color::DarkGray),
        SystemMessageStyle::Warning => (Color::Yellow, Color::Yellow),
        SystemMessageStyle::Compact => unreachable!(),
    };

    // Centred, padded rule: "â”€â”€â”€ text â”€â”€â”€"
    let text = ann.text.as_str();
    let inner_width = width.saturating_sub(4);
    let text_len = text.len();
    let dashes = inner_width.saturating_sub(text_len + 2);
    let left = dashes / 2;
    let right = dashes - left;

    lines.push(Line::from(vec![
        Span::styled(
            format!("  {}", "\u{2500}".repeat(left)),
            Style::default().fg(border_color),
        ),
        Span::styled(
            format!("\u{2500} {} \u{2500}", text),
            Style::default().fg(text_color).add_modifier(Modifier::DIM),
        ),
        Span::styled("\u{2500}".repeat(right), Style::default().fg(border_color)),
    ]));
    lines.push(Line::from(""));
}

// â”€â”€ Tool use block â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€â”€

/// Per-tool marker shown at the head of a tool block (the marker conveys the
/// tool, the line then shows the primary argument). Falls back to the generic
/// `~` for unmapped tools.
///
/// These are deliberately ASCII: many terminals render "pretty" Unicode glyphs
/// (arrows, ✱, ☰, …) two cells wide while ratatui's layout counts them as one,
/// which both breaks header alignment and desyncs the scroll redraw. ASCII is
/// guaranteed one cell everywhere, and the shell-flavoured choices read well in
/// context (`<` read, `>` write, `*` glob, `/` grep).
fn tool_icon(normalized: &str) -> &'static str {
    match normalized {
        "bash" | "powershell" => "$",
        "read" => "<",
        "write" | "apply_patch" | "edit" => ">",
        "glob" | "list" => "*",
        "grep" | "codesearch" => "/",
        "webfetch" => "@",
        "websearch" => "?",
        "todowrite" | "todo_write" | "todo" => ":",
        "task" | "agent" => "+",
        _ => "~",
    }
}

/// Replace a leading home-directory prefix with `~` for compact display
/// (mirrors pi's `shortenPath`). Works on Windows too via `dirs::home_dir`.
fn shorten_home_path(s: &str) -> String {
    if let Some(home) = dirs::home_dir() {
        let home = home.to_string_lossy();
        let home = home.trim_end_matches(['/', '\\']);
        if !home.is_empty() && s.starts_with(home) {
            let rest = &s[home.len()..];
            return format!("~{}", rest);
        }
    }
    s.to_string()
}

/// Running-state verb shown (with shimmer) while a tool is in flight.
fn tool_running_label(normalized: &str, fallback: &str) -> String {
    match normalized {
        "bash" | "powershell" => "Running command",
        "read" => "Reading file",
        "write" | "apply_patch" => "Writing file",
        "edit" => "Editing file",
        "glob" | "list" => "Listing files",
        "grep" | "codesearch" => "Searching code",
        "webfetch" => "Fetching page",
        "websearch" => "Searching web",
        "todowrite" | "todo_write" | "todo" => "Updating todos",
        _ => fallback,
    }
    .to_string()
}

fn render_tool_block_lines(
    lines: &mut Vec<Line<'static>>,
    block: &crate::app::ToolUseBlock,
    frame_count: u64,
) {
    let input_val: serde_json::Value =
        serde_json::from_str(&block.input_json).unwrap_or(serde_json::Value::Null);
    let normalized = block.name.to_ascii_lowercase();
    let running = block.status == ToolStatus::Running;
    let accent = if block.status == ToolStatus::Error {
        Color::Rgb(255, 140, 0)
    } else {
        CLAUDE_ORANGE
    };
    let icon = tool_icon(&normalized);

    // TodoWrite renders as a real checklist rather than a generic tool block.
    if matches!(normalized.as_str(), "todowrite" | "todo_write" | "todo")
        && render_todo_block(lines, &input_val, icon, accent, running, frame_count)
    {
        return;
    }

    // Primary argument shown on the header line (icon + arg), opencode-style.
    let mut summary = crate::messages::extract_tool_summary(&block.name, &input_val);
    let running_label = if normalized == "task" || normalized == "agent" {
        if let Some(description) = input_val
            .get("description")
            .and_then(|value| value.as_str())
        {
            summary = description.to_string();
        }
        crate::messages::subagent_title(&input_val)
    } else {
        tool_running_label(&normalized, &block.name)
    };

    // Shorten home paths in path-bearing summaries.
    if matches!(
        normalized.as_str(),
        "read" | "edit" | "write" | "apply_patch" | "glob" | "list"
    ) {
        summary = shorten_home_path(&summary);
    }

    let mut header_spans = vec![Span::styled(
        format!("   {} ", icon),
        Style::default().fg(accent),
    )];
    if running {
        header_spans.extend(shimmer_spans(&running_label, frame_count));
    } else {
        // Show the primary argument; fall back to the tool name when there is none.
        let primary = if summary.is_empty() {
            block.name.clone()
        } else {
            summary
        };
        header_spans.push(Span::styled(
            primary,
            Style::default()
                .fg(if block.status == ToolStatus::Error {
                    accent
                } else {
                    Color::White
                })
                .add_modifier(Modifier::BOLD),
        ));
    }
    lines.push(Line::from(header_spans));

    // Output preview (done/error state) — home paths shortened, dimmed.
    if let Some(ref preview) = block.output_preview {
        let preview_style = match block.status {
            ToolStatus::Error => Style::default().fg(Color::Rgb(255, 140, 0)),
            _ => Style::default().fg(Color::DarkGray),
        };
        for line_text in preview.lines() {
            if line_text.starts_with('\u{2026}') {
                lines.push(Line::from(vec![
                    Span::raw("     "),
                    Span::styled(
                        line_text.to_string(),
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::DIM),
                    ),
                ]));
            } else {
                lines.push(Line::from(vec![
                    Span::raw("     "),
                    Span::styled(shorten_home_path(line_text), preview_style),
                ]));
            }
        }
    }
}

/// Render a TodoWrite call as a checklist. Returns `false` (so the caller can
/// fall back to the generic block) when the input carries no `todos` array.
fn render_todo_block(
    lines: &mut Vec<Line<'static>>,
    input_val: &serde_json::Value,
    icon: &str,
    accent: Color,
    running: bool,
    frame_count: u64,
) -> bool {
    let Some(todos) = input_val.get("todos").and_then(|v| v.as_array()) else {
        return false;
    };
    if todos.is_empty() {
        return false;
    }

    fn status_of(t: &serde_json::Value) -> &str {
        t.get("status")
            .and_then(|s| s.as_str())
            .unwrap_or("pending")
    }
    let done = todos.iter().filter(|t| status_of(t) == "completed").count();
    let total = todos.len();

    // Header: ☰ Todos   <done>/<total>
    let mut header = vec![Span::styled(
        format!("   {} ", icon),
        Style::default().fg(accent),
    )];
    if running {
        header.extend(shimmer_spans("Updating todos", frame_count));
    } else {
        header.push(Span::styled(
            "Todos".to_string(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ));
        header.push(Span::styled(
            format!("  {}/{} done", done, total),
            Style::default().fg(Color::DarkGray),
        ));
    }
    lines.push(Line::from(header));

    // Checklist items: ✓ done (green/dim) · • in-progress (orange) · ○ pending.
    const MAX_ITEMS: usize = 12;
    for t in todos.iter().take(MAX_ITEMS) {
        let content = t
            .get("content")
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .trim();
        if content.is_empty() {
            continue;
        }
        // ASCII checkboxes (markdown-style) so alignment holds on every
        // terminal: [x] done, [>] in-progress, [ ] pending.
        let (glyph, glyph_color, text_style) = match status_of(t) {
            "completed" => (
                "[x]",
                Color::Rgb(120, 200, 120),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::DIM),
            ),
            "in_progress" => (
                "[>]",
                accent,
                Style::default().fg(accent).add_modifier(Modifier::BOLD),
            ),
            _ => (
                "[ ]",
                Color::Rgb(150, 150, 150),
                Style::default().fg(Color::Rgb(170, 170, 170)),
            ),
        };
        lines.push(Line::from(vec![
            Span::styled(format!("     {} ", glyph), Style::default().fg(glyph_color)),
            Span::styled(content.to_string(), text_style),
        ]));
    }
    if total > MAX_ITEMS {
        lines.push(Line::from(vec![
            Span::raw("     "),
            Span::styled(
                format!("... {} more", total - MAX_ITEMS),
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::DIM),
            ),
        ]));
    }
    true
}

// -----------------------------------------------------------------------
// Queued-prompt dock (#444)
// -----------------------------------------------------------------------

/// Rows of the dock above the prompt: undelivered steers and Tab-queued
/// prompts (first line of each), then the key hint. Empty when nothing waits.
fn queued_dock_lines(app: &App) -> Vec<Line<'static>> {
    const MAX_ITEMS: usize = 4;
    let dim = Style::default().fg(Color::DarkGray);
    let mut lines = Vec::new();
    let mut total = 0usize;
    for (kind, text) in app.pending_prompts() {
        total += 1;
        if total > MAX_ITEMS {
            continue;
        }
        let (label, color) = match kind {
            crate::app::PendingKind::Steer => ("steer ", Color::Cyan),
            crate::app::PendingKind::Queued => ("queued", Color::Yellow),
        };
        let mut shown = text.lines().next().unwrap_or_default().to_string();
        if text.lines().nth(1).is_some() {
            shown.push_str(" \u{2026}");
        }
        lines.push(Line::from(vec![
            Span::styled(format!("  \u{21b3} {label} "), Style::default().fg(color)),
            Span::raw(shown),
        ]));
    }
    if total == 0 {
        return lines;
    }
    if total > MAX_ITEMS {
        lines.push(Line::from(Span::styled(
            format!("    +{} more", total - MAX_ITEMS),
            dim,
        )));
    }
    lines.push(Line::from(Span::styled(
        "    enter steers \u{00b7} tab queues \u{00b7} alt+up edits \u{00b7} alt+x removes",
        dim,
    )));
    lines
}

// -----------------------------------------------------------------------
// Input pane
// -----------------------------------------------------------------------

fn render_input(frame: &mut Frame, app: &App, area: Rect, focused: bool) {
    // Split: 1-row model/mode status line + remaining rows for the prompt input.
    let (status_area, input_area) = if area.height > 2 {
        let splits = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Min(1)])
            .split(area);
        (Some(splits[0]), splits[1])
    } else {
        // Not enough room for the extra line — skip the status row.
        (None, area)
    };

    // Render model + agent mode status line above the prompt.
    if let Some(status_area) = status_area {
        let agent_mode = match app.agent_mode.as_deref() {
            Some(m) => m,
            None if app.plan_mode => "plan",
            _ => "build",
        };

        let pink = app.accent_color;
        let dim = Color::Rgb(110, 110, 124);
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Min(1),
                // No right-hand hint in an agent's view: its title line
                // carries the keys.
                Constraint::Length(if app.agent_view.is_some() {
                    0
                } else {
                    status_area.width.min(50)
                }),
            ])
            .split(status_area);

        let left_line = if let Some(view) = app.agent_view.as_ref() {
            // The prompt addresses the viewed agent: "to: <agent name>".
            let status = app
                .agents_panel
                .registry()
                .get_known(&view.agent_id)
                .map(|e| e.status.label().to_string())
                .unwrap_or_else(|| "not listed".to_string());
            Line::from(vec![
                Span::styled(
                    format!(" to: {} ", crate::agents_panel::one_line(&view.name)),
                    Style::default()
                        .fg(Color::Black)
                        .bg(pink)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!(" {status}"), Style::default().fg(dim)),
                Span::styled(
                    " \u{00b7} enter sends \u{00b7} ctrl+enter or /now sends now \u{00b7} esc interrupts / back",
                    Style::default().fg(dim),
                ),
            ])
        } else if app.has_credentials {
            let (provider, model_short) =
                if let Some((provider, model)) = app.model_name.split_once('/') {
                    (provider.to_string(), model.to_string())
                } else {
                    ("local".to_string(), app.model_name.clone())
                };
            let mut spans = vec![
                Span::styled(
                    format!(" {} ", agent_mode.to_uppercase()),
                    Style::default()
                        .fg(Color::Black)
                        .bg(pink)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(
                    model_short,
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
            ];
            spans.push(Span::styled(
                format!(" · {}", provider),
                Style::default().fg(dim),
            ));
            if let Some(ref badge) = app.agent_type_badge {
                spans.push(Span::styled(
                    format!(" · {}", badge),
                    Style::default().fg(dim),
                ));
            }
            Line::from(spans)
        } else {
            Line::from(vec![
                Span::styled(
                    " /connect ",
                    Style::default()
                        .fg(Color::Black)
                        .bg(pink)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" connect a provider", Style::default().fg(dim)),
            ])
        };

        // `?` opens the shortcuts overlay which already lists Ctrl+A / Ctrl+K
        // and friends — surfacing them again here is redundant clutter. It is
        // also suppressed once the prompt has text, so the hint doesn't compete
        // with what the user is typing (matches the footer contract).
        let right_hint = if app.agent_view.is_some() {
            Line::from(Vec::<Span>::new())
        } else if app.has_credentials && app.prompt_input.text.is_empty() {
            Line::from(vec![Span::styled("? shortcuts", Style::default().fg(dim))])
        } else if app.prompt_input.has_expandable_paste_ref() {
            // A [Pasted text #N ...] placeholder is in the buffer — tell the
            // user how to view the full pasted body before submitting.
            Line::from(vec![Span::styled(
                "click to view paste · alt+e expands",
                Style::default().fg(dim),
            )])
        } else {
            Line::from(Vec::<Span>::new())
        };

        let left_padded = Rect {
            x: chunks[0].x + 1,
            y: chunks[0].y,
            width: chunks[0].width.saturating_sub(1),
            height: chunks[0].height,
        };
        let right_padded = Rect {
            x: chunks[1].x,
            y: chunks[1].y,
            width: chunks[1].width.saturating_sub(1),
            height: chunks[1].height,
        };
        frame.render_widget(Paragraph::new(vec![left_line]), left_padded);
        frame.render_widget(
            Paragraph::new(vec![right_hint]).alignment(Alignment::Right),
            right_padded,
        );
    }

    render_prompt_input(
        &app.prompt_input,
        input_area,
        frame.buffer_mut(),
        focused,
        // In an agent's view the prompt addresses that agent, whatever the
        // main session is doing.
        if app.is_streaming && app.agent_view.is_none() {
            InputMode::Readonly
        } else if app.plan_mode {
            InputMode::Plan
        } else {
            InputMode::Default
        },
        app.accent_color,
        app.settings_screen.cursor_blink_enabled,
    );
}

fn should_render_status_row(app: &App) -> bool {
    let interesting_stream_status = app
        .status_message
        .as_deref()
        .map(|status| {
            let trimmed = status.trim();
            !trimmed.is_empty()
                && !trimmed.eq_ignore_ascii_case(STATUS_THINKING)
                && !trimmed.eq_ignore_ascii_case(STATUS_THINKING_ELLIPSIS)
        })
        .unwrap_or(false);

    // Note: a completed turn's "Worked for Xs" summary (`last_turn_elapsed`) is
    // intentionally NOT a reason to keep the status row on — it stays set until
    // the next submit, so gating on it pinned the idle spinner glyph on screen
    // permanently after the first turn. The row now shows only while actually
    // active (voice, streaming, or an idle status message).
    app.voice_recording
        || (!app.is_streaming && app.status_message.is_some())
        || (app.is_streaming && interesting_stream_status)
}

fn render_status_row(frame: &mut Frame, app: &App, area: Rect) {
    if area.height == 0 {
        return;
    }

    let spans = if app.voice_recording {
        vec![Span::styled(
            format!(
                "{} Recording... press Alt+V to transcribe",
                figures::black_circle()
            ),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )]
    } else if app.is_streaming {
        // Pick a label: use the status message if it has real content,
        // otherwise show a default "Thinking" shimmer so the user always
        // sees that the model is working.
        let raw_label = app
            .status_message
            .as_deref()
            .filter(|s| {
                let t = s.trim();
                !t.is_empty()
                    && !t.eq_ignore_ascii_case(STATUS_THINKING)
                    && !t.eq_ignore_ascii_case(STATUS_THINKING_ELLIPSIS)
            })
            .or(app.spinner_verb.as_deref())
            .unwrap_or("Thinking");

        let mut s = vec![Span::styled(
            spinner_char(app.frame_count).to_string(),
            Style::default()
                .fg(spinner_color(app))
                .add_modifier(Modifier::BOLD),
        )];
        let label = format!("{}…", raw_label.trim_end_matches('…'));

        s.push(Span::raw(" "));
        s.extend(shimmer_spans(&label, app.frame_count));
        s
    } else if let (Some(verb), Some(elapsed)) =
        (app.last_turn_verb, app.last_turn_elapsed.as_deref())
    {
        // "✽ Worked for 2m 5s" — mirrors TS TeammateSpinnerLine idle state
        vec![Span::styled(
            format!("{} {} for {}", figures::TEARDROP_ASTERISK, verb, elapsed),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::DIM),
        )]
    } else if let Some(status) = app.status_message.as_deref() {
        vec![Span::styled(
            status.to_string(),
            Style::default().fg(Color::DarkGray),
        )]
    } else {
        Vec::new()
    };

    if spans.is_empty() {
        return;
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans)).wrap(ratatui::widgets::Wrap { trim: false }),
        area,
    );
}

/// Build spans for a text string with a right-to-left glimmer sweep, matching
/// the TS `GlimmerMessage` behaviour (glimmerSpeed=200ms, 3-char shimmer window).
///
/// At ~50ms per frame a 4-frame step ≈ 200ms, giving the same cadence as TS.
fn shimmer_spans(text: &str, frame_count: u64) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    if len == 0 {
        return Vec::new();
    }

    // Cycle length = text_len + 20 (10 off-screen on each side)
    let cycle_len = len + 20;
    // One step every 4 frames (~200ms at 50ms/frame)
    let cycle_pos = (frame_count as usize / 4) % cycle_len;
    // Glimmer sweeps right→left: starts at len+10 (off right), ends at -10 (off left)
    let glimmer_center = (len + 10).saturating_sub(cycle_pos) as isize;

    let base = Style::default().fg(Color::DarkGray);
    let bright = Style::default().fg(Color::White);

    // Accumulate runs of same style to minimise span count
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_bright = false;

    for (i, &ch) in chars.iter().enumerate() {
        let is_bright = (i as isize - glimmer_center).abs() <= 1
            && glimmer_center >= 0
            && glimmer_center < len as isize;

        if is_bright != run_bright && !run.is_empty() {
            spans.push(Span::styled(
                run.clone(),
                if run_bright { bright } else { base },
            ));
            run.clear();
        }
        run_bright = is_bright;
        run.push(ch);
    }
    if !run.is_empty() {
        spans.push(Span::styled(run, if run_bright { bright } else { base }));
    }
    spans
}
// Keybinding hints footer
// -----------------------------------------------------------------------

/// Single footer line matching the TS contract more closely:
/// - `? for shortcuts` is suppressed once the prompt becomes non-empty
/// - the right side shows comprehensive status info and notifications
fn render_footer(frame: &mut Frame, app: &App, area: Rect) {
    if area.height == 0 {
        return;
    }

    // Use only the first line of the footer area, leaving bottom padding
    let footer_area = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: 1,
    };

    // Left side: ordered pills — voice > PR badge > background task > vim > hint
    let left_spans: Vec<Span> = if app.voice_recording {
        vec![Span::styled(
            format!(" {} REC — speak now", figures::black_circle()),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )]
    } else {
        let mut spans: Vec<Span> = Vec::new();

        // Retry pill (#439): a model request is being retried.
        if let Some((attempt, max)) = app.retry_status {
            spans.push(Span::styled(
                format!("\u{27f3} Reconnecting {}/{}", attempt, max),
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            ));
        }

        // Output rate of the streaming request (#444).
        if let Some(rate) = app.stream_tokens_per_sec() {
            if !spans.is_empty() {
                spans.push(Span::raw("  "));
            }
            spans.push(Span::styled(
                format!("~{rate:.0} tok/s"),
                Style::default().fg(Color::DarkGray),
            ));
        }

        // Agent type badge (shown when running as subagent / coordinator)
        if let Some(ref badge) = app.agent_type_badge {
            if !spans.is_empty() {
                spans.push(Span::raw("  "));
            }
            spans.push(Span::styled(
                format!("\u{2699} {}", badge),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        // PR badge — shows "PR #<n>" in cyan, with optional state in brackets.
        // State color: approved=green, changes_requested=red,
        //              review_required=yellow, else=gray.
        if let Some(pr_num) = app.pr_number {
            if !spans.is_empty() {
                spans.push(Span::raw("  "));
            }
            let pr_label = match &app.pr_state {
                Some(state) => format!("PR #{} [{}]", pr_num, state),
                None => format!("PR #{}", pr_num),
            };
            // Colors mirror TS PrBadge getPrStatusColor + TS ink color names:
            //   approved → Green, changes_requested → Red (error),
            //   pending / review_required → Yellow (warning), merged → Magenta.
            let pr_color = match app.pr_state.as_deref() {
                Some("approved") => Color::Green,
                Some("changes_requested") => Color::Red,
                Some("merged") => Color::Magenta,
                Some("pending") | Some("review_required") => Color::Yellow,
                Some(_) => Color::Gray,
                None => Color::Cyan,
            };
            spans.push(Span::styled(
                pr_label,
                Style::default().fg(pr_color).add_modifier(Modifier::BOLD),
            ));
        }

        // Background task status pill — shows "⟳ N tasks" when count > 0.
        // Falls back to background_task_status pre-formatted string if set.
        if app.background_task_count > 0 {
            if !spans.is_empty() {
                spans.push(Span::raw("  "));
            }
            let label = if app.background_task_count == 1 {
                "\u{27f3} 1 task".to_string()
            } else {
                format!("\u{27f3} {} tasks", app.background_task_count)
            };
            spans.push(Span::styled(label, Style::default().fg(Color::Yellow)));
        } else if let Some(ref task_status) = app.background_task_status {
            if !spans.is_empty() {
                spans.push(Span::raw("  "));
            }
            spans.push(Span::styled(
                format!("\u{27f3} {}", task_status),
                Style::default().fg(Color::Yellow),
            ));
        }

        // Vim mode indicator — shown for all modes using neovim "-- MODE --" convention.
        // INSERT is dim (common, low-noise); other modes use bright colour.
        if app.prompt_input.vim_enabled {
            if !spans.is_empty() {
                spans.push(Span::raw("  "));
            }
            let (label, style) = match app.prompt_input.vim_mode {
                VimMode::Insert => ("-- INSERT --", Style::default().fg(Color::DarkGray)),
                VimMode::Normal => (
                    "-- NORMAL --",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                VimMode::Visual => (
                    "-- VISUAL --",
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                ),
                VimMode::VisualLine => (
                    "-- VISUAL LINE --",
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                ),
                VimMode::VisualBlock => (
                    "-- VISUAL BLOCK --",
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                ),
                VimMode::Command => (
                    "-- COMMAND --",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                VimMode::Search => (
                    "-- SEARCH --",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
            };
            spans.push(Span::styled(label, style));
        }

        // Bash prefix indicator — shown when prompt starts with '!'
        if app.prompt_input.text.starts_with('!') {
            if !spans.is_empty() {
                spans.push(Span::raw("  "));
            }
            spans.push(Span::styled(
                "[BASH]",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        // Permission mode badge (left side, mirrors TS bottom-left indicator).
        // Default mode is silent; non-default modes show a badge.
        {
            use claurst_core::config::PermissionMode;
            match &app.config.permission_mode {
                PermissionMode::BypassPermissions => {
                    if !spans.is_empty() {
                        spans.push(Span::raw("  "));
                    }
                    spans.push(Span::styled(
                        "\u{23f5}\u{23f5} bypass",
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                    ));
                }
                PermissionMode::AcceptEdits => {
                    if !spans.is_empty() {
                        spans.push(Span::raw("  "));
                    }
                    spans.push(Span::styled(
                        "accept-edits",
                        Style::default().fg(Color::Yellow),
                    ));
                }
                PermissionMode::Plan => {
                    if !spans.is_empty() {
                        spans.push(Span::raw("  "));
                    }
                    spans.push(Span::styled("plan", Style::default().fg(Color::Blue)));
                }
                PermissionMode::Default => {}
            }
        }

        // During streaming show "esc to interrupt". The "? shortcuts" hint is
        // rendered in the top-right status bar (see render_prompt area), so do
        // not duplicate it here (issue #149 follow-up).
        if spans.is_empty() && app.is_streaming {
            spans.push(Span::styled(
                "esc interrupt",
                Style::default().fg(Color::DarkGray),
            ));
            // A foreground agent or command can be moved to the background;
            // /bg works where the terminal keeps Ctrl+B (a browser).
            if claurst_core::foreground_jobs::global_foreground_jobs().is_busy() {
                spans.push(Span::styled(
                    " \u{00b7} ctrl+b or /bg background",
                    Style::default().fg(Color::DarkGray),
                ));
            }
        }

        // A successful agent just left the agent panel: point at /tasks.
        if app.agents_panel.tasks_hint_visible(chrono::Utc::now()) {
            if !spans.is_empty() {
                spans.push(Span::raw("  "));
            }
            spans.push(Span::styled(
                crate::agents_panel::TASKS_HINT,
                Style::default().fg(Color::DarkGray),
            ));
        }

        // OS sandbox badge (#470): shown while Bash commands run sandboxed.
        if let Some(label) = claurst_core::sandbox::status_label(&app.config.sandbox) {
            if !spans.is_empty() {
                spans.push(Span::raw("  "));
            }
            spans.push(Span::styled(label, Style::default().fg(Color::DarkGray)));
        }

        spans
    };

    // Right side: status metrics and lightweight badges.
    let right_spans: Vec<Span> = {
        let mut parts: Vec<Span> = Vec::new();

        // 1. Context window usage — show "N% until auto-compact" mirroring TS TokenWarning.
        //    When an update is available and context is below 85%, show the update notification
        //    instead to keep the status bar uncluttered.
        if app.context_window_size > 0 {
            let used_pct =
                (app.context_used_tokens as f64 / app.context_window_size as f64 * 100.0) as u64;
            let left_pct = 100u64.saturating_sub(used_pct);

            if !parts.is_empty() {
                parts.push(Span::raw("  "));
            }

            if used_pct >= 85 {
                // High usage — always show context window info regardless of update status.
                if used_pct >= 95 {
                    parts.push(Span::styled(
                        format!("{}% context used — /compact now", used_pct),
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                    ));
                } else {
                    parts.push(Span::styled(
                        format!("{}% until auto-compact", left_pct),
                        Style::default().fg(Color::Yellow),
                    ));
                }
            } else if let Some(ref version) = app.update_available {
                // Update available and context is fine — show update nudge in bottom-right.
                parts.push(Span::styled(
                    format!("⬆ v{} available  Run: /update", version),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));
            } else if used_pct >= 70 {
                // 70–84%: mild warning.
                parts.push(Span::styled(
                    format!("{}% until auto-compact", left_pct),
                    Style::default().fg(Color::Yellow),
                ));
            } else {
                // Normal: dim display.
                let used_k = app.context_used_tokens / 1000;
                let total_k = app.context_window_size / 1000;
                parts.push(Span::styled(
                    format!("{}k/{}k", used_k, total_k),
                    Style::default().fg(Color::DarkGray),
                ));
            }
        }

        // 2. Prompt-cache tokens for the session (Anthropic reports these as
        //    `cache_read_input_tokens` / `cache_creation_input_tokens`; reads
        //    are already priced at the discounted rate by the cost tracker).
        let cache_read = app.cost_tracker.cache_read_tokens();
        let cache_write = app.cost_tracker.cache_creation_tokens();
        if cache_read > 0 || cache_write > 0 {
            if !parts.is_empty() {
                parts.push(Span::raw("  "));
            }
            parts.push(Span::styled(
                format!(
                    "cache {} read \u{00b7} {} write",
                    claurst_core::format_utils::format_tokens(cache_read),
                    claurst_core::format_utils::format_tokens(cache_write),
                ),
                Style::default().fg(Color::DarkGray),
            ));
        }

        // 3. Cost — mirrors TS formatCost: 4 decimal places for costs < $0.50, else 2.
        // Display cost if it's >= 0.0, so free models show $0.00. Subscription
        // providers (ChatGPT Codex, Claude Pro/Max OAuth) show no dollar
        // figure at all because usage isn't billed per token (issue #499).
        if app.cost_usd >= 0.0 && !app.cost_tracker.is_subscription() {
            if !parts.is_empty() {
                parts.push(Span::raw("  "));
            }
            let cost_str = if app.cost_usd < 0.5 {
                format!("${:.4}", app.cost_usd)
            } else {
                format!("${:.2}", app.cost_usd)
            };
            parts.push(Span::styled(cost_str, Style::default().fg(Color::DarkGray)));
        }

        // 3b. Token budget (feature-gated)
        #[cfg(feature = "token_budget")]
        if let Some(max_tokens) = app.token_budget {
            if !parts.is_empty() {
                parts.push(Span::raw("  "));
            }
            let used = app.token_count as u64;
            let max = max_tokens as u64;
            let pct = if max > 0 {
                (used as f64 / max as f64 * 100.0) as u32
            } else {
                0
            };
            let color = if pct >= 90 {
                Color::Red
            } else if pct >= 75 {
                Color::Yellow
            } else {
                Color::DarkGray
            };
            parts.push(Span::styled(
                format!("Tokens: {}/{} ({}%)", used, max, pct),
                Style::default().fg(color),
            ));
        }

        // Skills + MCP count indicator: render only the non-zero halves so a
        // user with skills but no MCP servers doesn't see "0 mcp".
        if app.skill_count > 0 || app.mcp_server_count > 0 {
            if !parts.is_empty() {
                parts.push(Span::raw("  "));
            }
            let mut label = String::new();
            if app.skill_count > 0 {
                label.push_str(&format!("{} skill{}", app.skill_count, if app.skill_count == 1 { "" } else { "s" }));
            }
            if app.mcp_server_count > 0 {
                if !label.is_empty() {
                    label.push_str(" \u{00b7} ");
                }
                label.push_str(&format!("{} mcp", app.mcp_server_count));
            }
            parts.push(Span::styled(label, Style::default().fg(Color::DarkGray)));
        }

        // 4. Rate limits
        if let Some(pct) = app.rate_limit_5h_pct {
            if pct > 0.0 {
                if !parts.is_empty() {
                    parts.push(Span::raw("  "));
                }
                let color = if pct >= 90.0 {
                    Color::Red
                } else {
                    Color::Yellow
                };
                parts.push(Span::styled(
                    format!("5h:{:.0}%", pct),
                    Style::default().fg(color),
                ));
            }
        }
        if let Some(pct) = app.rate_limit_7day_pct {
            if pct > 0.0 {
                if !parts.is_empty() {
                    parts.push(Span::raw("  "));
                }
                let color = if pct >= 90.0 {
                    Color::Red
                } else {
                    Color::Yellow
                };
                parts.push(Span::styled(
                    format!("7d:{:.0}%", pct),
                    Style::default().fg(color),
                ));
            }
        }

        // 5. Vim mode — displayed on the left side as "-- MODE --"; nothing extra on right.

        // 5b. Goal badge — shown when a goal is active for this session.
        if let Some(ref badge) = app.active_goal_badge {
            if !parts.is_empty() {
                parts.push(Span::raw("  "));
            }
            parts.push(Span::styled(
                format!("[goal: {}]", badge),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        // 6. Agent type badge
        if let Some(ref badge) = app.agent_type_badge {
            if !parts.is_empty() {
                parts.push(Span::raw("  "));
            }
            parts.push(Span::styled(
                format!("[{}]", badge),
                Style::default().fg(CLAURST_ACCENT),
            ));
        }

        // 7. Worktree branch
        if let Some(ref branch) = app.worktree_branch {
            if !parts.is_empty() {
                parts.push(Span::raw("  "));
            }
            parts.push(Span::styled(
                format!("[{}]", branch),
                Style::default().fg(Color::Green),
            ));
        }

        // Git branch (if settings enabled)
        if app.settings_screen.show_git_branch {
            if let Some(ref branch) = app.git_branch {
                if !parts.is_empty() {
                    parts.push(Span::raw("  "));
                }
                parts.push(Span::styled(
                    format!("⎇ {}", branch),
                    Style::default().fg(Color::Cyan),
                ));
            }
        }

        // Current directory (if settings enabled)
        if app.settings_screen.show_cwd {
            if let Some(ref dir) = app.current_dir {
                if !parts.is_empty() {
                    parts.push(Span::raw("  "));
                }
                // Use dirs::home_dir() so this works on Windows (where $HOME
                // is unset and the home is $USERPROFILE). Guard against an
                // empty home string: `str::replace("", "~")` inserts "~"
                // between every character, producing the infamous
                // `~X~:~\~B~i~g~g~e~r~…` output.
                let home = dirs::home_dir()
                    .and_then(|p| p.to_str().map(|s| s.to_string()))
                    .filter(|s| !s.is_empty());
                let display_dir = match home {
                    Some(h) if dir.starts_with(&h) => dir.replacen(&h, "~", 1),
                    _ => dir.clone(),
                };
                parts.push(Span::styled(
                    display_dir,
                    Style::default().fg(Color::DarkGray),
                ));
            }
        }

        // Output style indicator (only when non-default)
        if app.output_style != "auto" {
            if !parts.is_empty() {
                parts.push(Span::raw("  "));
            }
            parts.push(Span::styled(
                format!("[{}]", app.output_style),
                Style::default().fg(Color::DarkGray),
            ));
        }

        // 8. Bridge badge
        if let Some(badge) = app.bridge_state.status_badge(app.frame_count) {
            if !parts.is_empty() {
                parts.push(Span::raw("  "));
            }
            parts.push(badge);
        } else if app.pending_mcp_reconnect {
            if !parts.is_empty() {
                parts.push(Span::raw("  "));
            }
            parts.push(Span::styled(
                "MCP reconnecting",
                Style::default().fg(Color::Yellow),
            ));
        } else if let Some(manager) = app.mcp_manager.as_ref() {
            // Servers connect in the background: show progress, then failures.
            let summary = manager.status_summary();
            if summary.connecting > 0 {
                if !parts.is_empty() {
                    parts.push(Span::raw("  "));
                }
                parts.push(Span::styled(
                    format!("MCP connecting ({})", summary.connecting),
                    Style::default().fg(Color::Yellow),
                ));
            } else if summary.failed > 0 {
                if !parts.is_empty() {
                    parts.push(Span::raw("  "));
                }
                parts.push(Span::styled(
                    format!("MCP {} failed", summary.failed),
                    Style::default().fg(Color::Red),
                ));
            }
        }

        parts
    };

    // Gap fill
    let left_len: usize = left_spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    let right_len: usize = right_spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum();
    let gap = (footer_area.width.saturating_sub(2) as usize).saturating_sub(left_len + right_len);

    let mut spans = left_spans;
    spans.push(Span::raw(" ".repeat(gap)));
    spans.extend(right_spans);

    // Add padding: 1 char on each side
    let padded_area = Rect {
        x: footer_area.x + 1,
        y: footer_area.y,
        width: footer_area.width.saturating_sub(2),
        height: footer_area.height,
    };
    frame.render_widget(Paragraph::new(vec![Line::from(spans)]), padded_area);
}

/// Strip ANSI escape sequences, C0 controls (except \n) and C1 controls from
/// text, turning tabs into spaces, returning clean plain text.
pub(crate) fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    while i < len {
        let c = bytes[i];
        if c == 0x1b {
            // Escape sequence
            i += 1;
            if i >= len {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI: consume until final byte (0x40-0x7E)
                    i += 1;
                    while i < len {
                        let b = bytes[i];
                        i += 1;
                        if b.is_ascii_uppercase() || b.is_ascii_lowercase() || b == b'~' {
                            break;
                        }
                    }
                }
                b']' => {
                    // OSC: consume until BEL (0x07) or ST (\x1b\\)
                    i += 1;
                    while i < len {
                        let b = bytes[i];
                        i += 1;
                        if b == 0x07 {
                            break;
                        }
                        if b == 0x1b && i < len && bytes[i] == b'\\' {
                            i += 1;
                            break;
                        }
                    }
                }
                _ => {
                    // Unknown escape: consume until a letter
                    while i < len {
                        let b = bytes[i];
                        i += 1;
                        if b.is_ascii_uppercase() || b.is_ascii_lowercase() {
                            break;
                        }
                    }
                }
            }
        } else if c.is_ascii_control() && c != b'\n' && c != b'\t' {
            i += 1;
        } else if c == b'\t' {
            // A raw tab would make the terminal jump to the next tab stop.
            out.push(' ');
            i += 1;
        } else {
            // Multi-byte UTF-8: copy the full character, dropping C1 controls
            // (U+0080..U+009F), which terminals may interpret.
            let char_len = utf8_char_len(c);
            let ch = core::str::from_utf8(&bytes[i..i + char_len]).unwrap_or("�");
            out.extend(ch.chars().filter(|ch| !('\u{80}'..='\u{9f}').contains(ch)));
            i += char_len;
        }
    }
    out
}

/// Length of a UTF-8 character in bytes given its leading byte.
fn utf8_char_len(lead: u8) -> usize {
    if lead & 0x80 == 0 {
        1
    } else if lead & 0xE0 == 0xC0 {
        2
    } else if lead & 0xF0 == 0xE0 {
        3
    } else {
        4
    }
}

fn render_status_line_override(frame: &mut Frame, app: &App, area: Rect) {
    if area.height == 0 {
        return;
    }
    let text = app.status_line_override.as_deref().unwrap_or("");
    let padding = app.config.status_line.as_ref().and_then(|s| s.padding).unwrap_or(0);
    let pad = padding.min(area.width.saturating_div(2));
    let content_width = area.width.saturating_sub(pad.saturating_mul(2));
    if content_width == 0 {
        return;
    }
    let padded = Rect {
        x: area.x.saturating_add(pad),
        y: area.y,
        width: content_width,
        height: area.height,
    };
    let style = Style::default().fg(Color::DarkGray);
    let lines: Vec<Line> = text
        .lines()
        .map(|l| Line::from(Span::styled(truncate_end(l, usize::from(content_width)), style)))
        .collect();
    frame.render_widget(Paragraph::new(lines), padded);
}

fn render_prompt_suggestions(frame: &mut Frame, app: &App, area: Rect) {
    let suggestions = &app.prompt_input.suggestions;
    if suggestions.is_empty() || area.height == 0 {
        return;
    }

    let selected = app.prompt_input.suggestion_index.unwrap_or(0);
    let max_visible = area.height as usize;
    let start = selected
        .saturating_sub(max_visible / 2)
        .min(suggestions.len().saturating_sub(max_visible));
    let end = (start + max_visible).min(suggestions.len());
    let label_width = area.width.saturating_div(3).max(12) as usize;

    for (row, suggestion) in suggestions[start..end].iter().enumerate() {
        let is_selected = start + row == selected;
        let accent_style = if is_selected {
            Style::default()
                .fg(CLAUDE_ORANGE)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let label_style = if is_selected {
            Style::default()
                .fg(CLAUDE_ORANGE)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        let detail_style = if is_selected {
            Style::default().fg(CLAUDE_ORANGE)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let mut spans = vec![Span::styled(
            if is_selected { "\u{203a} " } else { "  " },
            accent_style,
        )];
        match suggestion.source {
            TypeaheadSource::SlashCommand => {
                let display_name = truncate_text(&suggestion.text, label_width);
                spans.push(Span::styled(
                    format!("{display_name:<width$}", width = label_width),
                    label_style,
                ));
                spans.push(Span::styled(
                    " [cmd] ",
                    Style::default().fg(Color::DarkGray),
                ));
                if !suggestion.description.is_empty() {
                    spans.push(Span::styled(
                        truncate_text(
                            &suggestion.description,
                            area.width.saturating_sub(label_width as u16 + 10) as usize,
                        ),
                        detail_style,
                    ));
                }
            }
            TypeaheadSource::FileRef => {
                spans.push(Span::styled("+ ", accent_style));
                spans.push(Span::styled(
                    truncate_middle(&suggestion.text, label_width),
                    label_style,
                ));
                if !suggestion.description.is_empty() {
                    spans.push(Span::styled(
                        " \u{2014} ",
                        Style::default().fg(Color::DarkGray),
                    ));
                    spans.push(Span::styled(
                        truncate_text(&suggestion.description, area.width as usize / 2),
                        detail_style,
                    ));
                }
            }
            TypeaheadSource::History => {
                let display_name = truncate_text(&suggestion.text, label_width);
                spans.push(Span::styled(
                    format!("{display_name:<width$}", width = label_width),
                    label_style,
                ));
                spans.push(Span::styled(
                    " [history] ",
                    Style::default().fg(Color::DarkGray),
                ));
                if !suggestion.description.is_empty() {
                    spans.push(Span::styled(
                        truncate_text(&suggestion.description, area.width as usize / 2),
                        detail_style,
                    ));
                }
            }
        }

        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect {
                x: area.x,
                y: area.y + row as u16,
                width: area.width,
                height: 1,
            },
        );
    }
}

// -----------------------------------------------------------------------
// Legacy simple help overlay (fallback when help_overlay is not open)
// -----------------------------------------------------------------------

fn render_simple_help_overlay(frame: &mut Frame, area: Rect) {
    let help_width = 50u16.min(area.width.saturating_sub(4));
    let help_height = 20u16.min(area.height.saturating_sub(4));
    let help_area = crate::overlays::centered_rect(help_width, help_height, area);

    frame.render_widget(Clear, help_area);

    let lines = vec![
        Line::from(vec![Span::styled(
            " Key Bindings",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        )]),
        Line::from(""),
        kb_line("Enter", "Submit message"),
        kb_line("Ctrl+C", "Cancel streaming / Quit"),
        kb_line("Ctrl+D", "Quit (empty input)"),
        kb_line("Up / Down", "Navigate input history"),
        kb_line("Ctrl+R", "Search input history"),
        kb_line("PageUp / PageDown", "Scroll messages"),
        kb_line("F1 / ?", "Toggle this help"),
        Line::from(""),
        Line::from(vec![Span::styled(
            " Permission Dialog",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        )]),
        Line::from(""),
        kb_line("1 / 2 / 3", "Select option"),
        kb_line("y / a / n", "Allow / Always / Deny"),
        kb_line("Enter", "Confirm selection"),
        kb_line("Esc", "Deny (close dialog)"),
        Line::from(""),
        Line::from(vec![Span::styled(
            " press F1 or ? to close ",
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        )]),
    ];

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Help ")
        .border_style(Style::default().fg(Color::Cyan));

    let para = Paragraph::new(lines)
        .block(block)
        .alignment(Alignment::Left);
    frame.render_widget(para, help_area);
}

fn kb_line<'a>(key: &str, desc: &str) -> Line<'a> {
    Line::from(vec![
        Span::raw("  "),
        Span::styled(
            format!("{:<20}", key),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(desc.to_string()),
    ])
}

// -----------------------------------------------------------------------
// Legacy history search overlay (used when history_search_overlay is not open)
// -----------------------------------------------------------------------

fn render_legacy_history_search(
    frame: &mut Frame,
    hs: &crate::app::HistorySearch,
    app: &App,
    area: Rect,
) {
    let dialog_width = 60u16.min(area.width.saturating_sub(4));
    let visible_matches = 8usize;
    let dialog_height = (4 + visible_matches.min(hs.matches.len().max(1)) as u16)
        .min(area.height.saturating_sub(4));
    let dialog_area = crate::overlays::centered_rect(dialog_width, dialog_height, area);

    frame.render_widget(Clear, dialog_area);

    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(vec![
        Span::raw("  Search: "),
        Span::styled(
            hs.query.clone(),
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("\u{2588}", Style::default().fg(Color::White)),
    ]));
    lines.push(Line::from(""));

    if hs.matches.is_empty() {
        lines.push(Line::from(vec![Span::styled(
            "  (no matches)",
            Style::default().fg(Color::DarkGray),
        )]));
    } else {
        let start = hs.selected.saturating_sub(visible_matches / 2);
        let end = (start + visible_matches).min(hs.matches.len());
        let start = end.saturating_sub(visible_matches).min(start);

        for (display_idx, &hist_idx) in hs.matches[start..end].iter().enumerate() {
            let real_idx = start + display_idx;
            let is_selected = real_idx == hs.selected;
            let entry = app
                .prompt_input
                .history
                .get(hist_idx)
                .map(String::as_str)
                .unwrap_or("");

            // truncate_end is width-aware, cuts on char boundaries, and appends
            // its own ellipsis. The old code did `String::truncate` on a raw
            // byte index (panics mid-codepoint) after a `usize` subtraction that
            // could underflow-panic on a narrow terminal (#221).
            let truncated = truncate_end(entry, (dialog_width as usize).saturating_sub(6));

            let (prefix, style) = if is_selected {
                (
                    "  \u{25BA} ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                ("    ", Style::default().fg(Color::White))
            };
            lines.push(Line::from(vec![
                Span::raw(prefix),
                Span::styled(truncated, style),
            ]));
        }
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" History Search (Esc to cancel) ")
        .border_style(Style::default().fg(Color::Cyan));

    let para = Paragraph::new(lines).block(block);
    frame.render_widget(para, dialog_area);
}

// -----------------------------------------------------------------------
// Complete status line (T2-8)
// -----------------------------------------------------------------------

/// Complete status line data for rendering.
#[derive(Debug, Clone, Default)]
pub struct StatusLineData {
    pub model: String,
    pub tokens_used: u64,
    pub tokens_total: u64,
    pub cost_cents: f64,
    pub compact_warning_pct: Option<f64>, // None = no warning; Some(pct) = show warning
    pub vim_mode: Option<String>,         // None = no vim mode; Some("NORMAL") etc.
    pub bridge_connected: bool,
    pub session_id: Option<String>,
    pub worktree: Option<String>,
    pub agent_badge: Option<String>,
    pub rate_limit_pct_5h: Option<f64>,
    pub rate_limit_pct_7d: Option<f64>,
    /// Goal badge: Some("active · 5m · 3 turns") when a goal is running.
    pub goal_badge: Option<String>,
}

pub fn render_full_status_line(
    data: &StatusLineData,
    area: Rect,
    buf: &mut ratatui::buffer::Buffer,
) {
    use ratatui::{
        style::{Color, Modifier, Style},
        text::{Line, Span},
        widgets::{Paragraph, Widget},
    };

    let mut spans = Vec::new();

    // Model name
    if !data.model.is_empty() {
        spans.push(Span::styled(
            format!(" {} ", data.model),
            Style::default().fg(Color::Cyan),
        ));
        spans.push(Span::styled(" â”‚ ", Style::default().fg(Color::DarkGray)));
    }

    // Context window
    if data.tokens_total > 0 {
        let pct = data.tokens_used as f64 / data.tokens_total as f64;
        let ctx_color = if pct >= 0.95 {
            Color::Red
        } else if pct >= 0.80 {
            Color::Yellow
        } else {
            Color::Green
        };
        let used_k = data.tokens_used / 1000;
        let total_k = data.tokens_total / 1000;
        spans.push(Span::styled(
            format!("{}k/{}k ({:.0}%)", used_k, total_k, pct * 100.0),
            Style::default().fg(ctx_color),
        ));
        spans.push(Span::styled(" â”‚ ", Style::default().fg(Color::DarkGray)));
    }

    // Cost
    if data.cost_cents > 0.0 {
        spans.push(Span::styled(
            format!("${:.2}", data.cost_cents / 100.0),
            Style::default().fg(Color::White),
        ));
        spans.push(Span::styled(" â”‚ ", Style::default().fg(Color::DarkGray)));
    }

    // Compact warning
    if let Some(pct) = data.compact_warning_pct {
        if pct >= 0.80 {
            let color = if pct >= 0.95 {
                Color::Red
            } else {
                Color::Yellow
            };
            spans.push(Span::styled(
                format!("âš  ctx {:.0}% ", pct * 100.0),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ));
        }
    }

    // Vim mode
    if let Some(mode) = &data.vim_mode {
        let color = match mode.as_str() {
            "NORMAL" => Color::Green,
            "INSERT" => Color::Blue,
            "VISUAL" => Color::Magenta,
            _ => Color::White,
        };
        spans.push(Span::styled(
            format!("[{}]", mode),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(" ", Style::default()));
    }

    // Agent badge
    if let Some(badge) = &data.agent_badge {
        spans.push(Span::styled(
            format!("[{}]", badge),
            Style::default().fg(Color::Magenta),
        ));
        spans.push(Span::styled(" ", Style::default()));
    }

    // Goal badge
    if let Some(goal) = &data.goal_badge {
        spans.push(Span::styled(
            format!("[goal: {}]", goal),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(" ", Style::default()));
    }

    // Bridge connected
    if data.bridge_connected {
        spans.push(Span::styled("ðŸ”— ", Style::default().fg(Color::Green)));
    }

    // Session ID
    if let Some(sid) = &data.session_id {
        let short = &sid[..sid.len().min(8)];
        spans.push(Span::styled(
            format!("[session:{}]", short),
            Style::default().fg(Color::DarkGray),
        ));
    }

    // Worktree
    if let Some(wt) = &data.worktree {
        spans.push(Span::styled(
            format!("[worktree:{}]", wt),
            Style::default().fg(Color::DarkGray),
        ));
    }

    let line = Line::from(spans);
    Paragraph::new(line)
        .style(Style::default().bg(Color::Black))
        .render(area, buf);
}

// ---------------------------------------------------------------------------
// Multi-agent UI components
// ---------------------------------------------------------------------------

/// Render a single progress-indicator row for a sub-agent.
///
/// Format: `[agent-<id>]` in cyan dim · space · status in colour · ` · ` · tool in dim gray
///
/// # Arguments
/// * `agent_id`    — short agent identifier (e.g. `"abc123"`)
/// * `status`      — current status string: `"working"`, `"done"`, `"error"`, or other
/// * `current_tool` — tool the agent is currently executing, if any
pub fn render_agent_progress_line(
    agent_id: &str,
    status: &str,
    current_tool: Option<&str>,
) -> Line<'static> {
    let status_color = match status {
        "working" | "running" => Color::Yellow,
        "done" | "complete" | "completed" => Color::Green,
        "error" | "failed" => Color::Red,
        _ => Color::DarkGray,
    };

    let mut spans = vec![
        Span::styled(
            format!("[agent-{}]", agent_id),
            Style::default().fg(Color::Cyan).add_modifier(Modifier::DIM),
        ),
        Span::raw(" "),
        Span::styled(status.to_string(), Style::default().fg(status_color)),
    ];

    if let Some(tool) = current_tool {
        spans.push(Span::styled(
            " · ".to_string(),
            Style::default().fg(Color::DarkGray),
        ));
        spans.push(Span::styled(
            tool.to_string(),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::DIM),
        ));
    }

    Line::from(spans)
}

/// Render a multi-line coordinator status block for a multi-agent session.
///
/// Returns a `Vec<Line>` containing:
/// 1. A header: `Coordinator · N agents (M active)` in cyan bold
/// 2. One compact row per entry in `active_agents` using [`render_agent_progress_line`]
///
/// # Arguments
/// * `agent_count`   — total number of sub-agents spawned
/// * `completed`     — number of agents that have finished
/// * `active_agents` — slice of agent ID strings currently running
pub fn render_coordinator_status_lines(
    agent_count: usize,
    completed: usize,
    active_agents: &[&str],
) -> Vec<Line<'static>> {
    let active_count = active_agents.len();

    let header = Line::from(vec![
        Span::styled(
            "Coordinator".to_string(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" · ".to_string(), Style::default().fg(Color::DarkGray)),
        Span::styled(
            format!(
                "{} agent{}",
                agent_count,
                if agent_count == 1 { "" } else { "s" }
            ),
            Style::default().fg(Color::White),
        ),
        Span::styled(
            format!(" ({} active)", active_count),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            if completed > 0 {
                format!("  ✔ {} done", completed)
            } else {
                String::new()
            },
            Style::default().fg(Color::Green),
        ),
    ]);

    let mut lines = vec![header];

    for agent_id in active_agents {
        let row = render_agent_progress_line(agent_id, "working", None);
        // Indent agent rows by two spaces
        let mut indented_spans = vec![Span::raw("  ")];
        indented_spans.extend(row.spans);
        lines.push(Line::from(indented_spans));
    }

    lines
}

/// Render a single header line for a teammate's message block.
///
/// Format: `┤ teammate: <id> ├` in magenta, optional `· <session_info>` in dim
///
/// # Arguments
/// * `teammate_id`  — teammate identifier string
/// * `session_info` — optional session info snippet to append
pub fn render_teammate_header(teammate_id: &str, session_info: Option<&str>) -> Line<'static> {
    let mut spans = vec![
        Span::styled(
            "┤ teammate: ".to_string(),
            Style::default().fg(Color::Magenta),
        ),
        Span::styled(
            teammate_id.to_string(),
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" ├".to_string(), Style::default().fg(Color::Magenta)),
    ];

    if let Some(info) = session_info {
        spans.push(Span::styled(
            "  · ".to_string(),
            Style::default().fg(Color::DarkGray),
        ));
        spans.push(Span::styled(
            info.to_string(),
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::DIM),
        ));
    }

    Line::from(spans)
}

// ---------------------------------------------------------------------------
// Tests — tool-block rendering (icon headers, path shortening, todo checklist)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tool_block_tests {
    use super::*;
    use crate::app::{ToolStatus, ToolUseBlock};

    fn block(name: &str, status: ToolStatus, input: &str, preview: Option<&str>) -> ToolUseBlock {
        ToolUseBlock {
            id: "t".into(),
            name: name.into(),
            turn_index: None,
            status,
            output_preview: preview.map(|s| s.to_string()),
            input_json: input.into(),
        }
    }

    fn render(b: &ToolUseBlock) -> Vec<String> {
        let mut lines = Vec::new();
        render_tool_block_lines(&mut lines, b, 0);
        lines.iter().map(flatten_line_text).collect()
    }

    #[test]
    fn icons_are_per_tool_and_ascii() {
        assert_eq!(tool_icon("bash"), "$");
        assert_eq!(tool_icon("read"), "<");
        assert_eq!(tool_icon("write"), ">");
        assert_eq!(tool_icon("glob"), "*");
        assert_eq!(tool_icon("grep"), "/");
        assert_eq!(tool_icon("todowrite"), ":");
        assert_eq!(tool_icon("something-unknown"), "~");
        // All markers must be single-byte ASCII (guaranteed one terminal cell).
        for t in [
            "bash",
            "read",
            "write",
            "glob",
            "grep",
            "webfetch",
            "websearch",
            "todo",
            "task",
            "x",
        ] {
            let icon = tool_icon(t);
            assert_eq!(icon.len(), 1, "{t} icon {icon:?} must be 1 ASCII byte");
            assert!(icon.is_ascii(), "{t} icon {icon:?} must be ASCII");
        }
    }

    #[test]
    fn shorten_home_replaces_prefix() {
        if let Some(home) = dirs::home_dir() {
            let p = home.join("projects").join("x.yaml");
            let shortened = shorten_home_path(&p.to_string_lossy());
            assert!(shortened.starts_with("~"), "got {shortened:?}");
            assert!(shortened.ends_with("x.yaml"));
            assert!(!shortened.contains(home.to_string_lossy().as_ref()));
        }
        // A non-home path is left untouched.
        assert_eq!(shorten_home_path("/etc/hosts"), "/etc/hosts");
    }

    #[test]
    fn bash_header_is_icon_led_and_not_duplicated() {
        let b = block(
            "bash",
            ToolStatus::Done,
            r#"{"command":"python3 - <<'PY'\nfrom pathlib import Path"}"#,
            Some("218183\nMarketing Outbound OS"),
        );
        let lines = render(&b);
        // Header: "$ python3 - <<'PY'"
        assert!(
            lines[0].contains('$'),
            "header should be icon-led: {:?}",
            lines[0]
        );
        assert!(
            lines[0].contains("python3 - <<'PY'"),
            "header shows command: {:?}",
            lines[0]
        );
        // The command must appear exactly once (no summary + $-line duplication).
        let joined = lines.join("\n");
        assert_eq!(
            joined.matches("python3 - <<'PY'").count(),
            1,
            "no dup: {joined:?}"
        );
        // Output preview still shown.
        assert!(joined.contains("218183"));
    }

    #[test]
    fn read_header_shortens_home_path() {
        if let Some(home) = dirs::home_dir() {
            let path = home.join("FOLLOWUPS.md");
            let input = serde_json::json!({
                "file_path": path.to_string_lossy().to_string(),
            })
            .to_string();
            let b = block("read", ToolStatus::Done, &input, None);
            let lines = render(&b);
            assert!(lines[0].contains('<'), "read icon: {:?}", lines[0]);
            assert!(lines[0].contains('~'), "home shortened: {:?}", lines[0]);
            assert!(!lines[0].contains(home.to_string_lossy().as_ref()));
        }
    }

    #[test]
    fn todo_renders_checklist_with_glyphs_and_counts() {
        let b = block(
            "TodoWrite",
            ToolStatus::Done,
            r#"{"todos":[
                {"content":"Locate files","status":"completed"},
                {"content":"Build importer","status":"in_progress"},
                {"content":"Wire adapter","status":"pending"}
            ]}"#,
            Some("Todo list updated (3 total)"),
        );
        let lines = render(&b);
        let joined = lines.join("\n");
        // Header shows count, not the raw "Todo list updated (...)".
        assert!(joined.contains("Todos"), "{joined:?}");
        assert!(joined.contains("1/3 done"), "{joined:?}");
        // Each status has its ASCII checkbox + content.
        assert!(
            joined.contains("[x] Locate files"),
            "done marker: {joined:?}"
        );
        assert!(
            joined.contains("[>] Build importer"),
            "in-progress marker: {joined:?}"
        );
        assert!(
            joined.contains("[ ] Wire adapter"),
            "pending marker: {joined:?}"
        );
        // The raw result-preview string must NOT leak into the checklist view.
        assert!(
            !joined.contains("Todo list updated"),
            "preview suppressed: {joined:?}"
        );
    }

    #[test]
    fn legacy_history_search_narrow_multibyte_no_panic() {
        use crate::app::{App, HistorySearch};
        use claurst_core::config::Config;
        use claurst_core::cost::CostTracker;
        use ratatui::{backend::TestBackend, Terminal};

        let mut app = App::new(Config::default(), CostTracker::new());
        app.prompt_input.history = vec!["\u{4f60}\u{597d}\u{4e16}\u{754c}".repeat(6)]; // wide CJK
        let mut hs = HistorySearch::new();
        hs.matches = vec![0];

        // width 10 -> dialog_width 6 -> `dialog_width - 9` underflow-panicked
        // pre-fix, and `String::truncate` on a byte index sliced the CJK entry
        // mid-codepoint (#221). No panic == pass.
        let mut terminal = Terminal::new(TestBackend::new(10, 12)).unwrap();
        terminal
            .draw(|frame| render_legacy_history_search(frame, &hs, &app, frame.area()))
            .unwrap();
    }
}

/// Tests for the streaming transcript cache (issue #222): the committed prefix
/// must be reused across streaming deltas, and streaming output must be
/// byte-identical to a full (non-cached) rebuild.
#[cfg(test)]
mod stream_cache_tests {
    use super::*;
    use crate::app::App;
    use claurst_core::config::Config;
    use claurst_core::cost::CostTracker;
    use claurst_core::types::Message;

    const WIDTH: u16 = 80;

    fn test_app() -> App {
        App::new(Config::default(), CostTracker::new())
    }

    /// A per-item signature that captures the rendered spans+styles (via Debug)
    /// plus all metadata, so equality means byte-identical rendering.
    fn item_sig(item: &RenderedLineItem) -> (String, bool, Option<usize>, Option<u64>) {
        (
            format!("{:?}", item.line),
            item.is_header,
            item.message_index,
            item.thinking_hash,
        )
    }

    fn sigs(items: &[RenderedLineItem]) -> Vec<(String, bool, Option<usize>, Option<u64>)> {
        items.iter().map(item_sig).collect()
    }

    fn joined_text(items: &[RenderedLineItem]) -> String {
        items
            .iter()
            .map(|i| i.search_text.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The completed-message items are reused (served from cache) across a
    /// streaming delta, while the live tail updates.
    #[test]
    fn completed_prefix_reused_across_streaming_delta() {
        let mut app = test_app();
        // Turn 0 is fully committed; turn 1 is the live/streaming turn.
        app.messages.push(Message::user("user one prompt"));
        app.messages
            .push(Message::assistant("assistant one committed reply"));
        app.messages.push(Message::user("user two prompt"));
        app.is_streaming = true;
        app.streaming_text = "streaming tail alpha".to_string();

        reset_render_caches();

        // First render: prefix is built fresh (a miss).
        let render1 = render_message_items(&app, WIDTH);
        assert_eq!(
            prefix_cache_counts(),
            (0, 1),
            "first render builds the prefix"
        );

        // A streaming delta arrives: only the live text grows. Real code bumps
        // transcript_version on every delta — assert that does NOT evict the
        // committed-prefix entry.
        app.streaming_text.push_str(" beta");
        app.invalidate_transcript();

        let render2 = render_message_items(&app, WIDTH);
        let (hits, misses) = prefix_cache_counts();
        assert_eq!(
            (hits, misses),
            (1, 1),
            "committed prefix served from cache after the delta (no rebuild)"
        );

        // The committed content is identical in both renders and appears before
        // the live tail diverges.
        let sig1 = sigs(&render1);
        let sig2 = sigs(&render2);
        let common = sig1
            .iter()
            .zip(sig2.iter())
            .take_while(|(a, b)| a == b)
            .count();
        assert!(common > 0, "some leading items must be identical");
        let leading_text = joined_text(&render1[..common]);
        assert!(
            leading_text.contains("user one prompt")
                && leading_text.contains("assistant one committed reply"),
            "the reused prefix contains the whole committed turn: {leading_text:?}"
        );
        // The reused prefix must not contain any live tail content.
        assert!(
            !leading_text.contains("streaming tail alpha"),
            "prefix must not include the live tail: {leading_text:?}"
        );

        // The live tail updated between renders.
        let text1 = joined_text(&render1);
        let text2 = joined_text(&render2);
        assert!(text1.contains("streaming tail alpha"));
        assert!(!text1.contains("streaming tail alpha beta"));
        assert!(
            text2.contains("streaming tail alpha beta"),
            "tail rebuilt with the delta"
        );
    }

    /// Streaming render (cached prefix + rebuilt tail) is byte-identical to a
    /// full rebuild for a multi-message transcript — no ghosting, no missing or
    /// stale content — both on the first (cold) frame and after a delta (warm).
    #[test]
    fn streaming_render_matches_full_rebuild() {
        let mut app = test_app();
        app.messages.push(Message::user("first user question"));
        app.messages.push(Message::assistant(
            "first assistant answer with **markdown**",
        ));
        app.messages.push(Message::user("second user question"));
        app.messages
            .push(Message::assistant("second assistant answer"));
        app.messages.push(Message::user("third user question"));
        app.is_streaming = true;
        app.streaming_thinking = "pondering the third answer".to_string();
        app.streaming_text = "third answer so far".to_string();

        reset_render_caches();

        // Cold frame: streaming path vs a direct full rebuild.
        let streamed_cold = render_message_items(&app, WIDTH);
        let full_cold = build_all_items(&app, WIDTH);
        assert_eq!(
            sigs(&streamed_cold),
            sigs(&full_cold),
            "cold streaming render must match a full rebuild"
        );

        // Warm frame: after a delta, the prefix is served from cache but the
        // concatenation must still equal a full rebuild.
        app.streaming_text.push_str(" plus more tokens");
        app.invalidate_transcript();
        let streamed_warm = render_message_items(&app, WIDTH);
        let (hits, _) = prefix_cache_counts();
        assert!(hits >= 1, "warm frame served the prefix from cache");
        let full_warm = build_all_items(&app, WIDTH);
        assert_eq!(
            sigs(&streamed_warm),
            sigs(&full_warm),
            "warm streaming render must match a full rebuild"
        );
    }

    /// Swapping the transcript (session switch / fork / revert / compaction)
    /// must NOT serve a stale committed prefix, even mid-stream.
    #[test]
    fn transcript_swap_does_not_ghost_stale_prefix() {
        let mut app = test_app();
        app.messages.push(Message::user("session A user"));
        app.messages
            .push(Message::assistant("session A assistant reply"));
        app.messages.push(Message::user("session A live turn"));
        app.is_streaming = true;
        app.streaming_text = "A tail".to_string();

        reset_render_caches();
        let render_a = render_message_items(&app, WIDTH);
        assert!(joined_text(&render_a).contains("session A assistant reply"));

        // Swap in a different transcript (new Vec) while still streaming. The
        // prefix cache must be re-keyed by identity, so no session-A content
        // leaks through.
        app.messages = vec![
            Message::user("session B user"),
            Message::assistant("session B assistant reply"),
            Message::user("session B live turn"),
        ];
        app.streaming_text = "B tail".to_string();
        app.invalidate_transcript();

        let render_b = render_message_items(&app, WIDTH);
        let text_b = joined_text(&render_b);
        assert!(
            text_b.contains("session B assistant reply"),
            "shows swapped content"
        );
        assert!(
            !text_b.contains("session A"),
            "no stale session-A content ghosts through: {text_b:?}"
        );
        // And the swapped render equals a full rebuild.
        assert_eq!(sigs(&render_b), sigs(&build_all_items(&app, WIDTH)));
    }

    /// The last message toggling streaming -> completed moves cleanly into the
    /// cached (non-streaming) set with identical content.
    #[test]
    fn streaming_to_completed_transition_is_clean() {
        let mut app = test_app();
        app.messages.push(Message::user("q1"));
        app.messages.push(Message::assistant("a1 committed"));
        app.messages.push(Message::user("q2"));
        app.is_streaming = true;
        app.streaming_text = "live answer body".to_string();

        reset_render_caches();
        let _streaming = render_message_items(&app, WIDTH);

        // Commit the streamed message (as flush_streamed_assistant_message would)
        // and end streaming.
        app.messages.push(Message::assistant("live answer body"));
        app.is_streaming = false;
        app.streaming_text.clear();
        app.invalidate_transcript();

        let completed = render_message_items(&app, WIDTH);
        // Non-streaming render equals a full rebuild (correct committed set).
        assert_eq!(sigs(&completed), sigs(&build_all_items(&app, WIDTH)));
        let text = joined_text(&completed);
        assert!(text.contains("a1 committed"));
        assert!(text.contains("live answer body"));
    }
}

/// The `/effort` selector docks into the prompt area and replaces the prompt box
/// while open (issue #275).
#[cfg(test)]
mod effort_dock_tests {
    use super::*;
    use crate::app::App;
    use crate::model_picker::EffortLevel;
    use claurst_core::config::Config;
    use claurst_core::cost::CostTracker;
    use ratatui::{backend::TestBackend, Terminal};

    /// The prompt pointer glyph drawn by `render_prompt_input`.
    const PROMPT_POINTER: char = '\u{276f}';

    fn render_screen(app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| render_app(f, app)).unwrap();
        let buf = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                if let Some(cell) = buf.cell((x, y)) {
                    out.push_str(cell.symbol());
                }
            }
        }
        out
    }

    #[test]
    fn effort_picker_replaces_prompt_box_when_open() {
        let mut app = App::new(Config::default(), CostTracker::new());

        // Closed: the prompt box (its pointer) is drawn; no selector chrome.
        let closed = render_screen(&app);
        assert!(
            closed.contains(PROMPT_POINTER),
            "prompt pointer should be visible when the picker is closed"
        );
        assert!(
            !closed.contains("ultracode"),
            "selector labels must not show while the picker is closed"
        );

        // Open: the selector takes over the prompt area; the prompt box is gone.
        app.effort_picker.open(
            EffortLevel::High,
            vec![
                EffortLevel::Low,
                EffortLevel::Medium,
                EffortLevel::High,
                EffortLevel::XHigh,
                EffortLevel::Max,
                EffortLevel::Ultracode,
            ],
        );
        let open = render_screen(&app);
        assert!(
            open.contains("Effort") && open.contains("ultracode"),
            "the docked Effort selector should render in the prompt area"
        );
        assert!(
            !open.contains(PROMPT_POINTER),
            "prompt input must NOT be drawn while the picker is open"
        );
    }
}

// ---------------------------------------------------------------------------
// Welcome screen: recent activity (issue #277)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod recent_activity_tests {
    use super::*;
    use crate::app::{App, RecentSession};
    use claurst_core::config::Config;
    use claurst_core::cost::CostTracker;
    use ratatui::{backend::TestBackend, Terminal};
    use std::time::{Duration, SystemTime};

    fn recent(label: &str, secs_ago: u64) -> RecentSession {
        RecentSession {
            label: label.to_string(),
            mtime: SystemTime::now() - Duration::from_secs(secs_ago),
        }
    }

    fn lines_text(recent: &[RecentSession], width: usize) -> Vec<String> {
        recent_activity_lines(recent, width)
            .iter()
            .map(flatten_line_text)
            .collect()
    }

    // -- relative-time formatter ------------------------------------------

    #[test]
    fn short_relative_secs_buckets() {
        assert_eq!(short_relative_secs(0), "just now");
        assert_eq!(short_relative_secs(59), "just now");
        assert_eq!(short_relative_secs(60), "1m ago");
        assert_eq!(short_relative_secs(5 * 60), "5m ago");
        assert_eq!(short_relative_secs(2 * 3_600), "2h ago");
        assert_eq!(short_relative_secs(3 * 86_400), "3d ago");
    }

    #[test]
    fn short_relative_time_handles_future_mtime() {
        // Clock skew (mtime slightly in the future) must not panic.
        let future = SystemTime::now() + Duration::from_secs(120);
        assert_eq!(short_relative_time(future), "just now");
    }

    // -- render-from-state path -------------------------------------------

    #[test]
    fn empty_state_shows_placeholder() {
        let out = lines_text(&[], 40);
        assert_eq!(out, vec!["No recent activity".to_string()]);
    }

    #[test]
    fn populated_state_shows_titles_and_relative_times() {
        let sessions = vec![
            recent("Fix the parser bug", 2 * 3_600),
            recent("Wire up onboarding", 3 * 86_400),
        ];
        let out = lines_text(&sessions, 40).join("\n");
        assert!(out.contains("Fix the parser bug"), "first title: {out:?}");
        assert!(out.contains("2h ago"), "first time: {out:?}");
        assert!(out.contains("Wire up onboarding"), "second title: {out:?}");
        assert!(out.contains("3d ago"), "second time: {out:?}");
        // The placeholder must NOT appear when there is real activity.
        assert!(
            !out.contains("No recent activity"),
            "no placeholder: {out:?}"
        );
    }

    #[test]
    fn caps_at_five_entries() {
        let sessions: Vec<RecentSession> = (0..8)
            .map(|i| recent(&format!("session {i}"), 60))
            .collect();
        assert_eq!(recent_activity_lines(&sessions, 40).len(), 5);
    }

    #[test]
    fn long_label_is_truncated_and_leaves_room_for_time() {
        let sessions = vec![recent(
            "an extremely long session title that should be truncated to fit",
            60,
        )];
        let out = lines_text(&sessions, 20);
        assert_eq!(out.len(), 1);
        let line = &out[0];
        assert!(line.contains('\u{2026}'), "should be ellipsised: {line:?}");
        assert!(line.ends_with("1m ago"), "time preserved at end: {line:?}");
    }

    #[test]
    fn welcome_box_renders_recent_activity_from_state() {
        // Full-widget smoke test: the section header renders and, when state is
        // populated, a session label reaches the screen buffer without panic.
        let mut app = App::new(Config::default(), CostTracker::new());
        app.recent_sessions = vec![recent("Sortable label ABCDEF", 2 * 3_600)];

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| render_welcome_box(frame, &app, frame.area()))
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol().chars().next().unwrap_or(' '))
            .collect();
        assert!(
            screen.contains("Recent activity"),
            "header rendered: present"
        );
        assert!(screen.contains("Sortable label"), "session label rendered");
    }
}

// ---------------------------------------------------------------------------
// External status line (`statusLine` setting)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod status_line_tests {
    use super::*;
    use crate::app::App;
    use claurst_core::config::{Config, StatusLineConfig};
    use claurst_core::cost::CostTracker;
    use ratatui::{backend::TestBackend, Terminal};

    fn app_with_status_line(padding: Option<u16>, max_lines: Option<u16>) -> App {
        let config = Config {
            status_line: Some(StatusLineConfig {
                command: "true".into(),
                poll_interval_ms: None,
                padding,
                max_lines,
            }),
            ..Config::default()
        };
        App::new(config, CostTracker::new())
    }

    fn rows(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .filter_map(|x| buf.cell((x, y)).map(|c| c.symbol().to_string()))
                    .collect()
            })
            .collect()
    }

    #[test]
    fn status_line_truncation_is_display_width_aware() {
        assert_eq!(truncate_end("abc", 3), "abc");
        assert_eq!(truncate_end("abcdefghij", 8), "abcdefg\u{2026}");
        // Wide (2-cell) CJK chars: the result never exceeds the width.
        let out = truncate_end("\u{65e5}\u{672c}\u{8a9e}\u{30c6}\u{30ad}", 7);
        assert_eq!(out, "\u{65e5}\u{672c}\u{8a9e}\u{2026}");
        assert!(UnicodeWidthStr::width(out.as_str()) <= 7);
    }

    #[test]
    fn strip_ansi_removes_escapes_and_controls() {
        let raw = "\x1b[1;32mgreen\x1b[0m \x1b]8;;https://x\x07link\x1b]8;;\x1b\\\x08\nnext\ttab";
        assert_eq!(strip_ansi(raw), "green link\nnext tab");
    }

    #[test]
    fn strip_ansi_drops_c1_controls() {
        assert_eq!(strip_ansi("a\u{85}b\u{9b}31mc\u{e9}"), "ab31mc\u{e9}");
    }

    #[test]
    fn set_status_line_output_strips_and_caps_lines() {
        let mut app = app_with_status_line(None, Some(2));
        app.set_status_line_output("\x1b[31mone\x1b[0m\ntwo\nthree");
        assert_eq!(app.status_line_override.as_deref(), Some("one\ntwo"));
        app.set_status_line_output("\x1b[0m");
        assert!(app.status_line_override.is_none());
    }

    #[test]
    fn status_line_padding_and_truncation_render() {
        let mut app = app_with_status_line(Some(3), None);
        app.set_status_line_output("abcdefghijklmnopqrstuvwxyz");
        let mut terminal = Terminal::new(TestBackend::new(20, 1)).unwrap();
        terminal
            .draw(|f| render_status_line_override(f, &app, f.area()))
            .unwrap();
        assert_eq!(rows(&terminal)[0], "   abcdefghijklm\u{2026}   ");
    }

    #[test]
    fn status_line_padding_larger_than_terminal_does_not_panic() {
        let mut app = app_with_status_line(Some(u16::MAX), None);
        app.set_status_line_output("status");
        for width in [1, 2, 7] {
            let mut terminal = Terminal::new(TestBackend::new(width, 1)).unwrap();
            terminal
                .draw(|f| render_status_line_override(f, &app, f.area()))
                .unwrap();
            // Padding is clamped to half the width: at most one cell remains.
            assert!(rows(&terminal)[0].trim().chars().count() <= 1);
        }
    }

    #[test]
    fn footer_shows_prompt_cache_tokens() {
        let app = App::new(Config::default(), CostTracker::new());
        let mut terminal = Terminal::new(TestBackend::new(160, 1)).unwrap();
        terminal.draw(|f| render_footer(f, &app, f.area())).unwrap();
        assert!(!rows(&terminal)[0].contains("cache "));

        app.cost_tracker.add_usage(12, 40, 3_400, 51_000);
        terminal.draw(|f| render_footer(f, &app, f.area())).unwrap();
        assert!(
            rows(&terminal)[0].contains("cache 51K read \u{00b7} 3.4K write"),
            "footer: {:?}",
            rows(&terminal)[0]
        );
    }

    #[test]
    fn footer_shows_tokens_per_second_while_streaming() {
        let mut app = App::new(Config::default(), CostTracker::new());
        let mut terminal = Terminal::new(TestBackend::new(120, 1)).unwrap();
        app.is_streaming = true;
        app.request_output_bytes = 800;
        // Under half a second the rate is noise and stays hidden.
        app.request_output_started = Some(std::time::Instant::now());
        terminal.draw(|f| render_footer(f, &app, f.area())).unwrap();
        assert!(!rows(&terminal)[0].contains("tok/s"));

        // 800 bytes ~ 200 tokens over ~2 s.
        app.request_output_started =
            std::time::Instant::now().checked_sub(std::time::Duration::from_secs(2));
        let rate = app.stream_tokens_per_sec().expect("rate while streaming");
        assert!((95.0..=100.0).contains(&rate), "{rate}");
        terminal.draw(|f| render_footer(f, &app, f.area())).unwrap();
        assert!(rows(&terminal)[0].contains(" tok/s"), "{:?}", rows(&terminal)[0]);

        // The request ends: the window closes and the rate disappears.
        app.handle_query_event(claurst_query::QueryEvent::TurnComplete {
            turn: 1,
            stop_reason: "end_turn".to_string(),
            usage: None,
        });
        assert_eq!(app.request_output_bytes, 0);
        assert!(app.stream_tokens_per_sec().is_none());
        terminal.draw(|f| render_footer(f, &app, f.area())).unwrap();
        assert!(!rows(&terminal)[0].contains("tok/s"));
    }

    #[test]
    fn queued_dock_lists_steers_and_queued_prompts_above_the_input() {
        let mut app = App::new(Config::default(), CostTracker::new());
        app.command_queue = Some(claurst_query::CommandQueue::new());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| render_app(f, &app)).unwrap();
        assert!(!rows(&terminal).iter().any(|r| r.contains("alt+x removes")));

        app.steer("check the error path".to_string());
        app.queued_messages.push_back("then write the docs\nsecond line".to_string());
        terminal.draw(|f| render_app(f, &app)).unwrap();
        let rows = rows(&terminal);
        let steer = rows.iter().position(|r| r.contains("steer  check the error path"));
        let queued = rows.iter().position(|r| r.contains("queued then write the docs \u{2026}"));
        let hint = rows.iter().position(|r| r.contains("alt+x removes"));
        assert!(steer.is_some() && queued.is_some() && hint.is_some(), "{rows:#?}");
        assert!(steer < queued && queued < hint, "{rows:#?}");
    }

    #[test]
    fn status_line_renders_above_footer_in_full_layout() {
        let mut app = app_with_status_line(None, None);
        app.set_status_line_output("ext-status-ok");
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| render_app(f, &app)).unwrap();
        assert!(rows(&terminal).iter().any(|r| r.contains("ext-status-ok")));
    }

    #[test]
    fn footer_shows_reconnecting_pill_during_retry() {
        let mut app = app_with_status_line(None, None);
        app.streaming_text = "partial output".to_string();
        app.handle_query_event(claurst_query::QueryEvent::Retry {
            attempt: 2,
            max_attempts: 5,
            delay_ms: 1500,
            reason: "Server error 503".to_string(),
        });
        assert_eq!(app.retry_status, Some((2, 5)));
        assert!(app.streaming_text.is_empty(), "failed attempt output is dropped");
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| render_app(f, &app)).unwrap();
        assert!(rows(&terminal).iter().any(|r| r.contains("Reconnecting 2/5")));

        app.handle_query_event(claurst_query::QueryEvent::TurnComplete {
            turn: 1,
            stop_reason: "end_turn".to_string(),
            usage: None,
        });
        assert!(app.retry_status.is_none(), "a completed turn clears the pill");
    }
}

#[cfg(test)]
mod keyboard_selection_highlight_tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn kb_selection_highlights_whole_last_line_and_no_offscreen_phantom() {
        let mut app = App::new(
            claurst_core::Config::default(),
            claurst_core::cost::CostTracker::new(),
        );
        app.kb_select_mode = true;
        app.kb_terminal_width = 12;
        app.last_terminal_width.set(12);
        app.last_selectable_area.set(Rect::new(1, 1, 10, 3));
        app.kb_anchor_screen_row.set(1);
        app.kb_cursor_screen_row.set(2);
        app.kb_anchor_line = 0;
        app.kb_cursor_line = 1;
        let mut terminal = Terminal::new(TestBackend::new(12, 5)).unwrap();
        terminal
            .draw(|frame| apply_selection_highlight(frame, &app))
            .unwrap();
        assert_eq!(
            terminal.backend().buffer()[(10, 2)].bg,
            Color::Rgb(200, 200, 200)
        );
        app.last_render_scroll_offset.set(4);
        terminal
            .draw(|frame| apply_selection_highlight(frame, &app))
            .unwrap();
        assert_ne!(
            terminal.backend().buffer()[(1, 1)].bg,
            Color::Rgb(200, 200, 200)
        );
    }
}

/// Residual pass FW-1 timing for the main conversation (release build,
/// `--ignored`): a ~2 MiB transcript, the main turn streaming text (a delta
/// between every two frames), ms per frame.
#[cfg(test)]
mod main_streaming_timing {
    use super::*;
    use crate::app::App;
    use claurst_core::config::Config;
    use claurst_core::cost::CostTracker;
    use claurst_core::types::Message;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    #[test]
    #[ignore]
    fn main_view_streaming_render_timing() {
        let mut app = App::new(Config::default(), CostTracker::new());
        let reply = "Here is what I found in the parser:\n\n- `parse_expr` handles **binary** operators\n- precedence climbing in `climb()`\n\n```rust\nfn climb(&mut self, min: u8) -> Expr { example() }\n```\n".repeat(18);
        let mut bytes = 0;
        for turn in 0..640 {
            let prompt = format!("step {turn}: keep going");
            bytes += prompt.len() + reply.len();
            app.messages.push(Message::user(prompt));
            app.messages.push(Message::assistant(reply.clone()));
        }
        app.messages.push(Message::user("one more step"));
        app.is_streaming = true;
        let mut terminal = Terminal::new(TestBackend::new(150, 46)).unwrap();
        terminal.draw(|f| render_app(f, &app)).unwrap();
        let frames = 60;
        let started = std::time::Instant::now();
        for i in 0..frames {
            app.streaming_text.push_str(&format!("token {i} of the streamed reply, "));
            app.invalidate_transcript();
            app.frame_count += 1;
            terminal.draw(|f| render_app(f, &app)).unwrap();
        }
        let per_frame = started.elapsed().as_secs_f64() * 1000.0 / frames as f64;
        println!(
            "MAIN-VIEW-STREAMING-TIMING transcript_bytes={bytes} streaming_frame_ms={per_frame:.3} frames={frames}"
        );
    }
}

/// Residual pass FW-2: the main conversation pins the turn header (the
/// user's prompt) over the first row when scrolled into a long turn, as
/// stock claurst's VirtualList does over the full list.
#[cfg(test)]
mod sticky_header_tests {
    use super::*;
    use crate::app::App;
    use claurst_core::config::Config;
    use claurst_core::cost::CostTracker;
    use claurst_core::types::Message;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn rows(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect())
            .collect()
    }

    fn long_turn_app() -> App {
        let mut app = App::new(Config::default(), CostTracker::new());
        app.messages.push(Message::user("an earlier question"));
        app.messages.push(Message::assistant("an earlier answer"));
        app.messages.push(Message::user("the sticky main prompt"));
        let long: String = (0..120).map(|i| format!("row {i} of a long answer\n\n")).collect();
        app.messages.push(Message::assistant(long));
        app
    }

    #[test]
    fn the_turn_header_is_pinned_when_scrolled_into_a_long_turn() {
        let mut app = long_turn_app();
        app.auto_scroll = false;
        app.scroll_offset = 60;
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| render_app(f, &app)).unwrap();
        let area = app.last_msg_area.get();
        let rows = rows(&terminal);
        // The pinned row is the turn's header item, the first line of its
        // prompt block (the quote bar), as stock pins it.
        let header = flatten_line_text(
            &render_transcript_user_message(&Message::user("the sticky main prompt"), None, area.width)[0],
        );
        let pinned = |rows: &[String]| rows[area.y as usize].trim_end().to_string();
        assert_eq!(pinned(&rows), header.trim_end(), "row 0 is the turn header:\n{}", rows.join("\n"));
        assert!(rows[area.y as usize + 1].contains("of a long answer"), "the reply goes on below it");
        // At the bottom (auto scroll) the header is far above: still pinned.
        app.auto_scroll = true;
        terminal.draw(|f| render_app(f, &app)).unwrap();
        let rows = self::rows(&terminal);
        assert_eq!(pinned(&rows), header.trim_end(), "{}", rows.join("\n"));
    }

    #[test]
    fn no_header_is_pinned_at_the_top_of_the_transcript() {
        let mut app = long_turn_app();
        app.auto_scroll = false;
        app.scroll_offset = usize::MAX / 2; // clamped to the very top
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| render_app(f, &app)).unwrap();
        let rows = rows(&terminal);
        let pinned = rows.iter().filter(|r| r.contains("the sticky main prompt")).count();
        assert!(pinned <= 1, "the header is not drawn twice:\n{}", rows.join("\n"));
        assert!(
            !rows[app.last_msg_area.get().y as usize].contains("the sticky main prompt"),
            "at the top nothing is pinned over the first row"
        );
    }

    /// The main conversation streaming: frames serve the committed part
    /// from cache (no rebuild per delta) and match a full rebuild.
    #[test]
    fn main_streaming_frames_reuse_the_committed_part_of_the_live_turn() {
        let mut app = long_turn_app();
        app.messages.push(Message::user("live prompt"));
        app.is_streaming = true;
        app.tool_use_blocks.push(crate::app::ToolUseBlock {
            id: "t-done".into(),
            name: "Bash".into(),
            turn_index: None,
            status: crate::app::ToolStatus::Done,
            output_preview: Some("ok".into()),
            input_json: r#"{"command":"ls"}"#.into(),
        });
        reset_render_caches();
        let first = render_message_items(&app, 100);
        for i in 0..5 {
            app.streaming_text.push_str(&format!("delta{i} "));
            app.invalidate_transcript();
            let items = render_message_items(&app, 100);
            let full = build_all_items(&app, 100);
            let sig = |v: &[RenderedLineItem]| v.iter().map(|i| (i.search_text.clone(), i.is_header, i.message_index)).collect::<Vec<_>>();
            assert_eq!(sig(&items), sig(&full), "frame {i} matches a full build");
        }
        let (hits, misses) = prefix_cache_counts();
        assert_eq!((hits, misses), (5, 1), "one build, then served from cache");
        assert!(!first.is_empty());
        // A running tool call: drawn live (no rebuild while it runs).
        app.tool_use_blocks.push(crate::app::ToolUseBlock {
            id: "t-run".into(),
            name: "Bash".into(),
            turn_index: None,
            status: crate::app::ToolStatus::Running,
            output_preview: None,
            input_json: r#"{"command":"sleep 5"}"#.into(),
        });
        let _ = render_message_items(&app, 100);
        app.frame_count += 7;
        let items = render_message_items(&app, 100);
        let full = build_all_items(&app, 100);
        assert_eq!(
            items.iter().map(|i| i.search_text.clone()).collect::<Vec<_>>(),
            full.iter().map(|i| i.search_text.clone()).collect::<Vec<_>>()
        );
        assert_eq!(prefix_cache_counts(), (6, 2));
    }
}

/// RP-1: the cached committed part of the live turn never outlives the
/// message list it was built from (/clear, rewind, compaction).
#[cfg(test)]
mod stale_live_turn_tests {
    use super::*;
    use crate::app::App;
    use claurst_core::config::Config;
    use claurst_core::cost::CostTracker;
    use claurst_core::types::Message;

    fn text(app: &App) -> String {
        render_message_items(app, 100)
            .iter()
            .map(|i| i.search_text.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The reviewer's probe: clear the list in place (same buffer, same
    /// length after the next push) and stream a new first turn.
    #[test]
    fn a_cleared_list_never_shows_the_previous_prompt() {
        let mut app = App::new(Config::default(), CostTracker::new());
        app.messages.push(Message::user("FIRST-PROMPT-AAA"));
        app.is_streaming = true;
        app.streaming_text = "streaming one".into();
        reset_render_caches();
        assert!(text(&app).contains("FIRST-PROMPT-AAA"));
        // Raw clear, as the probe does (no epoch bump): the live-turn
        // identity in the key still tells the turns apart.
        app.messages.clear();
        app.system_annotations.clear();
        app.tool_use_blocks.clear();
        app.messages.push(Message::user("SECOND-PROMPT-BBB"));
        app.streaming_text = "streaming two".into();
        let t = text(&app);
        assert!(t.contains("SECOND-PROMPT-BBB") && !t.contains("FIRST-PROMPT-AAA"), "the live turn shows a stale prompt:\n{t}");
        // The real /clear path (bumps the epoch, drops the caches).
        app.is_streaming = false;
        assert!(app.intercept_slash_command("clear"));
        app.messages.push(Message::user("THIRD-PROMPT-CCC"));
        app.is_streaming = true;
        app.streaming_text = "streaming three".into();
        let t = text(&app);
        assert!(t.contains("THIRD-PROMPT-CCC") && !t.contains("SECOND-PROMPT-BBB"), "{t}");
        assert_eq!(app.messages_epoch, 1);
    }

    /// A rewind truncates to an earlier length; the turn streamed next sits
    /// at the same address and length as the one before.
    #[test]
    fn a_rewound_list_never_shows_the_rewound_turn() {
        let mut app = App::new(Config::default(), CostTracker::new());
        app.messages.push(Message::user("kept question"));
        app.messages.push(Message::assistant("kept answer"));
        app.messages.push(Message::user("REWOUND-PROMPT"));
        app.messages.push(Message::assistant("REWOUND-ANSWER"));
        app.messages.push(Message::user("follow-up"));
        app.is_streaming = true;
        app.streaming_text = "live".into();
        reset_render_caches();
        assert!(text(&app).contains("REWOUND-PROMPT"));
        // Rewind to message 2 (the keys path truncates and calls
        // messages_replaced), then a new prompt streams at length 3.
        app.messages.truncate(2);
        app.messages_replaced();
        app.messages.push(Message::user("NEW-PROMPT-AFTER-REWIND"));
        let t = text(&app);
        assert!(t.contains("NEW-PROMPT-AFTER-REWIND") && !t.contains("REWOUND-PROMPT"), "{t}");
        // Without the epoch bump, a truncate-and-push is still told apart.
        app.messages.truncate(2);
        app.messages.push(Message::user("ANOTHER-PROMPT"));
        let t = text(&app);
        assert!(t.contains("ANOTHER-PROMPT") && !t.contains("NEW-PROMPT-AFTER-REWIND"), "{t}");
        let full = build_all_items(&app, 100);
        assert_eq!(render_message_items(&app, 100).len(), full.len());
    }

    /// Compaction (and session switch/resume) replace the list.
    #[test]
    fn a_replaced_list_never_shows_the_old_turns() {
        let mut app = App::new(Config::default(), CostTracker::new());
        app.messages.push(Message::user("OLD-SESSION-PROMPT"));
        app.messages.push(Message::assistant("old reply"));
        app.messages.push(Message::user("old live"));
        app.is_streaming = true;
        app.streaming_text = "live".into();
        reset_render_caches();
        assert!(text(&app).contains("OLD-SESSION-PROMPT"));
        let epoch = app.messages_epoch;
        app.replace_messages(vec![
            Message::user("COMPACTED-SUMMARY"),
            Message::assistant("summary reply"),
            Message::user("new live"),
        ]);
        assert_eq!(app.messages_epoch, epoch + 1);
        let t = text(&app);
        assert!(t.contains("COMPACTED-SUMMARY") && !t.contains("OLD-SESSION-PROMPT"), "{t}");
    }
}
