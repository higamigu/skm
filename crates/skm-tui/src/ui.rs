use crate::app::{
    App, CellGlyph, DiscoverFocus, HookCellGlyph, HookListItem, McpCellGlyph, ModalState,
    SubagentCellGlyph, Tab, conflict_is_resolvable, conflict_reason_plain, plan_groups,
};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Row, Table, Wrap};
use skm_core::engine::plan::{RecipeAction, SyncOp};
use skm_core::engine::{
    ConflictKey, ConflictResolution, DiagnosticSeverity, HookCellStatus, McpCellStatus,
    PresetHookPreview, PresetMcpPreview, SubagentCellStatus,
};
use skm_core::ledger::LedgerScope;
use skm_core::manifest::{HookKind, McpTransport};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitAction {
    Tab(Tab),
    MatrixRow(usize),
    MatrixCell(usize, usize),
    DiscoverResult(usize),
    AgentRow(usize),
    DoctorRow(usize),
    McpRow(usize),
    McpCell(usize, usize),
    HookRow(usize),
    HookCell(usize, usize),
    SubagentRow(usize),
    SubagentCell(usize, usize),
    RecipeRow(usize),
    RecipeCell(usize, usize),
}

#[derive(Debug, Clone, Copy)]
pub struct HitRegion {
    pub rect: Rect,
    pub action: HitAction,
}

#[derive(Debug, Default)]
pub struct HitMap {
    pub regions: Vec<HitRegion>,
    pub preview: Option<Rect>,
}

impl HitMap {
    pub fn clear(&mut self) {
        self.regions.clear();
        self.preview = None;
    }

    pub fn push(&mut self, rect: Rect, action: HitAction) {
        self.regions.push(HitRegion { rect, action });
    }
}

fn record_hit(app: &App, rect: Rect, action: HitAction) {
    app.hit_map.borrow_mut().push(rect, action);
}

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const ASCII_SPINNER_FRAMES: &[&str] = &["|", "/", "-", "\\"];

pub const MIN_TERMINAL_WIDTH: u16 = 60;
pub const MIN_TERMINAL_HEIGHT: u16 = 14;
const SIDE_BY_SIDE_MIN_WIDTH: u16 = 100;
const STACKED_PREVIEW_MIN_BODY_HEIGHT: u16 = 16;

fn spinner(app: &App) -> &'static str {
    let frames = if app.ascii_glyphs {
        ASCII_SPINNER_FRAMES
    } else {
        SPINNER_FRAMES
    };
    let idx = ((app.tick / 4) as usize) % frames.len();
    frames[idx]
}

fn input_cursor_parts(text: &str, cursor: usize) -> (String, String) {
    let byte = text
        .grapheme_indices(true)
        .nth(cursor)
        .map(|(idx, _)| idx)
        .unwrap_or(text.len());
    (text[..byte].to_string(), text[byte..].to_string())
}

fn display_width(text: &str) -> usize {
    Line::from(text).width()
}

fn truncate_end_ellipsis(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if display_width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let target = max_width - 1;
    let mut used = 0;
    for ch in text.chars() {
        let mut buf = [0u8; 4];
        let w = display_width(ch.encode_utf8(&mut buf));
        if used + w > target {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

fn pick_fitting_str<'a>(max_width: usize, candidates: &[&'a str]) -> &'a str {
    for &candidate in candidates {
        if display_width(candidate) <= max_width {
            return candidate;
        }
    }
    candidates.last().copied().unwrap_or("")
}

fn shorten_right_label(text: &str, max_width: usize) -> String {
    if display_width(text) <= max_width {
        return text.to_string();
    }
    // Only paths get the "…/basename" form; other labels (e.g. the conflict
    // count) are plainly truncated so they don't look like a path.
    let is_path = text.contains(['/', '\\']);
    if let Some(base) = is_path
        .then(|| text.rsplit(['/', '\\']).find(|segment| !segment.is_empty()))
        .flatten()
    {
        let compact = format!("…/{base}");
        if display_width(&compact) <= max_width {
            return compact;
        }
        return truncate_end_ellipsis(&compact, max_width);
    }
    truncate_end_ellipsis(text, max_width)
}

/// Where the preview pane goes, given the body area and whether the user has
/// asked for it.
struct PreviewSplit {
    grid: Rect,
    preview: Option<Rect>,
    /// Set when the preview is on but the body is too small to show it: a
    /// one-row strip under the grid for a hint explaining why.
    hidden_hint: Option<Rect>,
}

fn split_with_preview(area: Rect, preview_visible: bool) -> PreviewSplit {
    if !preview_visible {
        return PreviewSplit {
            grid: area,
            preview: None,
            hidden_hint: None,
        };
    }
    if area.width >= SIDE_BY_SIDE_MIN_WIDTH {
        let chunks = Layout::horizontal([Constraint::Percentage(62), Constraint::Percentage(38)])
            .split(area);
        PreviewSplit {
            grid: chunks[0],
            preview: Some(chunks[1]),
            hidden_hint: None,
        }
    } else if area.height >= STACKED_PREVIEW_MIN_BODY_HEIGHT {
        let rows =
            Layout::vertical([Constraint::Percentage(64), Constraint::Percentage(36)]).split(area);
        PreviewSplit {
            grid: rows[0],
            preview: Some(rows[1]),
            hidden_hint: None,
        }
    } else {
        let rows = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(area);
        PreviewSplit {
            grid: rows[0],
            preview: None,
            hidden_hint: Some(rows[1]),
        }
    }
}

fn preview_hidden_hint(width: usize) -> String {
    let min_rows = STACKED_PREVIEW_MIN_BODY_HEIGHT + 3;
    let full = format!(
        "Preview hidden: needs a terminal {min_rows}+ rows tall or {SIDE_BY_SIDE_MIN_WIDTH}+ columns wide · p: hide"
    );
    let medium =
        format!("Preview needs {min_rows}+ rows or {SIDE_BY_SIDE_MIN_WIDTH}+ cols · p: hide");
    let short = format!("Preview needs {min_rows}+ rows · p: hide");
    let candidates = [full.as_str(), medium.as_str(), short.as_str()];
    truncate_end_ellipsis(pick_fitting_str(width, &candidates), width)
}

fn render_preview_hidden_hint(frame: &mut Frame, area: Rect) {
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            preview_hidden_hint(area.width as usize),
            Style::default().fg(Color::DarkGray),
        ))),
        area,
    );
}

/// True when the terminal is below the minimum size and [`render`] shows only
/// the "too small" notice. The event loop mirrors this into
/// `App::terminal_too_small` so keys are not sent to screens nobody can see.
pub fn is_too_small(area: Rect) -> bool {
    area.width < MIN_TERMINAL_WIDTH || area.height < MIN_TERMINAL_HEIGHT
}

fn too_small_quit_hint(has_pending_changes: bool) -> &'static str {
    if has_pending_changes {
        "You have unapplied changes: make the terminal bigger to review them, or press Ctrl+C to quit without applying."
    } else {
        "Press q or Ctrl+C to quit."
    }
}

fn render_too_small(frame: &mut Frame, app: &App, area: Rect) {
    let lines = vec![
        Line::from(Span::styled(
            format!(
                "This window is too small — please make the terminal bigger (currently {}x{}, minimum {}x{}).",
                area.width, area.height, MIN_TERMINAL_WIDTH, MIN_TERMINAL_HEIGHT
            ),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            too_small_quit_hint(app.has_pending_changes()),
            Style::default().fg(Color::DarkGray),
        )),
    ];
    let paragraph = Paragraph::new(Text::from(lines))
        .alignment(Alignment::Center)
        .wrap(Wrap { trim: true });
    let content_h = paragraph
        .line_count(area.width.max(1))
        .min(area.height as usize) as u16;
    let top_pad = area.height.saturating_sub(content_h) / 2;
    let target = Rect {
        x: area.x,
        y: area.y + top_pad,
        width: area.width,
        height: area.height.saturating_sub(top_pad),
    };
    frame.render_widget(paragraph, target);
}

pub fn render(frame: &mut Frame, app: &App) {
    app.hit_map.borrow_mut().clear();
    let area = frame.area();
    if is_too_small(area) {
        render_too_small(frame, app, area);
        return;
    }
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(area);

    render_top_bar(frame, app, chunks[0]);
    render_tabs(frame, app, chunks[1]);
    match app.tab {
        Tab::Matrix => render_matrix_tab(frame, app, chunks[2]),
        Tab::Discover => render_discover_tab(frame, app, chunks[2]),
        Tab::Agents => render_agents_tab(frame, app, chunks[2]),
        Tab::Doctor => render_doctor_tab(frame, app, chunks[2]),
        Tab::Mcp => render_mcp_tab(frame, app, chunks[2]),
        Tab::Hooks => render_hooks_tab(frame, app, chunks[2]),
        Tab::Subagents => render_subagents_tab(frame, app, chunks[2]),
        Tab::Recipes => render_recipes_tab(frame, app, chunks[2]),
    }
    render_footer(frame, app, chunks[3]);

    if let Some(modal) = app.modal {
        render_modal(frame, app, modal, area);
    }
    if app.monochrome {
        apply_monochrome(frame);
    }
    if app.ascii_glyphs {
        apply_ascii_buffer(frame);
    }
}

/// Replaces leftover UI symbols/box-drawing characters with ASCII fallbacks in ASCII mode.
fn apply_ascii_buffer(frame: &mut Frame) {
    for cell in &mut frame.buffer_mut().content {
        let sym = cell.symbol();
        let mapped = match sym {
            "●" => "*",
            "◐" => "~",
            "⫘" => "+",
            "◇" => ">",
            "×" => "x",
            "⚠" => "!",
            "⊘" => "?",
            "○" => "-",
            "—" | "–" | "─" | "│" | "═" => "-",
            "┌" | "┐" | "└" | "┘" | "├" | "┤" | "┬" | "┴" | "┼" => "+",
            "▶" => ">",
            "◀" => "<",
            "•" => "*",
            "…" => ".",
            "↑" => "^",
            "↓" => "v",
            "→" => ">",
            "←" => "<",
            "▌" => "|",
            "·" => "-",
            s if SPINNER_FRAMES.contains(&s) => "|",
            _ => continue,
        };
        cell.set_symbol(mapped);
    }
}

/// Removes color from the rendered buffer when monochrome mode is enabled, preserving
/// state emphasis via text modifiers instead of hue.
fn apply_monochrome(frame: &mut Frame) {
    for cell in &mut frame.buffer_mut().content {
        let had_bg = !matches!(cell.bg, Color::Reset | Color::Black);
        let had_emphasis = !matches!(
            cell.fg,
            Color::Reset | Color::Black | Color::White | Color::Gray | Color::DarkGray
        );
        let originally_reversed = cell.modifier.contains(Modifier::REVERSED);
        cell.fg = Color::Reset;
        cell.bg = Color::Reset;
        if originally_reversed {
            cell.modifier.remove(Modifier::REVERSED);
            cell.modifier.insert(Modifier::BOLD | Modifier::UNDERLINED);
        } else if had_bg {
            cell.modifier.insert(Modifier::REVERSED);
        }
        if had_emphasis {
            cell.modifier.insert(Modifier::BOLD);
        }
    }
}

fn render_top_bar(frame: &mut Frame, app: &App, area: Rect) {
    let (scope_full, scope_short) = match app.scope {
        LedgerScope::Global => ("[G] Global".to_string(), "[G] Global".to_string()),
        LedgerScope::Project => {
            let name = app
                .workspace_root
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("workspace");
            (format!("[P] Project: {name}"), format!("[P] {name}"))
        }
    };
    let scope_style = match app.scope {
        LedgerScope::Global => Style::default()
            .fg(Color::Black)
            .bg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
        LedgerScope::Project => Style::default()
            .fg(Color::Black)
            .bg(Color::Green)
            .add_modifier(Modifier::BOLD),
    };

    let total_agents = app.all_agents.len();
    let syncing = app
        .all_agents
        .iter()
        .filter(|a| a.state.included_in_sync())
        .count();
    let not_synced = total_agents.saturating_sub(syncing);
    let agents_full = if not_synced == 0 {
        format!("{syncing} syncing")
    } else {
        format!("{syncing} syncing · {not_synced} not synced")
    };
    let agents_short = if not_synced == 0 {
        format!("{syncing} syncing")
    } else {
        format!("{syncing}/{total_agents} syncing")
    };

    let activity_full: Vec<String> = [
        (app.refreshing, "refreshing"),
        (app.applying, "applying"),
        (app.checking_updates, "checking updates"),
        (app.updating, "updating"),
        (app.initializing, "initializing"),
        (app.fixing_doctor, "repairing"),
    ]
    .into_iter()
    .filter(|&(active, _)| active)
    .map(|(_, label)| format!("{} {label}", spinner(app)))
    .collect();
    let activity_short: Vec<String> = [
        (app.refreshing, "refresh"),
        (app.applying, "apply"),
        (app.checking_updates, "check"),
        (app.updating, "update"),
        (app.initializing, "init"),
        (app.fixing_doctor, "fix"),
    ]
    .into_iter()
    .filter(|&(active, _)| active)
    .map(|(_, label)| format!("{} {label}", spinner(app)))
    .collect();

    let mode_full = if app.instant_apply {
        "[Instant] "
    } else {
        "[Staged] "
    };
    let mode_short = if app.instant_apply { "[I] " } else { "[S] " };
    let mode_style = if app.instant_apply {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::Yellow)
    };
    let badge_full = app.staged_badge_text();
    let badge_compact = app.staged_badge_text_compact();
    let (adds, updates, removes, conflicts) = app.staged_counts();
    let badge_style = if app.applying || app.refreshing || app.updating || app.initializing {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else if app.plan_error.is_some() || conflicts > 0 {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else if adds + updates + removes + conflicts == 0 {
        Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    };

    let total_w = area.width as usize;
    let update_note = if total_w >= 100 {
        app.update_status_short()
    } else if total_w >= MIN_TERMINAL_WIDTH as usize {
        app.update_status_compact()
    } else {
        None
    };
    let update_note_w = update_note.as_deref().map(display_width).unwrap_or(0);
    let middle_width = |agents: Option<&str>, acts: &[String]| -> usize {
        let mut w = agents.map(display_width).unwrap_or(0);
        for act in acts {
            if w > 0 {
                w += 2;
            }
            w += display_width(act);
        }
        if update_note_w > 0 {
            if w > 0 {
                w += 2;
            }
            w += update_note_w;
        }
        w
    };
    let combos: [(&str, Option<&str>, &[String], &str); 5] = [
        (&scope_full, Some(&agents_full), &activity_full, mode_full),
        (&scope_full, Some(&agents_short), &activity_full, mode_full),
        (&scope_short, Some(&agents_short), &activity_full, mode_full),
        (
            &scope_short,
            Some(&agents_short),
            &activity_short,
            mode_short,
        ),
        (
            &scope_short,
            if activity_short.is_empty() {
                Some(&agents_short)
            } else {
                None
            },
            &activity_short,
            mode_short,
        ),
    ];

    // Prefer the full badge, shrinking the left and middle first; only when no
    // layout fits does the badge drop to its compact form.
    let mut chosen = combos[4];
    let mut badge_text = badge_compact.clone();
    'pick: for badge in [&badge_full, &badge_compact] {
        for combo in combos {
            let lw = display_width(combo.0);
            let mw = middle_width(combo.1, combo.2);
            let rw = display_width(combo.3) + display_width(badge);
            if lw + 1 + mw + 1 + rw <= total_w {
                chosen = combo;
                badge_text = badge.clone();
                break 'pick;
            }
        }
    }

    let (raw_left, chosen_agents, chosen_acts, chosen_mode) = chosen;
    // Last resort: never let the badge squeeze the left label below 8 columns.
    let max_badge = total_w.saturating_sub(display_width(chosen_mode) + 8 + 2);
    let badge_text = truncate_end_ellipsis(&badge_text, max_badge);
    let right_w = (display_width(chosen_mode) + display_width(&badge_text)).min(total_w);
    let mid_needed = middle_width(chosen_agents, chosen_acts);
    let max_left = total_w.saturating_sub(right_w + mid_needed + 2).max(8);
    let left_text = truncate_end_ellipsis(raw_left, max_left);
    let left_w = display_width(&left_text).min(total_w) as u16;
    let right_w = right_w as u16;

    let chunks = Layout::horizontal([
        Constraint::Length(left_w),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(right_w),
    ])
    .split(area);

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(left_text, scope_style))),
        chunks[0],
    );

    let mut middle = Vec::new();
    if let Some(agents) = chosen_agents {
        middle.push(Span::styled(
            agents.to_string(),
            Style::default().fg(Color::Gray),
        ));
    }
    for act in chosen_acts {
        if !middle.is_empty() {
            middle.push(Span::raw("  "));
        }
        middle.push(Span::styled(
            act.clone(),
            Style::default().fg(Color::Yellow),
        ));
    }
    if let Some(note) = update_note {
        if !middle.is_empty() {
            middle.push(Span::raw("  "));
        }
        let style = if app.update_check_error.is_some() {
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        middle.push(Span::styled(note, style));
    }
    frame.render_widget(Paragraph::new(Line::from(middle)), chunks[2]);

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(chosen_mode, mode_style),
            Span::styled(badge_text, badge_style),
        ]))
        .alignment(Alignment::Right),
        chunks[4],
    );
}

fn render_tabs(frame: &mut Frame, app: &App, area: Rect) {
    let doctor_issues = app
        .doctor
        .as_ref()
        .map(|d| {
            d.diagnostics
                .iter()
                .filter(|diag| {
                    !diag.fixed
                        && matches!(
                            diag.severity,
                            DiagnosticSeverity::Error | DiagnosticSeverity::Warning
                        )
                })
                .count()
        })
        .unwrap_or(0);
    let update_count = app.update_available.len();
    let subagent_update_count = app.update_available_subagents.len();

    let tab_specs: Vec<(Tab, &str, String, String)> = Tab::ALL
        .iter()
        .map(|&tab| {
            let (num, full_base, short_base) = match tab {
                Tab::Matrix => ("1", "Matrix", "Mat"),
                Tab::Discover => ("2", "Discover", "Disc"),
                Tab::Agents => ("3", "Agents", "Agnt"),
                Tab::Doctor => ("4", "Doctor", "Doc"),
                Tab::Mcp => ("5", "MCP", "MCP"),
                Tab::Hooks => ("6", "Hooks", "Hook"),
                Tab::Subagents => ("7", "Subagents", "Sub"),
                Tab::Recipes => ("8", "Recipes", "Rcp"),
            };
            let full = match tab {
                Tab::Matrix if update_count > 0 => format!("{full_base} ↑{update_count}"),
                Tab::Subagents if subagent_update_count > 0 => {
                    format!("{full_base} ↑{subagent_update_count}")
                }
                Tab::Doctor if doctor_issues > 0 => format!("{full_base} ({doctor_issues})"),
                _ => full_base.to_string(),
            };
            let short = match tab {
                Tab::Matrix if update_count > 0 => format!("{short_base}↑{update_count}"),
                Tab::Subagents if subagent_update_count > 0 => {
                    format!("{short_base}↑{subagent_update_count}")
                }
                Tab::Doctor if doctor_issues > 0 => format!("{short_base}({doctor_issues})"),
                _ => short_base.to_string(),
            };
            (tab, num, full, short)
        })
        .collect();

    let build_spans = |mode: u8| -> (Vec<Span<'static>>, usize, Vec<(usize, usize, Tab)>) {
        let sep = if mode <= 1 { "  " } else { " " };
        let mut spans = Vec::new();
        let mut total_width = 0usize;
        let mut ranges = Vec::new();
        for (idx, (tab, num, full, short)) in tab_specs.iter().enumerate() {
            let text = match mode {
                0 => format!(" {num}: {full} "),
                1 => format!("{num}: {full}"),
                2 => format!("{num}: {full}"),
                3 => format!("{num}:{full}"),
                _ => format!("{num}:{short}"),
            };
            let active = app.tab == *tab;
            let style = if active {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else if *tab == Tab::Doctor && doctor_issues > 0 {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default().fg(Color::Gray)
            };
            if idx > 0 {
                total_width += sep.len();
                spans.push(Span::raw(sep));
            }
            let width = display_width(&text);
            ranges.push((total_width, width, *tab));
            total_width += width;
            spans.push(Span::styled(text, style));
        }
        (spans, total_width, ranges)
    };

    let avail = area.width as usize;
    let mut chosen_spans = Vec::new();
    let mut chosen_ranges = Vec::new();
    for mode in 0..=4 {
        let (spans, width, ranges) = build_spans(mode);
        chosen_spans = spans;
        chosen_ranges = ranges;
        if width <= avail {
            break;
        }
    }
    frame.render_widget(Paragraph::new(Line::from(chosen_spans)), area);
    for (start, width, tab) in chosen_ranges {
        if start < avail {
            let clipped = width.min(avail - start) as u16;
            record_hit(
                app,
                Rect {
                    x: area.x + start as u16,
                    y: area.y,
                    width: clipped,
                    height: 1,
                },
                HitAction::Tab(tab),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Matrix tab (unified 2-pane layout: Skills x Agents | Preview)
// ---------------------------------------------------------------------------

fn render_matrix_tab(frame: &mut Frame, app: &App, area: Rect) {
    let split = split_with_preview(area, app.preview_visible);
    render_matrix_grid(frame, app, split.grid);
    if let Some(p_area) = split.preview {
        render_preview(frame, app, p_area);
    }
    if let Some(hint_area) = split.hidden_hint {
        render_preview_hidden_hint(frame, hint_area);
    }
}

fn render_no_agents_state(frame: &mut Frame, app: &App, area: Rect) {
    let supported: Vec<&str> = app
        .status
        .as_ref()
        .map(|s| {
            s.agents
                .iter()
                .map(|a| a.descriptor.name.as_str())
                .collect()
        })
        .unwrap_or_default();
    let mut lines = vec![
        Line::from(Span::styled(
            "No supported agents detected.",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(
            "Items are saved in your manifest, but nothing is deployed until an agent is detected or pinned.",
        ),
    ];
    if !supported.is_empty() {
        lines.push(Line::from(format!(
            "Supported agents: {}",
            supported.join(", ")
        )));
    }
    lines.push(Line::from(Span::styled(
        "Install a supported agent and press 'r' to re-scan, or open Agents (3) and press 'a' then 'p' to pin one.",
        Style::default().fg(Color::DarkGray),
    )));
    if app.workspace_root.is_none() {
        lines.push(Line::from(Span::styled(
            "Or run `skm` inside a project: agents with a folder there (e.g. .claude/) are shown too.",
            Style::default().fg(Color::DarkGray),
        )));
    }
    frame.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: true }),
        area,
    );
}

fn badge_style(badge: &str) -> Style {
    match badge {
        "local" => Style::default().fg(Color::Green),
        "preset" => Style::default().fg(Color::Yellow),
        "reg" => Style::default().fg(Color::Magenta),
        _ => Style::default().fg(Color::Cyan),
    }
}

fn table_column_rects(
    x: u16,
    total_width: u16,
    min_first: u16,
    agent_widths: &[u16],
    spacing: u16,
) -> Vec<(u16, u16)> {
    let mut constraints = vec![Constraint::Min(min_first)];
    constraints.extend(agent_widths.iter().map(|w| Constraint::Length(*w)));
    let cols = Layout::horizontal(constraints)
        .flex(Flex::Start)
        .spacing(spacing)
        .split(Rect {
            x,
            y: 0,
            width: total_width,
            height: 1,
        });
    cols.iter().skip(1).map(|r| (r.x, r.width)).collect()
}

fn matrix_legend_text(app: &App, width: usize) -> &'static str {
    if app.ascii_glyphs {
        pick_fitting_str(
            width,
            &[
                "* linked  ~ copied  + shared  > pending  x remove  ! conflict  - off",
                "* link  ~ copy  + shared  > pend  x del  ! conf  - off",
                "* L ~ C + S > P x R ! X - off",
            ],
        )
    } else {
        pick_fitting_str(
            width,
            &[
                "● linked  ◐ copy  ⫘ shared  ◇ pending  × remove  ⚠ conflict  ○ off",
                "● link  ◐ copy  ⫘ shared  ◇ pend  × del  ⚠ conf  ○ off",
                "● link ◐ copy ⫘ shr ◇ + × - ⚠ ! ○ off",
            ],
        )
    }
}

fn render_matrix_grid(frame: &mut Frame, app: &App, area: Rect) {
    let rows_data = app.filtered_skill_rows();
    let total = app.matrix_skill_rows().len();
    let title = format!(" Skills × Agents ({}/{}) ", rows_data.len(), total);
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 {
        return;
    }
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(inner);

    let filter_line = if app.filter_editing {
        let (before, after) = input_cursor_parts(&app.filter, app.filter_cursor);
        Line::from(vec![
            Span::styled(
                "Filter: ",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(before),
            Span::styled("▌", Style::default().fg(Color::Yellow)),
            Span::raw(after),
        ])
    } else if !app.filter.is_empty() {
        Line::from(vec![
            Span::styled("Filter: ", Style::default().fg(Color::Yellow)),
            Span::raw(app.filter.clone()),
            Span::styled("  (Esc clears)", Style::default().fg(Color::DarkGray)),
        ])
    } else {
        let hint = pick_fitting_str(
            chunks[0].width as usize,
            &[
                "e open · / filter · + add skill · Space toggle · a all · d remove · m mode",
                "e open · / filter · + add · Space toggle · a all · d remove",
                "e open · / filter · + add · Space toggle",
            ],
        );
        Line::from(Span::styled(hint, Style::default().fg(Color::DarkGray)))
    };
    frame.render_widget(Paragraph::new(filter_line), chunks[0]);

    let visible = app.visible_agents();
    if visible.is_empty() {
        render_no_agents_state(frame, app, chunks[1]);
        return;
    }

    let mut header_cells = vec![ratatui::widgets::Cell::from("Skill")];
    let mut has_repo_badge = false;
    let mut label_widths: Vec<u16> = Vec::new();
    for (col_idx, agent) in visible.iter().enumerate() {
        let is_focused_col = col_idx == app.selected_agent;
        let focus_mod = if is_focused_col {
            Modifier::UNDERLINED
        } else {
            Modifier::empty()
        };
        match agent.state {
            skm_core::agents::AgentState::Pinned => {
                let label = format!("{}*", agent.id());
                label_widths.push(label.chars().count() as u16);
                header_cells.push(ratatui::widgets::Cell::from(Span::styled(
                    label,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD | focus_mod),
                )));
            }
            skm_core::agents::AgentState::ProjectVisible => {
                has_repo_badge = true;
                let id = agent.id().to_string();
                let width = id.chars().count().max("[repo]".len()) as u16;
                label_widths.push(width);
                header_cells.push(ratatui::widgets::Cell::from(Text::from(vec![
                    Line::from(Span::styled(
                        id,
                        Style::default().fg(Color::DarkGray).add_modifier(focus_mod),
                    )),
                    Line::from(Span::styled("[repo]", Style::default().fg(Color::DarkGray))),
                ])));
            }
            _ => {
                let id = agent.id().to_string();
                label_widths.push(id.chars().count() as u16);
                header_cells.push(ratatui::widgets::Cell::from(Span::styled(
                    id,
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD | focus_mod),
                )));
            }
        }
    }
    let header_height = if has_repo_badge { 2 } else { 1 };
    let header = Row::new(header_cells)
        .height(header_height)
        .style(Style::default().add_modifier(Modifier::BOLD));

    let agent_widths: Vec<u16> = label_widths.iter().map(|w| (*w).max(3)).collect();
    let mut widths = vec![Constraint::Min(18)];
    for width in &agent_widths {
        widths.push(Constraint::Length(*width));
    }

    if rows_data.is_empty() {
        let empty_chunks =
            Layout::vertical([Constraint::Length(header_height), Constraint::Min(1)])
                .split(chunks[1]);
        let empty_table = Table::new(Vec::<Row>::new(), widths)
            .header(header)
            .column_spacing(1);
        frame.render_widget(empty_table, empty_chunks[0]);

        let msg = if total == 0 {
            if app.workspace_root.is_none() {
                "\nNo skills configured yet.\nPress + (or 2) to add a skill, or g to initialize skm.toml in this folder."
            } else {
                "\nNo skills configured yet.\nPress + (or 2) to search registries or paste an owner/repo or URL."
            }
        } else {
            "\nNo skills match the filter."
        };
        frame.render_widget(
            Paragraph::new(msg)
                .style(Style::default().fg(Color::DarkGray))
                .wrap(Wrap { trim: true }),
            empty_chunks[1],
        );
        let legend_text = matrix_legend_text(app, chunks[2].width as usize);
        let legend = Line::from(vec![Span::styled(
            legend_text,
            Style::default().fg(Color::DarkGray),
        )]);
        frame.render_widget(Paragraph::new(legend), chunks[2]);
        return;
    }

    let max_rows = (chunks[1].height as usize).saturating_sub(header_height as usize);
    let start = if rows_data.len() > max_rows && max_rows > 0 {
        let sel = app.selected_skill.min(rows_data.len() - 1);
        sel.saturating_sub(max_rows.saturating_sub(1))
    } else {
        0
    };
    let end = (start + max_rows.max(1)).min(rows_data.len());
    let matrix_cols = table_column_rects(chunks[1].x, chunks[1].width, 18, &agent_widths, 1);
    let mut table_rows = Vec::new();
    for (idx, row) in rows_data
        .iter()
        .enumerate()
        .skip(start)
        .take(end.saturating_sub(start))
    {
        let row_y = chunks[1].y + header_height + (idx - start) as u16;
        if row_y < chunks[1].y + chunks[1].height {
            record_hit(
                app,
                Rect {
                    x: chunks[1].x,
                    y: row_y,
                    width: chunks[1].width,
                    height: 1,
                },
                HitAction::MatrixRow(idx),
            );
            for (col_idx, (col_x, col_w)) in matrix_cols.iter().enumerate() {
                record_hit(
                    app,
                    Rect {
                        x: *col_x,
                        y: row_y,
                        width: *col_w,
                        height: 1,
                    },
                    HitAction::MatrixCell(idx, col_idx),
                );
            }
        }
        let mut name_spans = vec![
            Span::styled(
                row.skill_id.clone(),
                Style::default().add_modifier(if row.is_removed {
                    Modifier::BOLD | Modifier::CROSSED_OUT
                } else {
                    Modifier::BOLD
                }),
            ),
            Span::raw(" "),
            Span::styled(format!("[{}]", row.badge), badge_style(&row.badge)),
        ];
        if row.update_available {
            name_spans.push(Span::styled(
                " ↑",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        }
        if row.is_removed {
            name_spans.push(Span::styled(" ×", Style::default().fg(Color::Red)));
        }
        let mut cells = vec![ratatui::widgets::Cell::from(Line::from(name_spans))];
        for (col_idx, agent) in visible.iter().enumerate() {
            let base = row
                .cells
                .get(agent.id())
                .copied()
                .unwrap_or(skm_core::engine::CellStatus::Off);
            let glyph = app.cell_glyph_with_base(&row.skill_id, agent.id(), base);
            let mut style = glyph_style(glyph);
            if idx == app.selected_skill && col_idx == app.selected_agent {
                style = style.add_modifier(Modifier::REVERSED);
            }
            cells.push(ratatui::widgets::Cell::from(
                Line::from(Span::styled(
                    glyph.symbol_for(app.ascii_glyphs).to_string(),
                    style,
                ))
                .centered(),
            ));
        }
        let mut table_row = Row::new(cells);
        if idx == app.selected_skill {
            table_row = table_row.style(Style::default().bg(Color::DarkGray));
        }
        table_rows.push(table_row);
    }

    let table = Table::new(table_rows, widths)
        .header(header)
        .column_spacing(1);
    frame.render_widget(table, chunks[1]);

    let legend_text = matrix_legend_text(app, chunks[2].width as usize);
    let legend = Line::from(vec![Span::styled(
        legend_text,
        Style::default().fg(Color::DarkGray),
    )]);
    frame.render_widget(Paragraph::new(legend), chunks[2]);
}

fn glyph_style(glyph: CellGlyph) -> Style {
    match glyph {
        CellGlyph::Linked => Style::default()
            .fg(Color::Green)
            .add_modifier(Modifier::BOLD),
        CellGlyph::Copied => Style::default().fg(Color::Cyan),
        CellGlyph::InheritedShared => Style::default().fg(Color::Yellow),
        CellGlyph::StagedAdd => Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
        CellGlyph::StagedRemove => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        CellGlyph::Conflict => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        CellGlyph::Off => Style::default().fg(Color::DarkGray),
    }
}

/// Turns a Git source spec (`github:owner/repo@ref`, bare `owner/repo`, GitHub/GitLab
/// web URLs) into a browsable https URL. Anything else (SSH, arbitrary Git URLs) is shown as-is.
fn format_readable_source(raw: &str) -> String {
    let parsed = skm_core::git::parse_source_shorthand(raw);
    let (host, repo) = if let Some(r) = parsed.source.strip_prefix("github:") {
        ("github.com", r)
    } else if let Some(r) = parsed.source.strip_prefix("gitlab:") {
        ("gitlab.com", r)
    } else {
        return raw.to_string();
    };
    let repo = repo.trim_matches('/').trim_end_matches(".git");
    let mut url = format!("https://{host}/{repo}");
    if let Some(ref_name) = &parsed.ref_name {
        url.push_str(if host == "gitlab.com" {
            "/-/tree/"
        } else {
            "/tree/"
        });
        url.push_str(ref_name);
        if let Some(sub) = &parsed.subpath {
            url.push('/');
            url.push_str(sub);
        }
    }
    url
}

fn render_scrollable_preview(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    base_title: &str,
    lines: Vec<Line<'static>>,
) {
    app.hit_map.borrow_mut().preview = Some(area);
    let probe_block = Block::bordered();
    let inner = probe_block.inner(area);
    let paragraph = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
    let total_lines = paragraph.line_count(inner.width).min(u16::MAX as usize) as u16;
    let max_scroll = total_lines.saturating_sub(inner.height);
    app.preview_max_scroll.set(max_scroll);
    let scroll = app.preview_scroll.min(max_scroll);
    let title = if max_scroll > 0 {
        let first = scroll + 1;
        let last = (scroll + inner.height).min(total_lines);
        format!(" {base_title} [{first}-{last}/{total_lines}] (PgUp/PgDn) ")
    } else {
        format!(" {base_title} ")
    };
    let block = Block::bordered().title(title);
    frame.render_widget(block, area);
    frame.render_widget(paragraph.scroll((scroll, 0)), inner);
}

fn render_preview(frame: &mut Frame, app: &App, area: Rect) {
    use skm_core::registry::{sanitize_remote_text, sanitize_terminal_multiline};
    let Some(row) = app.selected_skill_row() else {
        render_scrollable_preview(
            frame,
            app,
            area,
            "Preview (p)",
            vec![Line::from(Span::styled(
                "No skill selected.",
                Style::default().fg(Color::DarkGray),
            ))],
        );
        return;
    };
    let detail = app.details.get(&row.skill_id);
    let mut lines: Vec<Line> = Vec::new();

    // 1. Lead with human-facing name
    let display_name_raw = detail
        .and_then(|d| d.frontmatter_name.as_deref())
        .filter(|n| !n.trim().is_empty())
        .unwrap_or(&row.skill_id);
    let display_name = sanitize_terminal_multiline(display_name_raw).replace(['\n', '\r'], " ");
    let mut title_spans = vec![Span::styled(
        display_name.to_string(),
        Style::default().add_modifier(Modifier::BOLD),
    )];
    if display_name != row.skill_id {
        title_spans.push(Span::styled(
            format!(" ({})", row.skill_id),
            Style::default().fg(Color::DarkGray),
        ));
    }
    if row.is_removed {
        title_spans.push(Span::styled(
            " (staged removal)",
            Style::default().fg(Color::Red),
        ));
    }
    lines.push(Line::from(title_spans));

    // 2. Description immediately under the title
    if let Some(d) = detail {
        if let Some(err) = &d.parse_error {
            lines.push(Line::from(Span::styled(
                format!("frontmatter error: {}", sanitize_remote_text(err)),
                Style::default().fg(Color::Red),
            )));
        } else if let Some(desc) = &d.frontmatter_description
            && !desc.trim().is_empty()
        {
            lines.push(Line::from(
                sanitize_terminal_multiline(desc).replace(['\n', '\r'], " "),
            ));
        }
    }

    if let Some(agent_id) = app.selected_agent_id() {
        let glyph = app.display_cell(&row.skill_id, &agent_id);
        lines.push(Line::from(Span::styled(
            format!(
                "selected cell ({agent_id}): {} {}",
                glyph.symbol_for(app.ascii_glyphs),
                glyph.label()
            ),
            Style::default().fg(Color::Gray),
        )));
    }

    // 3. Plain-language origin + readable source. Follows the same precedence as the
    // matrix badge (path → local, then preset, then registry, then git) so the two agree.
    let origin_label = match detail {
        Some(d) => {
            let via_preset = d
                .from_preset
                .as_deref()
                .map(|p| format!(" (via preset: {})", sanitize_remote_text(p)))
                .unwrap_or_default();
            match d.source_badge.as_str() {
                "local" => Some((format!("local skill{via_preset}"), Color::Green)),
                "preset" => Some((
                    match &d.from_preset {
                        Some(p) => format!("from preset: {}", sanitize_remote_text(p)),
                        None => "from preset".to_string(),
                    },
                    Color::Magenta,
                )),
                "reg" => Some((
                    match &d.registry_id {
                        Some(reg) => format!("from registry: {}", sanitize_remote_text(reg)),
                        None => "from registry".to_string(),
                    },
                    Color::Cyan,
                )),
                _ => Some(("from git".to_string(), Color::Blue)),
            }
        }
        // Without details we only know about a preset for sure; don't guess the rest.
        None => row.from_preset.as_ref().map(|p| {
            (
                format!("from preset: {}", sanitize_remote_text(p)),
                Color::Magenta,
            )
        }),
    };
    if let Some((label, color)) = origin_label {
        lines.push(Line::from(Span::styled(label, Style::default().fg(color))));
    }
    if let Some(d) = detail {
        if let Some(origin) = &d.source_hint {
            // Local paths are shown verbatim; `parse_source_shorthand` would otherwise
            // mistake a two-segment relative path like `skills/foo` for `owner/repo`.
            let readable = if d.source_badge == "local" {
                origin.clone()
            } else {
                format_readable_source(origin)
            };
            lines.push(Line::from(Span::styled(
                format!("source: {}", sanitize_remote_text(&readable)),
                Style::default().fg(Color::Gray),
            )));
        }
        if d.is_local_override {
            lines.push(Line::from(Span::styled(
                "local override from skm.local.toml",
                Style::default().fg(Color::Magenta),
            )));
        }
    }

    // 4. Active cell conflict (keep visible near top when relevant)
    if let Some(agent_id) = app.selected_agent_id()
        && let Some((reason, target, conflict_key)) = app.cell_conflict(&row.skill_id, &agent_id)
    {
        let resolution = app.resolution_for(&conflict_key);
        let res_label = match resolution {
            ConflictResolution::Adopt => "Adopt",
            ConflictResolution::Replace => "Replace",
            ConflictResolution::Skip => "Skip",
        };
        lines.push(Line::from(Span::styled(
            format!("Conflict ({agent_id}): {reason}"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(Span::styled(
            format!(
                "target: {}",
                sanitize_remote_text(&target.display().to_string())
            ),
            Style::default().fg(Color::Red),
        )));
        lines.push(Line::from(Span::styled(
            format!("resolution: {res_label} (press s to review)"),
            Style::default().fg(Color::Yellow),
        )));
    } else if let Some(agent_id) = app.selected_agent_id()
        && app.display_cell(&row.skill_id, &agent_id) == CellGlyph::Conflict
    {
        lines.push(Line::from(Span::styled(
            format!("Conflict on {agent_id}: broken or drifted managed target"),
            Style::default().fg(Color::Red),
        )));
    }

    // 5. Store & lock details. Kept above the SKILL.md body so they stay visible without
    // scrolling past the (now scrollable) body.
    if let Some(d) = detail {
        if let Some(store) = &d.store_path {
            lines.push(Line::from(Span::styled(
                format!(
                    "store: {}",
                    sanitize_remote_text(&store.display().to_string())
                ),
                Style::default().fg(Color::DarkGray),
            )));
        } else if row.badge == "local" {
            lines.push(Line::from(Span::styled(
                "store: (local direct — not snapshotted)",
                Style::default().fg(Color::DarkGray),
            )));
        } else {
            lines.push(Line::from(Span::styled(
                "store: (not materialized yet)",
                Style::default().fg(Color::DarkGray),
            )));
        }
    }
    match &row.locked_commit {
        Some(commit) => lines.push(Line::from(vec![
            Span::styled("lock: ", Style::default().fg(Color::DarkGray)),
            Span::styled(commit.clone(), Style::default().fg(Color::Gray)),
        ])),
        None => lines.push(Line::from(Span::styled(
            "lock: (unlocked)",
            Style::default().fg(Color::Yellow),
        ))),
    }

    // 6. SKILL.md body
    lines.push(Line::from(Span::styled(
        "── SKILL.md ──",
        Style::default().fg(Color::DarkGray),
    )));
    match detail {
        None => lines.push(Line::from(Span::styled(
            "(no preview details; press r to refresh)",
            Style::default().fg(Color::DarkGray),
        ))),
        Some(d) => {
            if let Some(body) = &d.body
                && !body.trim().is_empty()
            {
                let clean_body = sanitize_terminal_multiline(body);
                for line in clean_body.lines() {
                    if line.starts_with('#') {
                        lines.push(Line::from(Span::styled(
                            line.to_string(),
                            Style::default().add_modifier(Modifier::BOLD),
                        )));
                    } else if line.starts_with("```") {
                        lines.push(Line::from(Span::styled(
                            line.to_string(),
                            Style::default().fg(Color::DarkGray),
                        )));
                    } else {
                        lines.push(Line::from(line.to_string()));
                    }
                }
            } else if d.parse_error.is_none() && d.skill_md_raw.is_none() {
                lines.push(Line::from(Span::styled(
                    "(SKILL.md not materialized yet — apply sync to fetch)",
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
    }

    render_scrollable_preview(frame, app, area, "Preview (p)", lines);
}

// ---------------------------------------------------------------------------
// Discover tab
// ---------------------------------------------------------------------------

fn render_discover_tab(frame: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(1),
        Constraint::Length(4),
    ])
    .split(area);
    let body_split = split_with_preview(chunks[1], app.preview_visible);
    let results_area = body_split.grid;

    let search_focused = app.discover.focus == DiscoverFocus::Search;
    let search_title = if area.width >= 76 {
        " Search registries or paste owner/repo · GitHub URL · ./path · preset:<url> "
    } else {
        " Search registries or paste URL / ./path "
    };
    let search_block = Block::bordered()
        .title(search_title)
        .border_style(focus_border(search_focused));
    let (query_before, query_after) = if search_focused {
        input_cursor_parts(&app.discover.query, app.discover.query_cursor)
    } else {
        (app.discover.query.clone(), String::new())
    };
    let query_line = Line::from(vec![
        Span::styled("Add / Search: ", Style::default().fg(Color::Gray)),
        Span::raw(query_before),
        if search_focused {
            Span::styled("▌", Style::default().fg(Color::Yellow))
        } else {
            Span::raw("")
        },
        Span::raw(query_after),
    ]);
    frame.render_widget(Paragraph::new(query_line).block(search_block), chunks[0]);

    let mut results_title = format!(" Results ({}) ", app.discover.results.len());
    if app.discover.search_loading {
        results_title = format!(" Results — {} searching… ", spinner(app));
    }
    if app.discover.source_loading {
        results_title = format!(" Results — {} discovering… ", spinner(app));
    }
    if app.discover.add_loading {
        results_title = format!(" Results — {} adding… ", spinner(app));
    }
    let results_block = Block::bordered().title(results_title);
    let results_inner = results_block.inner(results_area);
    frame.render_widget(results_block, results_area);
    if let Some(err) = &app.discover.search_error {
        frame.render_widget(
            Paragraph::new(format!("Search error: {err}"))
                .style(Style::default().fg(Color::Red))
                .wrap(Wrap { trim: true }),
            results_inner,
        );
    } else if app.discover.search_loading && app.discover.results.is_empty() {
        frame.render_widget(
            Paragraph::new(format!("{} Searching enabled registries…", spinner(app)))
                .style(Style::default().fg(Color::Yellow)),
            results_inner,
        );
    } else if app.discover.results.is_empty() {
        let community_line = if app.discover.public_index_enabled {
            "public community index (skills.sh): enabled"
        } else {
            "public community index (skills.sh): disabled"
        };
        let team_line = if app.discover.team_catalogs.is_empty() {
            "team/private catalogs: none configured".to_string()
        } else {
            format!(
                "team/private catalogs: {}",
                skm_core::registry::sanitize_remote_text(&app.discover.team_catalogs.join(", "))
            )
        };
        let presets_line = if app.discover.presets.is_empty() {
            "installed presets: none (add with `skm add --preset <url>`)".to_string()
        } else {
            format!(
                "installed presets: {} (manage with `skm preset list/remove`)",
                skm_core::registry::sanitize_remote_text(&app.discover.presets.join(", "))
            )
        };
        let empty = format!(
            "Starter searches (examples, run against enabled sources): pdf · code-review · frontend-design · testing\n\
             Featured public repo example (direct Git source): anthropics/skills\n\
             Enabled sources: {community_line}; {team_line}\n\
             {presets_line}\n\
             Ctrl+g toggles the public index. Or paste a source: https://github.com/owner/repo · ./local-skill · preset:<url>\n\
             Type a keyword and press Enter, or Esc (when empty) to return to Matrix."
        );
        frame.render_widget(
            Paragraph::new(empty)
                .style(Style::default().fg(Color::DarkGray))
                .wrap(Wrap { trim: true }),
            results_inner,
        );
    } else {
        let items: Vec<ListItem> = app
            .discover
            .results
            .iter()
            .map(|hit| {
                let e = &hit.entry;
                let provider = skm_core::registry::sanitize_remote_text(&hit.provider_id);
                let id = skm_core::registry::sanitize_remote_text(&e.id);
                let name = skm_core::registry::sanitize_remote_text(&e.name);
                let leaf = id.rsplit('/').next().unwrap_or(&id);
                let mut spans = vec![
                    Span::styled(format!("{provider} "), Style::default().fg(Color::Magenta)),
                    Span::styled(id.clone(), Style::default().add_modifier(Modifier::BOLD)),
                ];
                if !name.is_empty() && !name.eq_ignore_ascii_case(leaf) && name != id {
                    spans.push(Span::styled(
                        format!(" — {name}"),
                        Style::default().fg(Color::Cyan),
                    ));
                }
                if let Some(marker) = e.trust_marker() {
                    let color = if marker == "official" {
                        Color::Cyan
                    } else {
                        Color::Green
                    };
                    spans.push(Span::styled(
                        format!("  [{marker}]"),
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ));
                }
                if let Some(installs) = e.installs {
                    spans.push(Span::styled(
                        format!("  [{}]", skm_core::registry::format_install_count(installs)),
                        Style::default().fg(Color::Green),
                    ));
                }
                if let Some(desc) = e
                    .description
                    .as_deref()
                    .map(skm_core::registry::sanitize_remote_text)
                    .filter(|d| !d.is_empty())
                {
                    spans.push(Span::styled(
                        format!("  {desc}"),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
                ListItem::new(Line::from(spans))
            })
            .collect();
        let selected = if app.discover.results.is_empty() {
            None
        } else {
            Some(
                app.discover
                    .selected_result
                    .min(app.discover.results.len() - 1),
            )
        };
        let list =
            List::new(items).highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        let mut state = ListState::default().with_selected(selected);
        frame.render_stateful_widget(list, results_inner, &mut state);
        let offset = state.offset();
        let visible_count = app
            .discover
            .results
            .len()
            .saturating_sub(offset)
            .min(results_inner.height as usize);
        for row_idx in 0..visible_count {
            let row_y = results_inner.y.saturating_add(row_idx as u16);
            record_hit(
                app,
                Rect {
                    x: results_inner.x,
                    y: row_y,
                    width: results_inner.width,
                    height: 1,
                },
                HitAction::DiscoverResult(offset + row_idx),
            );
        }
    }

    let source_focused = app.discover.focus == DiscoverFocus::Source;
    let source_block = Block::bordered()
        .title(" Direct Git URL / Local Path (Ctrl+u) ")
        .border_style(focus_border(source_focused));
    let (source_before, source_after) = if source_focused {
        input_cursor_parts(&app.discover.source_input, app.discover.source_cursor)
    } else {
        (app.discover.source_input.clone(), String::new())
    };
    let mut source_spans = vec![
        Span::styled("Source: ", Style::default().fg(Color::Gray)),
        Span::raw(source_before),
        if source_focused {
            Span::styled("▌", Style::default().fg(Color::Yellow))
        } else {
            Span::raw("")
        },
        Span::raw(source_after),
    ];
    if app.discover.source_loading {
        source_spans.push(Span::styled(
            format!("  {} discovering…", spinner(app)),
            Style::default().fg(Color::Yellow),
        ));
    }
    let mut source_lines = vec![Line::from(source_spans)];
    if let Some(err) = &app.discover.source_error {
        source_lines.push(Line::from(Span::styled(
            format!("Error: {err}"),
            Style::default().fg(Color::Red),
        )));
    } else {
        source_lines.push(Line::from(Span::styled(
            "Enter discovers skills; prefix `preset:<git-url>` adds a team preset bundle.",
            Style::default().fg(Color::DarkGray),
        )));
    }
    frame.render_widget(
        Paragraph::new(Text::from(source_lines)).block(source_block),
        chunks[2],
    );
    if let Some(preview_area) = body_split.preview {
        render_discover_preview(frame, app, preview_area);
    }
    if let Some(hint_area) = body_split.hidden_hint {
        render_preview_hidden_hint(frame, hint_area);
    }
}

fn render_discover_preview(frame: &mut Frame, app: &App, area: Rect) {
    use skm_core::registry::sanitize_remote_text;
    let block = Block::bordered().title(" Skill Preview (Ctrl+P) ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let Some(hit) = app.discover.results.get(
        app.discover
            .selected_result
            .min(app.discover.results.len().saturating_sub(1)),
    ) else {
        frame.render_widget(
            Paragraph::new(
                "No result selected.\nPick a starter search or type a keyword; metadata and SKILL.md preview appear here before installing.",
            )
            .style(Style::default().fg(Color::DarkGray))
            .wrap(Wrap { trim: true }),
            inner,
        );
        return;
    };
    let e = &hit.entry;
    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                sanitize_remote_text(&e.name),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            if let Some(marker) = e.trust_marker() {
                Span::styled(
                    format!("  [{marker}]"),
                    Style::default()
                        .fg(if marker == "official" {
                            Color::Cyan
                        } else {
                            Color::Green
                        })
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                Span::raw("")
            },
        ]),
        Line::from(Span::styled(
            format!("id: {}", sanitize_remote_text(&e.id)),
            Style::default().fg(Color::Gray),
        )),
        Line::from(Span::styled(
            format!("provider: {}", sanitize_remote_text(&hit.provider_id)),
            Style::default().fg(Color::Magenta),
        )),
    ];
    if let Some(author) = e.display_author() {
        lines.push(Line::from(Span::styled(
            format!("author: {}", sanitize_remote_text(&author)),
            Style::default().fg(Color::Gray),
        )));
    }
    lines.push(Line::from(Span::styled(
        format!(
            "source: {}",
            sanitize_remote_text(&format_readable_source(&e.source))
        ),
        Style::default().fg(Color::Gray),
    )));
    if let Some(desc) = e
        .description
        .as_deref()
        .map(sanitize_remote_text)
        .filter(|d| !d.is_empty())
    {
        for line in wrap_text_lines(&desc, inner.width.saturating_sub(2) as usize, 4) {
            lines.push(Line::from(line));
        }
    }
    if app.discover.preview_loading {
        lines.push(Line::from(Span::styled(
            "Loading SKILL.md preview…",
            Style::default().fg(Color::Yellow),
        )));
    } else if let Some(err) = &app.discover.preview_error {
        lines.push(Line::from(Span::styled(
            format!(
                "SKILL.md preview unavailable: {}",
                sanitize_remote_text(err)
            ),
            Style::default().fg(Color::DarkGray),
        )));
    }
    if let Some(preview) = &app.discover.preview {
        if let Some(md) = &preview.skill_md_preview {
            lines.push(Line::from(Span::styled(
                "── SKILL.md preview ──",
                Style::default().fg(Color::DarkGray),
            )));
            for line in skm_core::registry::sanitize_terminal_multiline(md)
                .lines()
                .take(14)
            {
                lines.push(Line::from(line.to_string()));
            }
            if preview.skill_md_truncated {
                lines.push(Line::from(Span::styled(
                    "… (truncated; press Enter to install or inspect source)",
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
        if !preview.risks.is_empty() {
            let count = preview.risks.len() + preview.risks_truncated;
            lines.push(Line::from(Span::styled(
                format!("Security warnings: {count} (review on Enter)"),
                Style::default().fg(Color::Yellow),
            )));
        }
    }
    lines.push(Line::from(Span::styled(
        "Enter: install selected result · Ctrl+P: toggle preview",
        Style::default().fg(Color::DarkGray),
    )));
    lines.push(Line::from(Span::styled(
        "Undo: press u on Matrix after install (session-only history)",
        Style::default().fg(Color::DarkGray),
    )));
    frame.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: true }),
        inner,
    );
}

fn wrap_text_lines(text: &str, width: usize, max_lines: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        if current.is_empty() {
            current.push_str(word);
        } else if current.chars().count() + 1 + word.chars().count() <= width {
            current.push(' ');
            current.push_str(word);
        } else {
            lines.push(std::mem::take(&mut current));
            if lines.len() >= max_lines {
                return lines;
            }
            current.push_str(word);
        }
    }
    if !current.is_empty() && lines.len() < max_lines {
        lines.push(current);
    }
    lines
}

fn focus_border(focused: bool) -> Style {
    if focused {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::DarkGray)
    }
}

// ---------------------------------------------------------------------------
// Agents tab
// ---------------------------------------------------------------------------

/// Hook support in plain language. Shared by the Agents tab and the Hooks preview so the
/// two never disagree.
fn hooks_support_text(agent: &skm_core::agents::ResolvedAgent) -> &'static str {
    if agent.supports_native_hooks() {
        "command hooks supported"
    } else if agent.hooks_driver() == Some("plugin_dir") {
        "plugin-only (command hooks not supported)"
    } else {
        "not supported"
    }
}

fn mcp_support_text(
    agent: &skm_core::agents::ResolvedAgent,
    scope: LedgerScope,
    workspace_root: Option<&std::path::Path>,
) -> String {
    if let Some(p) = agent.target_mcp_file(scope, workspace_root) {
        return format!("supported ({})", p.display());
    }
    let Some(mcp) = agent.descriptor.mcp.as_ref() else {
        return "not supported".to_string();
    };
    match scope {
        LedgerScope::Project if mcp.project_file.is_some() => {
            "supported (no project root found)".to_string()
        }
        LedgerScope::Project if mcp.effective_global_file().is_some() => {
            "global scope only".to_string()
        }
        LedgerScope::Global if mcp.project_file.is_some() => "project scope only".to_string(),
        _ => "not supported".to_string(),
    }
}

fn agent_state_short(state: skm_core::agents::AgentState) -> &'static str {
    state.plain_short_label()
}

/// Status labels short enough for the narrow Agents table (at most 13
/// columns); the details pane below still shows the full wording.
fn agent_state_narrow(state: skm_core::agents::AgentState) -> &'static str {
    use skm_core::agents::AgentState;
    match state {
        AgentState::Active => "Installed",
        AgentState::ConfigOnly => "Config found",
        AgentState::ProjectVisible => "Project only",
        AgentState::NotFound => "Not installed",
        AgentState::Pinned => "Pinned",
        AgentState::Ignored => "Ignored",
    }
}

fn agent_state_detail(state: skm_core::agents::AgentState) -> &'static str {
    state.plain_detail_label()
}

fn render_agents_tab(frame: &mut Frame, app: &App, area: Rect) {
    let chunks =
        Layout::vertical([Constraint::Percentage(55), Constraint::Percentage(45)]).split(area);
    let agents = app.agent_rows();
    let title = if area.width >= 58 {
        format!(
            " Agents — {} of {} shown (a: toggle undetected) ",
            agents.len(),
            app.all_agents.len()
        )
    } else {
        format!(
            " Agents ({}/{}) (a: undetected) ",
            agents.len(),
            app.all_agents.len()
        )
    };
    let block = Block::bordered().title(title);
    let inner = block.inner(chunks[0]);
    frame.render_widget(block, chunks[0]);

    let header = Row::new(vec!["ID", "NAME", "STATUS", "DETECTED VIA"])
        .style(Style::default().add_modifier(Modifier::BOLD));
    let max_rows = (inner.height as usize).saturating_sub(1);
    let start = if agents.len() > max_rows && max_rows > 0 {
        let sel = app.agents_selected.min(agents.len() - 1);
        sel.saturating_sub(max_rows.saturating_sub(1))
    } else {
        0
    };
    let end = (start + max_rows.max(1)).min(agents.len());
    // Fixed widths for ID, NAME and STATUS; DETECTED VIA takes what is left.
    // Narrow widths fit every built-in agent (ids ≤ 14, names ≤ 18) and the
    // compact status labels, so nothing built-in is cut mid-word at 60 cols.
    let narrow = inner.width < 72;
    let (id_w, name_w, status_w, probe_min) = if narrow {
        (14u16, 18u16, 13u16, 10u16)
    } else {
        (14, 20, 21, 16)
    };
    let probe_w = inner
        .width
        .saturating_sub(id_w + name_w + status_w + 3)
        .max(probe_min);
    let rows: Vec<Row> = agents
        .iter()
        .enumerate()
        .skip(start)
        .take(end.saturating_sub(start))
        .map(|(idx, agent)| {
            let state_text = if narrow {
                agent_state_narrow(agent.state)
            } else {
                agent_state_short(agent.state)
            };
            let state_style = match agent.state {
                skm_core::agents::AgentState::Active => Style::default().fg(Color::Green),
                skm_core::agents::AgentState::Pinned => Style::default().fg(Color::Yellow),
                skm_core::agents::AgentState::Ignored => Style::default().fg(Color::Red),
                _ => Style::default().fg(Color::DarkGray),
            };
            let mut row = Row::new(vec![
                ratatui::widgets::Cell::from(truncate_end_ellipsis(agent.id(), id_w as usize)),
                ratatui::widgets::Cell::from(truncate_end_ellipsis(
                    &agent.descriptor.name,
                    name_w as usize,
                )),
                ratatui::widgets::Cell::from(Span::styled(
                    truncate_end_ellipsis(state_text, status_w as usize),
                    state_style,
                )),
                ratatui::widgets::Cell::from(truncate_end_ellipsis(
                    agent.matched_probe.as_deref().unwrap_or("—"),
                    probe_w as usize,
                )),
            ]);
            if idx == app.agents_selected {
                row = row.style(Style::default().bg(Color::DarkGray));
            }
            row
        })
        .collect();
    let col_widths = [
        Constraint::Length(id_w),
        Constraint::Length(name_w),
        Constraint::Length(status_w),
        Constraint::Min(probe_min),
    ];
    let table = Table::new(rows, col_widths)
        .header(header)
        .column_spacing(1);
    frame.render_widget(table, inner);
    for idx in start..end {
        let row_y = inner.y.saturating_add(1 + (idx - start) as u16);
        if row_y < inner.y.saturating_add(inner.height) {
            record_hit(
                app,
                Rect {
                    x: inner.x,
                    y: row_y,
                    width: inner.width,
                    height: 1,
                },
                HitAction::AgentRow(idx),
            );
        }
    }

    let detail_block = Block::bordered().title(" Agent Details ");
    let detail_inner = detail_block.inner(chunks[1]);
    frame.render_widget(detail_block, chunks[1]);
    if let Some(agent) = agents.get(app.agents_selected) {
        let state_label = agent_state_detail(agent.state);
        let state_style = match agent.state {
            skm_core::agents::AgentState::Active => Style::default().fg(Color::Green),
            skm_core::agents::AgentState::Pinned => Style::default().fg(Color::Yellow),
            skm_core::agents::AgentState::Ignored => Style::default().fg(Color::Red),
            _ => Style::default().fg(Color::Gray),
        };
        let mcp_text = mcp_support_text(agent, app.scope, app.workspace_root.as_deref());
        let hooks_text = match agent.target_hooks_file(app.scope, app.workspace_root.as_deref()) {
            Some(p) if agent.supports_native_hooks() => {
                format!("command hooks supported ({})", p.display())
            }
            _ => hooks_support_text(agent).to_string(),
        };
        let pin_hint = if agent.state == skm_core::agents::AgentState::Pinned {
            "p: Unpin (return to automatic detection)"
        } else {
            "p: Pin (always sync even if undetected)"
        };
        let ignore_hint = if agent.state == skm_core::agents::AgentState::Ignored {
            "i: Unignore (allow skm to sync again)"
        } else {
            "i: Ignore (exclude so skm never touches it)"
        };

        let mut lines = vec![
            Line::from(vec![
                Span::styled(
                    format!("{} ", agent.id()),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("({})", agent.descriptor.name),
                    Style::default().fg(Color::Gray),
                ),
                Span::raw("  "),
                Span::styled(state_label, state_style),
                if agent.is_custom {
                    Span::styled("  custom TOML", Style::default().fg(Color::Magenta))
                } else {
                    Span::raw("")
                },
            ]),
            Line::from(vec![
                Span::styled("detected via: ", Style::default().fg(Color::Gray)),
                Span::raw(
                    agent
                        .matched_probe
                        .clone()
                        .unwrap_or_else(|| "not detected".to_string()),
                ),
            ]),
            Line::from(vec![
                Span::styled("global skills: ", Style::default().fg(Color::Gray)),
                Span::raw(agent.resolved_global_skills_dir.display().to_string()),
            ]),
            Line::from(vec![
                Span::styled("project skills: ", Style::default().fg(Color::Gray)),
                Span::raw(
                    agent
                        .resolved_project_skills_dir
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "—".to_string()),
                ),
            ]),
            Line::from(vec![
                Span::styled("MCP: ", Style::default().fg(Color::Gray)),
                Span::raw(mcp_text),
            ]),
            Line::from(vec![
                Span::styled("Hooks: ", Style::default().fg(Color::Gray)),
                Span::raw(hooks_text),
            ]),
            Line::from(Span::styled(
                format!("{pin_hint} · {ignore_hint}"),
                Style::default().fg(Color::Yellow),
            )),
            Line::from(Span::styled(
                format!(
                    "o: open custom TOML · a: toggle undetected · file: {}",
                    app.paths
                        .user_agents_dir()
                        .join(format!("{}.toml", agent.id()))
                        .display()
                ),
                Style::default().fg(Color::DarkGray),
            )),
        ];
        if let Some(shared) = &agent.resolved_shared_project_skills_dir {
            lines.insert(
                4,
                Line::from(vec![
                    Span::styled("shared project: ", Style::default().fg(Color::Gray)),
                    Span::raw(shared.display().to_string()),
                ]),
            );
        }
        lines.shrink_to_fit();
        frame.render_widget(
            Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
            detail_inner,
        );
    } else {
        frame.render_widget(
            Paragraph::new("No agents in catalog.").style(Style::default().fg(Color::DarkGray)),
            detail_inner,
        );
    }
}

// ---------------------------------------------------------------------------
// Doctor tab
// ---------------------------------------------------------------------------

fn render_doctor_tab(frame: &mut Frame, app: &App, area: Rect) {
    let has_fixable = app
        .doctor
        .as_ref()
        .is_some_and(skm_core::engine::DoctorReport::has_fixable_issues);
    let title = match (area.width >= 48, has_fixable) {
        (true, true) => " Doctor (j/k select · f repair · r re-run) ",
        (false, true) => " Doctor (j/k · f repair · r) ",
        (true, false) => " Doctor (j/k select · r re-run) ",
        (false, false) => " Doctor (j/k · r) ",
    };
    let block = Block::bordered().title(title);
    if let Some(err) = &app.doctor_error {
        let inner = block.inner(area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new(format!("Doctor failed: {err}"))
                .style(Style::default().fg(Color::Red))
                .wrap(Wrap { trim: true }),
            inner,
        );
        return;
    }
    let Some(report) = &app.doctor else {
        let inner = block.inner(area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new(format!("{} Loading doctor diagnostics…", spinner(app)))
                .style(Style::default().fg(Color::Yellow)),
            inner,
        );
        return;
    };
    if report.diagnostics.is_empty() {
        let inner = block.inner(area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new("All checks passed — no issues found.").style(
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            inner,
        );
        return;
    }

    let chunks =
        Layout::vertical([Constraint::Percentage(55), Constraint::Percentage(45)]).split(area);
    let list_inner = block.inner(chunks[0]);
    frame.render_widget(block, chunks[0]);

    let selected_idx = app
        .doctor_selected
        .min(report.diagnostics.len().saturating_sub(1));
    let lines: Vec<Line> = report
        .diagnostics
        .iter()
        .enumerate()
        .map(|(idx, d)| {
            let (tag, style) = match d.severity {
                DiagnosticSeverity::Error => ("ERROR", Style::default().fg(Color::Red)),
                DiagnosticSeverity::Warning => ("WARN ", Style::default().fg(Color::Yellow)),
                DiagnosticSeverity::Info => ("INFO ", Style::default().fg(Color::Cyan)),
            };
            let mut spans = vec![
                Span::styled(format!("[{tag}] "), style.add_modifier(Modifier::BOLD)),
                Span::styled(
                    d.plain_title().to_string(),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
            ];
            if d.fixed {
                spans.push(Span::styled(
                    " [FIXED]",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            let mut line = Line::from(spans);
            if idx == selected_idx {
                line = line.style(Style::default().bg(Color::DarkGray));
            }
            line
        })
        .collect();
    let visible = list_inner.height as usize;
    let scroll = if selected_idx >= visible && visible > 0 {
        (selected_idx + 1 - visible) as u16
    } else {
        0
    };
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        list_inner,
    );
    let total_diags = report.diagnostics.len();
    for idx in (scroll as usize)..(scroll as usize + visible).min(total_diags) {
        let row_y = list_inner.y.saturating_add((idx - scroll as usize) as u16);
        if row_y < list_inner.y.saturating_add(list_inner.height) {
            record_hit(
                app,
                Rect {
                    x: list_inner.x,
                    y: row_y,
                    width: list_inner.width,
                    height: 1,
                },
                HitAction::DoctorRow(idx),
            );
        }
    }

    // Selected finding details pane: plain-language finding + next action first, technical details last
    let detail_block = Block::bordered().title(" Selected finding ");
    let detail_inner = detail_block.inner(chunks[1]);
    frame.render_widget(detail_block, chunks[1]);
    if let Some(d) = report.diagnostics.get(selected_idx) {
        let mut detail_lines = vec![
            Line::from(Span::styled(
                d.plain_title().to_string(),
                Style::default().add_modifier(Modifier::BOLD),
            )),
            Line::from(d.message.clone()),
        ];
        if let Some(action) = d.next_action() {
            let action_color = if d.fixed { Color::Green } else { Color::Yellow };
            detail_lines.push(Line::from(vec![
                Span::styled(
                    "Next: ",
                    Style::default()
                        .fg(action_color)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(action),
            ]));
        }
        if !d.fixed && !d.is_fixable() {
            detail_lines.push(Line::from(Span::styled(
                "Auto-repair: Not auto-fixable",
                Style::default().fg(Color::DarkGray),
            )));
        }
        if let Some(path) = &d.path {
            detail_lines.push(Line::from(Span::styled(
                format!("Path: {}", path.display()),
                Style::default().fg(Color::DarkGray),
            )));
        }
        detail_lines.push(Line::from(Span::styled(
            format!("Code: {}", d.code),
            Style::default().fg(Color::DarkGray),
        )));
        frame.render_widget(
            Paragraph::new(Text::from(detail_lines)).wrap(Wrap { trim: true }),
            detail_inner,
        );
    }
}

// ---------------------------------------------------------------------------
// MCP tab (5: MCP — 2-pane layout: MCP x Agents | Details)
// ---------------------------------------------------------------------------

fn render_mcp_tab(frame: &mut Frame, app: &App, area: Rect) {
    let split = split_with_preview(area, app.preview_visible);
    render_mcp_grid(frame, app, split.grid);
    if let Some(p_area) = split.preview {
        render_mcp_preview(frame, app, p_area);
    }
    if let Some(hint_area) = split.hidden_hint {
        render_preview_hidden_hint(frame, hint_area);
    }
}

fn render_mcp_grid(frame: &mut Frame, app: &App, area: Rect) {
    let rows_data = app.mcp_rows();
    let block = Block::bordered().title(format!(" MCP × Agents ({}) ", rows_data.len()));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 {
        return;
    }
    let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
    if rows_data.is_empty() {
        frame.render_widget(
            Paragraph::new(
                "No MCP servers configured.\nPress + (or n) to add one here, or run `skm mcp add <id> -- <cmd> [args...]` / `skm mcp add <id> https://...`.",
            )
            .style(Style::default().fg(Color::DarkGray))
            .wrap(Wrap { trim: true }),
            chunks[0],
        );
        return;
    }
    let visible = app.visible_agents();
    if visible.is_empty() {
        render_no_agents_state(frame, app, chunks[0]);
        return;
    }

    let mut header_cells = vec![ratatui::widgets::Cell::from("Server")];
    let mut label_widths: Vec<u16> = Vec::new();
    for (col_idx, agent) in visible.iter().enumerate() {
        let focus_mod = if col_idx == app.selected_mcp_agent {
            Modifier::UNDERLINED
        } else {
            Modifier::empty()
        };
        let label = agent.id().to_string();
        label_widths.push(label.chars().count() as u16);
        let color = if agent.supports_mcp() {
            Color::Cyan
        } else {
            Color::DarkGray
        };
        header_cells.push(ratatui::widgets::Cell::from(Span::styled(
            label,
            Style::default()
                .fg(color)
                .add_modifier(Modifier::BOLD | focus_mod),
        )));
    }
    let header = Row::new(header_cells).style(Style::default().add_modifier(Modifier::BOLD));

    let table_rows: Vec<Row> = rows_data
        .iter()
        .enumerate()
        .map(|(idx, row)| {
            let mut name_spans = vec![
                Span::styled(
                    row.mcp_id.clone(),
                    Style::default().add_modifier(if row.is_removed {
                        Modifier::BOLD | Modifier::CROSSED_OUT
                    } else {
                        Modifier::BOLD
                    }),
                ),
                Span::raw(" "),
                Span::styled(
                    format!("[{}]", row.transport.as_str()),
                    Style::default().fg(Color::Cyan),
                ),
            ];
            if !row.env_vars.is_empty() {
                name_spans.push(Span::styled(
                    format!(" ${{{}}}", row.env_vars.len()),
                    Style::default().fg(Color::Yellow),
                ));
            }
            if let Some(test) = &row.last_test {
                let color = match test.status {
                    skm_core::mcp_health::McpHealthStatus::Healthy => Color::Green,
                    skm_core::mcp_health::McpHealthStatus::Warning => Color::Yellow,
                    skm_core::mcp_health::McpHealthStatus::Unhealthy => Color::Red,
                };
                name_spans.push(Span::styled(
                    format!(" [test:{}]", test.status.label()),
                    Style::default().fg(color),
                ));
            } else if row.last_test_stale {
                name_spans.push(Span::styled(
                    " [test:stale]",
                    Style::default().fg(Color::Yellow),
                ));
            }
            if row.is_removed {
                name_spans.push(Span::styled(" ×", Style::default().fg(Color::Red)));
            }
            let mut cells = vec![ratatui::widgets::Cell::from(Line::from(name_spans))];
            for (col_idx, agent) in visible.iter().enumerate() {
                let base = row
                    .cells
                    .get(agent.id())
                    .copied()
                    .unwrap_or(McpCellStatus::Off);
                let glyph = app.mcp_cell_glyph(&row.mcp_id, agent.id(), base);
                let mut style = match glyph {
                    McpCellGlyph::Synced => Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                    McpCellGlyph::StagedAdd => Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                    McpCellGlyph::StagedRemove => {
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                    }
                    McpCellGlyph::Conflict => {
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                    }
                    McpCellGlyph::Unsupported | McpCellGlyph::Off => {
                        Style::default().fg(Color::DarkGray)
                    }
                };
                if idx == app.selected_mcp && col_idx == app.selected_mcp_agent {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                cells.push(ratatui::widgets::Cell::from(
                    Line::from(Span::styled(
                        glyph.symbol_for(app.ascii_glyphs).to_string(),
                        style,
                    ))
                    .centered(),
                ));
            }
            let mut r = Row::new(cells);
            if idx == app.selected_mcp {
                r = r.style(Style::default().bg(Color::DarkGray));
            }
            r
        })
        .collect();

    let agent_widths: Vec<u16> = label_widths.iter().map(|w| (*w).max(3)).collect();
    let mut widths = vec![Constraint::Min(18)];
    for w in &agent_widths {
        widths.push(Constraint::Length(*w));
    }
    let table = Table::new(table_rows, widths)
        .header(header)
        .column_spacing(1);
    frame.render_widget(table, chunks[0]);
    let mcp_cols = table_column_rects(chunks[0].x, chunks[0].width, 18, &agent_widths, 1);
    for idx in 0..rows_data.len() {
        let row_y = chunks[0].y.saturating_add(1 + idx as u16);
        if row_y < chunks[0].y.saturating_add(chunks[0].height) {
            record_hit(
                app,
                Rect {
                    x: chunks[0].x,
                    y: row_y,
                    width: chunks[0].width,
                    height: 1,
                },
                HitAction::McpRow(idx),
            );
            for (col_idx, (col_x, col_w)) in mcp_cols.iter().enumerate() {
                record_hit(
                    app,
                    Rect {
                        x: *col_x,
                        y: row_y,
                        width: *col_w,
                        height: 1,
                    },
                    HitAction::McpCell(idx, col_idx),
                );
            }
        }
    }
    let mcp_legend = if app.ascii_glyphs {
        pick_fitting_str(
            chunks[1].width as usize,
            &[
                "* synced (config only)  > pending  x remove  ! conflict  ? unsupported  - off",
                "* sync  > pend  x del  ! conf  ? unsup  - off",
            ],
        )
    } else {
        pick_fitting_str(
            chunks[1].width as usize,
            &[
                "● synced (config only)  ◇ pending  × remove  ⚠ conflict  — n/a  ○ off",
                "● sync  ◇ pend  × del  ⚠ conf  — n/a  ○ off",
            ],
        )
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            mcp_legend,
            Style::default().fg(Color::DarkGray),
        ))),
        chunks[1],
    );
}

fn render_mcp_preview(frame: &mut Frame, app: &App, area: Rect) {
    let Some(row) = app.selected_mcp_row() else {
        render_scrollable_preview(
            frame,
            app,
            area,
            "MCP Details (p)",
            vec![Line::from(Span::styled(
                "No MCP server selected.",
                Style::default().fg(Color::DarkGray),
            ))],
        );
        return;
    };
    let mut lines = vec![
        Line::from(vec![
            Span::styled(
                row.mcp_id.clone(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            Span::styled(
                format!("[{}]", row.transport.as_str()),
                Style::default().fg(Color::Cyan),
            ),
        ]),
        Line::from(Span::styled(
            format!("target: {}", row.summary),
            Style::default().fg(Color::Gray),
        )),
    ];
    if let Some(agent) = app.visible_agents().get(app.selected_mcp_agent) {
        let base = row
            .cells
            .get(agent.id())
            .copied()
            .unwrap_or(McpCellStatus::Off);
        let glyph = app.mcp_cell_glyph(&row.mcp_id, agent.id(), base);
        lines.push(Line::from(Span::styled(
            format!(
                "selected cell ({}): {} {}",
                agent.id(),
                glyph.symbol_for(app.ascii_glyphs),
                glyph.label()
            ),
            Style::default().fg(Color::Gray),
        )));
    }
    match &row.last_test {
        Some(test) => {
            let when = row.last_tested_at.as_deref().unwrap_or("unknown time");
            lines.push(Line::from(Span::styled(
                format!("last test: {} at {when}", test.status.label()),
                Style::default().fg(Color::Cyan),
            )));
            for line in skm_core::registry::sanitize_terminal_multiline(&test.summary).lines() {
                lines.push(Line::from(Span::styled(
                    format!("  {line}"),
                    Style::default().fg(Color::Gray),
                )));
            }
        }
        None if row.last_test_stale => {
            let test_hint = if app.scope == LedgerScope::Global {
                format!(
                    "skm mcp test -g {}",
                    skm_core::registry::sanitize_remote_text(&row.mcp_id)
                )
            } else {
                format!(
                    "skm mcp test {}",
                    skm_core::registry::sanitize_remote_text(&row.mcp_id)
                )
            };
            lines.push(Line::from(Span::styled(
                format!(
                    "last test: stale (MCP config changed) — run `{test_hint}` in a shell to refresh"
                ),
                Style::default().fg(Color::Yellow),
            )))
        }
        None => lines.push(Line::from(Span::styled(
            "last test: not run (config only)",
            Style::default().fg(Color::DarkGray),
        ))),
    }
    if let Some(detail) = app.mcp_details.get(&row.mcp_id) {
        if !detail.env.is_empty() {
            lines.push(Line::from(Span::styled(
                "── Env ──",
                Style::default().fg(Color::DarkGray),
            )));
            for (k, v) in &detail.env {
                lines.push(Line::from(format!("{k} = {v}")));
            }
        }
        if !detail.headers.is_empty() {
            lines.push(Line::from(Span::styled(
                "── Headers ──",
                Style::default().fg(Color::DarkGray),
            )));
            for (k, v) in &detail.headers {
                lines.push(Line::from(format!("{k}: {v}")));
            }
        }
        if !detail.env_vars.is_empty() {
            lines.push(Line::from(Span::styled(
                "── Secret Indirection ──",
                Style::default().fg(Color::DarkGray),
            )));
            for var in &detail.env_vars {
                let is_set = std::env::var(var).is_ok();
                let (tag, style) = if is_set {
                    ("set", Style::default().fg(Color::Green))
                } else {
                    ("unset", Style::default().fg(Color::Yellow))
                };
                lines.push(Line::from(vec![
                    Span::raw(format!("${{{var}}} ")),
                    Span::styled(format!("[{tag}]"), style),
                ]));
            }
        }
    }
    if let Some(agent) = app.visible_agents().get(app.selected_mcp_agent) {
        lines.push(Line::from(Span::styled(
            format!("── Agent: {} ──", agent.id()),
            Style::default().fg(Color::DarkGray),
        )));
        match agent.target_mcp_file(app.scope, app.workspace_root.as_deref()) {
            Some(path) => lines.push(Line::from(format!("file: {}", path.display()))),
            None => lines.push(Line::from(Span::styled(
                "MCP not supported by this agent",
                Style::default().fg(Color::DarkGray),
            ))),
        }
    }
    lines.push(Line::from(Span::styled(
        "Note: synced means the config was written; last test is cached from `skm mcp test`. Stale results from an older config are hidden until you re-test.",
        Style::default().fg(Color::DarkGray),
    )));
    render_scrollable_preview(frame, app, area, "MCP Details (p)", lines);
}

// ---------------------------------------------------------------------------
// Subagents tab (7: Subagents — 2-pane layout: Subagents x Agents | Details)
// ---------------------------------------------------------------------------

fn render_subagents_tab(frame: &mut Frame, app: &App, area: Rect) {
    let split = split_with_preview(area, app.preview_visible);
    render_subagents_grid(frame, app, split.grid);
    if let Some(p_area) = split.preview {
        render_subagent_preview(frame, app, p_area);
    }
    if let Some(hint_area) = split.hidden_hint {
        render_preview_hidden_hint(frame, hint_area);
    }
}

fn render_subagents_grid(frame: &mut Frame, app: &App, area: Rect) {
    let rows_data = app.filtered_subagent_rows();
    let total = app.subagent_rows().len();
    let block = Block::bordered().title(format!(
        " Subagents × Agents ({}/{}) ",
        rows_data.len(),
        total
    ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 {
        return;
    }
    let chunks = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(inner);

    let filter_line = if app.filter_editing {
        let (before, after) = input_cursor_parts(&app.filter, app.filter_cursor);
        Line::from(vec![
            Span::styled(
                "Filter: ",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(before),
            Span::styled("▌", Style::default().fg(Color::Yellow)),
            Span::raw(after),
        ])
    } else if !app.filter.is_empty() {
        Line::from(vec![
            Span::styled("Filter: ", Style::default().fg(Color::Yellow)),
            Span::raw(app.filter.clone()),
            Span::styled("  (Esc clears)", Style::default().fg(Color::DarkGray)),
        ])
    } else {
        let hint = pick_fitting_str(
            chunks[0].width as usize,
            &[
                "/ filter · Space toggle · a all · d remove · m mode · + add via Discover (2)",
                "/ filter · Space toggle · a all · d remove · m mode",
                "/ filter · Space toggle · a all · d remove",
            ],
        );
        Line::from(Span::styled(hint, Style::default().fg(Color::DarkGray)))
    };
    frame.render_widget(Paragraph::new(filter_line), chunks[0]);

    let subagent_legend = if app.ascii_glyphs {
        pick_fitting_str(
            chunks[2].width as usize,
            &[
                "* linked  ~ copied  > pending  x remove  ! conflict  ? unsupported  - off",
                "* sync  ~ copy  > pend  x del  ! conf  ? unsup  - off",
            ],
        )
    } else {
        pick_fitting_str(
            chunks[2].width as usize,
            &[
                "● linked  ◐ copied  ◇ pending  × remove  ⚠ conflict  — unsupported  ○ off",
                "● sync  ◐ copy  ◇ pend  × del  ⚠ conf  — unsup  ○ off",
            ],
        )
    };

    if rows_data.is_empty() {
        let msg = if total == 0 {
            "No subagents configured yet.\nRun `skm subagents add <source>` or paste a source in Discover (2)."
        } else {
            "No subagents match the filter."
        };
        frame.render_widget(
            Paragraph::new(msg)
                .style(Style::default().fg(Color::DarkGray))
                .wrap(Wrap { trim: true }),
            chunks[1],
        );
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                subagent_legend,
                Style::default().fg(Color::DarkGray),
            ))),
            chunks[2],
        );
        return;
    }
    let visible = app.visible_agents();
    if visible.is_empty() {
        render_no_agents_state(frame, app, chunks[1]);
        return;
    }

    let mut header_cells = vec![ratatui::widgets::Cell::from("Subagent")];
    let mut label_widths: Vec<u16> = Vec::new();
    for (col_idx, agent) in visible.iter().enumerate() {
        let focus_mod = if col_idx == app.selected_subagent_agent {
            Modifier::UNDERLINED
        } else {
            Modifier::empty()
        };
        let label = agent.id().to_string();
        label_widths.push(label.chars().count() as u16);
        let color = if agent.supports_subagents() {
            Color::Cyan
        } else {
            Color::DarkGray
        };
        header_cells.push(ratatui::widgets::Cell::from(Span::styled(
            label,
            Style::default()
                .fg(color)
                .add_modifier(Modifier::BOLD | focus_mod),
        )));
    }
    let header = Row::new(header_cells).style(Style::default().add_modifier(Modifier::BOLD));

    let table_rows: Vec<Row> = rows_data
        .iter()
        .enumerate()
        .map(|(idx, row)| {
            let mut name_spans = vec![
                Span::styled(
                    row.subagent_id.clone(),
                    Style::default().add_modifier(if row.is_removed {
                        Modifier::BOLD | Modifier::CROSSED_OUT
                    } else {
                        Modifier::BOLD
                    }),
                ),
                Span::raw(" "),
                Span::styled(
                    format!(
                        "[{}]",
                        skm_core::registry::sanitize_remote_text(&row.source_badge)
                    ),
                    Style::default().fg(if row.from_preset.is_some() {
                        Color::Magenta
                    } else {
                        Color::Cyan
                    }),
                ),
            ];
            if let Some(preset) = &row.from_preset {
                name_spans.push(Span::styled(
                    format!(" preset:{preset}"),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            if row.update_available {
                name_spans.push(Span::styled(
                    " ↑",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            if row.is_removed {
                name_spans.push(Span::styled(" ×", Style::default().fg(Color::Red)));
            }
            let mut cells = vec![ratatui::widgets::Cell::from(Line::from(name_spans))];
            for (col_idx, agent) in visible.iter().enumerate() {
                let base = row
                    .cells
                    .get(agent.id())
                    .copied()
                    .unwrap_or(SubagentCellStatus::Off);
                let glyph = app.subagent_cell_glyph(&row.subagent_id, agent.id(), base);
                let mut style = match glyph {
                    SubagentCellGlyph::Linked => Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                    SubagentCellGlyph::Copied => Style::default().fg(Color::Green),
                    SubagentCellGlyph::StagedAdd => Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                    SubagentCellGlyph::StagedRemove => {
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                    }
                    SubagentCellGlyph::Conflict => {
                        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                    }
                    SubagentCellGlyph::Unsupported | SubagentCellGlyph::Off => {
                        Style::default().fg(Color::DarkGray)
                    }
                };
                if idx == app.selected_subagent && col_idx == app.selected_subagent_agent {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                cells.push(ratatui::widgets::Cell::from(
                    Line::from(Span::styled(
                        glyph.symbol_for(app.ascii_glyphs).to_string(),
                        style,
                    ))
                    .centered(),
                ));
            }
            let mut r = Row::new(cells);
            if idx == app.selected_subagent {
                r = r.style(Style::default().bg(Color::DarkGray));
            }
            r
        })
        .collect();

    let agent_widths: Vec<u16> = label_widths.iter().map(|w| (*w).max(3)).collect();
    let mut widths = vec![Constraint::Min(20)];
    for w in &agent_widths {
        widths.push(Constraint::Length(*w));
    }
    let table = Table::new(table_rows, widths)
        .header(header)
        .column_spacing(1);
    frame.render_widget(table, chunks[1]);
    let subagent_cols = table_column_rects(chunks[1].x, chunks[1].width, 20, &agent_widths, 1);
    for idx in 0..rows_data.len() {
        let row_y = chunks[1].y.saturating_add(1 + idx as u16);
        if row_y < chunks[1].y.saturating_add(chunks[1].height) {
            record_hit(
                app,
                Rect {
                    x: chunks[1].x,
                    y: row_y,
                    width: chunks[1].width,
                    height: 1,
                },
                HitAction::SubagentRow(idx),
            );
            for (col_idx, (col_x, col_w)) in subagent_cols.iter().enumerate() {
                record_hit(
                    app,
                    Rect {
                        x: *col_x,
                        y: row_y,
                        width: *col_w,
                        height: 1,
                    },
                    HitAction::SubagentCell(idx, col_idx),
                );
            }
        }
    }
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            subagent_legend,
            Style::default().fg(Color::DarkGray),
        ))),
        chunks[2],
    );
}

fn render_subagent_preview(frame: &mut Frame, app: &App, area: Rect) {
    use skm_core::registry::{sanitize_remote_text, sanitize_terminal_multiline};
    let Some(row) = app.selected_subagent_row() else {
        render_scrollable_preview(
            frame,
            app,
            area,
            "Subagent Details (p)",
            vec![Line::from(Span::styled(
                "No subagent selected.",
                Style::default().fg(Color::DarkGray),
            ))],
        );
        return;
    };
    let detail = app.subagent_details.get(&row.subagent_id);
    let mut lines = vec![Line::from(vec![
        Span::styled(
            row.subagent_id.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            format!("[{}]", sanitize_remote_text(&row.source_badge)),
            Style::default().fg(Color::Cyan),
        ),
    ])];
    if let Some(detail) = detail {
        if let Some(name) = detail
            .name
            .as_deref()
            .map(sanitize_remote_text)
            .filter(|n| !n.is_empty())
        {
            lines.push(Line::from(Span::styled(
                format!("name: {name}"),
                Style::default().fg(Color::Gray),
            )));
        }
        if let Some(desc) = detail
            .description
            .as_deref()
            .map(sanitize_remote_text)
            .filter(|d| !d.is_empty())
        {
            lines.push(Line::from(desc));
        }
        if let Some(src) = &detail.source_hint {
            lines.push(Line::from(Span::styled(
                format!("source: {}", sanitize_remote_text(src)),
                Style::default().fg(Color::Gray),
            )));
        }
        if let Some(preset) = &detail.from_preset {
            lines.push(Line::from(Span::styled(
                format!("from preset: {}", sanitize_remote_text(preset)),
                Style::default().fg(Color::Magenta),
            )));
        }
        if let Some(commit) = &detail.locked_commit {
            lines.push(Line::from(Span::styled(
                format!("commit: {}", short_hash(commit)),
                Style::default().fg(Color::Gray),
            )));
        }
        if let Some(err) = &detail.parse_error {
            lines.push(Line::from(Span::styled(
                format!("parse error: {}", sanitize_remote_text(err)),
                Style::default().fg(Color::Red),
            )));
        }
    }
    if let Some(agent) = app.visible_agents().get(app.selected_subagent_agent) {
        let base = row
            .cells
            .get(agent.id())
            .copied()
            .unwrap_or(SubagentCellStatus::Off);
        let glyph = app.subagent_cell_glyph(&row.subagent_id, agent.id(), base);
        lines.push(Line::from(Span::styled(
            format!(
                "selected cell ({}): {} {}",
                agent.id(),
                glyph.symbol_for(app.ascii_glyphs),
                glyph.label()
            ),
            Style::default().fg(Color::Gray),
        )));
        lines.push(Line::from(Span::styled(
            format!("── Agent: {} ──", agent.id()),
            Style::default().fg(Color::DarkGray),
        )));
        if let Some(rendered) = detail.and_then(|d| d.rendered.get(agent.id())) {
            lines.push(Line::from(format!(
                "format: {}",
                skm_core::registry::sanitize_remote_text(rendered.format.as_str())
            )));
            if let Some(dir) = agent.target_subagents_dir(app.scope, app.workspace_root.as_deref())
            {
                let ext = skm_core::subagents::format_extension(rendered.format);
                lines.push(Line::from(format!(
                    "file: {}",
                    dir.join(format!("{}.{ext}", row.subagent_id)).display()
                )));
            }
            lines.push(Line::from(Span::styled(
                "Rendered output:",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )));
            for line in sanitize_terminal_multiline(&rendered.contents).lines() {
                lines.push(Line::from(Span::styled(
                    format!("  {line}"),
                    Style::default().fg(Color::Gray),
                )));
            }
            if !rendered.notices.is_empty() {
                lines.push(Line::from(Span::styled(
                    "Notices:",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                )));
                for notice in &rendered.notices {
                    lines.push(Line::from(Span::styled(
                        format!(
                            "  {}: {}",
                            sanitize_remote_text(&notice.code),
                            sanitize_remote_text(&notice.message)
                        ),
                        Style::default().fg(Color::Yellow),
                    )));
                }
            }
        } else if let Some(err) = detail.and_then(|d| d.render_errors.get(agent.id())) {
            lines.push(Line::from(Span::styled(
                format!("Render error: {}", sanitize_remote_text(err)),
                Style::default().fg(Color::Red),
            )));
        } else if !agent.supports_subagents() {
            lines.push(Line::from(Span::styled(
                "Subagents not supported by this agent",
                Style::default().fg(Color::DarkGray),
            )));
        } else {
            lines.push(Line::from(Span::styled(
                "No rendered output (source unavailable or invalid)",
                Style::default().fg(Color::DarkGray),
            )));
        }
    }
    lines.push(Line::from(Span::styled(
        "── Source body ──",
        Style::default().fg(Color::DarkGray),
    )));
    match detail {
        Some(detail) => {
            if let Some(body) = &detail.source_body {
                for line in sanitize_terminal_multiline(body).lines() {
                    lines.push(Line::from(Span::styled(
                        line.to_string(),
                        Style::default().fg(Color::Gray),
                    )));
                }
            } else if detail.source_raw.is_some() {
                lines.push(Line::from(Span::styled(
                    "(source has no parsed body)",
                    Style::default().fg(Color::DarkGray),
                )));
            } else {
                lines.push(Line::from(Span::styled(
                    "(source unavailable)",
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
        None => lines.push(Line::from(Span::styled(
            "(source unavailable)",
            Style::default().fg(Color::DarkGray),
        ))),
    }
    render_scrollable_preview(frame, app, area, "Subagent Details (p)", lines);
}

// ---------------------------------------------------------------------------
// Hooks (6) and Recipes (7) tabs — 2-pane layout: Items x Agents | Details
// ---------------------------------------------------------------------------

fn render_hooks_tab(frame: &mut Frame, app: &App, area: Rect) {
    render_hook_like_tab(frame, app, area, false);
}

fn render_recipes_tab(frame: &mut Frame, app: &App, area: Rect) {
    render_hook_like_tab(frame, app, area, true);
}

fn render_hook_like_tab(frame: &mut Frame, app: &App, area: Rect, recipes_tab: bool) {
    let split = split_with_preview(area, app.preview_visible);
    render_hook_like_grid(frame, app, split.grid, recipes_tab);
    if let Some(p_area) = split.preview {
        let (item, selected_agent) = if recipes_tab {
            (app.selected_recipe_item(), app.selected_recipe_agent)
        } else {
            (app.selected_hook_item(), app.selected_hook_agent)
        };
        let title = if recipes_tab {
            "Recipe Details (p)"
        } else {
            "Hook Details (p)"
        };
        render_hook_like_preview(frame, app, p_area, item, selected_agent, title);
    }
    if let Some(hint_area) = split.hidden_hint {
        render_preview_hidden_hint(frame, hint_area);
    }
}

fn render_hook_like_grid(frame: &mut Frame, app: &App, area: Rect, recipes_tab: bool) {
    let items_data = if recipes_tab {
        app.recipe_items()
    } else {
        app.hook_items()
    };
    let selected_row = if recipes_tab {
        app.selected_recipe
    } else {
        app.selected_hook
    };
    let selected_agent_col = if recipes_tab {
        app.selected_recipe_agent
    } else {
        app.selected_hook_agent
    };
    let title = if recipes_tab {
        format!(" Recipes & Integrations ({}) ", items_data.len())
    } else {
        format!(" Hooks ({}) ", items_data.len())
    };
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 {
        return;
    }
    let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
    if items_data.is_empty() {
        let empty_text = if recipes_tab {
            "No recipes or integrations configured.\nRun `skm recipes enable <id>` to add one."
        } else {
            "No native command hooks configured.\nPress + (or n) to add a native command hook here."
        };
        frame.render_widget(
            Paragraph::new(empty_text).style(Style::default().fg(Color::DarkGray)),
            chunks[0],
        );
        return;
    }
    let visible = app.visible_agents();
    if visible.is_empty() {
        render_no_agents_state(frame, app, chunks[0]);
        return;
    }

    let mut header_cells = vec![ratatui::widgets::Cell::from(if recipes_tab {
        "Recipe / Integration"
    } else {
        "Hook"
    })];
    let mut label_widths: Vec<u16> = Vec::new();
    for (col_idx, agent) in visible.iter().enumerate() {
        let focus_mod = if col_idx == selected_agent_col {
            Modifier::UNDERLINED
        } else {
            Modifier::empty()
        };
        let label = agent.id().to_string();
        label_widths.push(label.chars().count() as u16);
        header_cells.push(ratatui::widgets::Cell::from(Span::styled(
            label,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | focus_mod),
        )));
    }
    let header = Row::new(header_cells).style(Style::default().add_modifier(Modifier::BOLD));

    let table_rows: Vec<Row> = items_data
        .iter()
        .enumerate()
        .map(|(idx, item)| match item {
            HookListItem::Configured {
                row, is_removed, ..
            } => {
                let mut name_spans = vec![
                    Span::styled(
                        row.hook_id.clone(),
                        Style::default().add_modifier(if *is_removed {
                            Modifier::BOLD | Modifier::CROSSED_OUT
                        } else {
                            Modifier::BOLD
                        }),
                    ),
                    Span::raw(" "),
                ];
                match row.kind {
                    HookKind::Recipe => {
                        let kind = skm_core::recipes::recipe_kind_label(
                            row.recipe_category.as_deref(),
                            &row.recipe_provides,
                        );
                        let badge = if matches!(kind.as_str(), "hook" | "hook recipe") {
                            "[recipe]".to_string()
                        } else {
                            format!("[{}]", skm_core::registry::sanitize_remote_text(&kind))
                        };
                        name_spans.push(Span::styled(badge, Style::default().fg(Color::Magenta)));
                        if !row.binary_found {
                            name_spans.push(Span::styled(" !bin", Style::default().fg(Color::Red)));
                        }
                    }
                    HookKind::Command => {
                        let ev = row.event.map(|e| e.as_str()).unwrap_or("cmd");
                        name_spans.push(Span::styled(
                            format!("[{ev}]"),
                            Style::default().fg(Color::Cyan),
                        ));
                    }
                }
                if *is_removed {
                    name_spans.push(Span::styled(" ×", Style::default().fg(Color::Red)));
                }
                let mut cells = vec![ratatui::widgets::Cell::from(Line::from(name_spans))];
                for (col_idx, agent) in visible.iter().enumerate() {
                    let base = row
                        .cells
                        .get(agent.id())
                        .copied()
                        .unwrap_or(HookCellStatus::Off);
                    let glyph = app.hook_cell_glyph(&row.hook_id, agent.id(), base);
                    let mut style = match glyph {
                        HookCellGlyph::Synced => Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                        HookCellGlyph::StagedAdd => Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                        HookCellGlyph::StagedRemove => {
                            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                        }
                        HookCellGlyph::Conflict => {
                            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                        }
                        HookCellGlyph::UnsupportedDriver => Style::default().fg(Color::Yellow),
                        HookCellGlyph::Off => Style::default().fg(Color::DarkGray),
                    };
                    if idx == selected_row && col_idx == selected_agent_col {
                        style = style.add_modifier(Modifier::REVERSED);
                    }
                    cells.push(ratatui::widgets::Cell::from(
                        Line::from(Span::styled(
                            glyph.symbol_for(app.ascii_glyphs).to_string(),
                            style,
                        ))
                        .centered(),
                    ));
                }
                let mut r = Row::new(cells);
                if idx == selected_row {
                    r = r.style(Style::default().bg(Color::DarkGray));
                }
                r
            }
            HookListItem::AvailableRecipe {
                recipe,
                staged_uninstall,
            } => {
                let kind = recipe.descriptor.kind_label();
                let badge = if matches!(kind.as_str(), "hook" | "hook recipe") {
                    "[recipe]".to_string()
                } else {
                    format!("[{}]", skm_core::registry::sanitize_remote_text(&kind))
                };
                let mut name_spans = vec![
                    Span::styled(
                        recipe.descriptor.id.clone(),
                        Style::default().fg(Color::Gray),
                    ),
                    Span::raw(" "),
                    Span::styled(badge, Style::default().fg(Color::DarkGray)),
                ];
                if *staged_uninstall {
                    name_spans.push(Span::styled(
                        " × uninstall",
                        Style::default().fg(Color::Red),
                    ));
                } else if recipe.binary_path.is_some() {
                    name_spans.push(Span::styled(
                        " (available)",
                        Style::default().fg(Color::Green),
                    ));
                } else {
                    name_spans.push(Span::styled(
                        " (bin missing)",
                        Style::default().fg(Color::DarkGray),
                    ));
                }
                let mut cells = vec![ratatui::widgets::Cell::from(Line::from(name_spans))];
                for (col_idx, _) in visible.iter().enumerate() {
                    let (sym, color) = if *staged_uninstall {
                        (if app.ascii_glyphs { "x" } else { "×" }, Color::Red)
                    } else {
                        (if app.ascii_glyphs { "-" } else { "○" }, Color::DarkGray)
                    };
                    let mut style = Style::default().fg(color);
                    if idx == selected_row && col_idx == selected_agent_col {
                        style = style.add_modifier(Modifier::REVERSED);
                    }
                    cells.push(ratatui::widgets::Cell::from(
                        Line::from(Span::styled(sym.to_string(), style)).centered(),
                    ));
                }
                let mut r = Row::new(cells);
                if idx == selected_row {
                    r = r.style(Style::default().bg(Color::DarkGray));
                }
                r
            }
        })
        .collect();

    let agent_widths: Vec<u16> = label_widths.iter().map(|w| (*w).max(3)).collect();
    let mut widths = vec![Constraint::Min(20)];
    for w in &agent_widths {
        widths.push(Constraint::Length(*w));
    }
    let table = Table::new(table_rows, widths)
        .header(header)
        .column_spacing(1);
    frame.render_widget(table, chunks[0]);
    let hook_cols = table_column_rects(chunks[0].x, chunks[0].width, 20, &agent_widths, 1);
    for idx in 0..items_data.len() {
        let row_y = chunks[0].y.saturating_add(1 + idx as u16);
        if row_y < chunks[0].y.saturating_add(chunks[0].height) {
            record_hit(
                app,
                Rect {
                    x: chunks[0].x,
                    y: row_y,
                    width: chunks[0].width,
                    height: 1,
                },
                if recipes_tab {
                    HitAction::RecipeRow(idx)
                } else {
                    HitAction::HookRow(idx)
                },
            );
            for (col_idx, (col_x, col_w)) in hook_cols.iter().enumerate() {
                record_hit(
                    app,
                    Rect {
                        x: *col_x,
                        y: row_y,
                        width: *col_w,
                        height: 1,
                    },
                    if recipes_tab {
                        HitAction::RecipeCell(idx, col_idx)
                    } else {
                        HitAction::HookCell(idx, col_idx)
                    },
                );
            }
        }
    }
    let hooks_legend = if app.ascii_glyphs {
        pick_fitting_str(
            chunks[1].width as usize,
            &[
                "* synced  > pending  x remove  ! conflict  ? plugin-only  - off",
                "* sync  > pend  x del  ! conf  ? plugin  - off",
            ],
        )
    } else {
        pick_fitting_str(
            chunks[1].width as usize,
            &[
                "● synced  ◇ pending  × remove  ⚠ conflict  ⊘ plugin-only  ○ off",
                "● sync  ◇ pend  × del  ⚠ conf  ⊘ plugin  ○ off",
            ],
        )
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            hooks_legend,
            Style::default().fg(Color::DarkGray),
        ))),
        chunks[1],
    );
}

fn render_hook_like_preview(
    frame: &mut Frame,
    app: &App,
    area: Rect,
    item: Option<HookListItem>,
    selected_agent: usize,
    title: &'static str,
) {
    use skm_core::registry::sanitize_remote_text;
    let Some(item) = item else {
        render_scrollable_preview(
            frame,
            app,
            area,
            title,
            vec![Line::from(Span::styled(
                "No item selected.",
                Style::default().fg(Color::DarkGray),
            ))],
        );
        return;
    };
    let mut lines = Vec::new();
    match item {
        HookListItem::AvailableRecipe {
            recipe,
            staged_uninstall,
        } => {
            let kind = recipe.descriptor.kind_label();
            let badge = if matches!(kind.as_str(), "hook" | "hook recipe") {
                "[recipe]".to_string()
            } else {
                format!("[{}]", sanitize_remote_text(&kind))
            };
            lines.push(Line::from(vec![
                Span::styled(
                    sanitize_remote_text(recipe.descriptor.display_name()),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(badge, Style::default().fg(Color::Magenta)),
            ]));
            if let Some(desc) = &recipe.descriptor.description {
                lines.push(Line::from(sanitize_remote_text(desc)));
            }
            if !recipe.descriptor.provides.is_empty() {
                lines.push(Line::from(format!(
                    "provides: {}",
                    sanitize_remote_text(&recipe.descriptor.provides.join(", "))
                )));
            }
            let bin_line = match &recipe.binary_path {
                Some(p) => format!(
                    "binary: {} (found: {})",
                    recipe.descriptor.binary,
                    p.display()
                ),
                None => format!("binary: {} (NOT FOUND on PATH)", recipe.descriptor.binary),
            };
            lines.push(Line::from(bin_line));
            if recipe.binary_path.is_none() {
                if let Some(homepage) = recipe
                    .descriptor
                    .homepage
                    .as_deref()
                    .map(sanitize_remote_text)
                    .filter(|h| !h.is_empty())
                {
                    lines.push(Line::from(format!("homepage: {homepage}")));
                }
                if let Some(hint) = recipe
                    .descriptor
                    .install_hint
                    .as_deref()
                    .map(sanitize_remote_text)
                    .filter(|h| !h.is_empty())
                {
                    lines.push(Line::from(Span::styled(
                        format!("install hint: {hint}"),
                        Style::default().fg(Color::Yellow),
                    )));
                }
            }
            if let Some(mv) = &recipe.descriptor.min_version {
                lines.push(Line::from(format!("min_version: {mv}")));
            }
            let install = recipe.descriptor.install_command_for(app.scope);
            if !install.is_empty() {
                lines.push(Line::from(format!("install: {}", install.join(" "))));
            }
            let uninstall = recipe.descriptor.uninstall_command_for(app.scope);
            if !uninstall.is_empty() {
                lines.push(Line::from(format!("uninstall: {}", uninstall.join(" "))));
            }
            let status = recipe.descriptor.status_command_for(app.scope);
            if !status.is_empty() {
                lines.push(Line::from(format!("status: {}", status.join(" "))));
            }
            let touches = collect_recipe_touches_for_scope(&recipe.descriptor, app);
            if !touches.is_empty() {
                let clean: Vec<String> = touches
                    .iter()
                    .map(|t| skm_core::registry::sanitize_remote_text(t))
                    .collect();
                lines.push(Line::from(format!("touches: {}", clean.join(", "))));
            }
            lines.push(Line::from(""));
            if staged_uninstall {
                lines.push(Line::from(Span::styled(
                    "Staged for uninstall (press s to apply or u to undo)",
                    Style::default().fg(Color::Red),
                )));
            } else {
                lines.push(Line::from(Span::styled(
                    "Press Space to enable this recipe in skm.toml",
                    Style::default().fg(Color::Yellow),
                )));
            }
        }
        HookListItem::Configured { row, .. } => {
            lines.push(Line::from(vec![
                Span::styled(
                    row.hook_id.clone(),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(
                    format!("[{}]", row.kind.as_str()),
                    Style::default().fg(if row.kind == HookKind::Recipe {
                        Color::Magenta
                    } else {
                        Color::Cyan
                    }),
                ),
            ]));
            if let Some(agent) = app.visible_agents().get(selected_agent) {
                let base = row
                    .cells
                    .get(agent.id())
                    .copied()
                    .unwrap_or(HookCellStatus::Off);
                let glyph = app.hook_cell_glyph(&row.hook_id, agent.id(), base);
                lines.push(Line::from(Span::styled(
                    format!(
                        "selected cell ({}): {} {}",
                        agent.id(),
                        glyph.symbol_for(app.ascii_glyphs),
                        glyph.label()
                    ),
                    Style::default().fg(Color::Gray),
                )));
            }
            match row.kind {
                HookKind::Recipe => {
                    if let Some(rid) = &row.recipe_id {
                        lines.push(Line::from(format!("recipe: {rid}")));
                    }
                    let kind = skm_core::recipes::recipe_kind_label(
                        row.recipe_category.as_deref(),
                        &row.recipe_provides,
                    );
                    lines.push(Line::from(format!("kind: {}", sanitize_remote_text(&kind))));
                    if !row.recipe_provides.is_empty() {
                        lines.push(Line::from(format!(
                            "provides: {}",
                            sanitize_remote_text(&row.recipe_provides.join(", "))
                        )));
                    }
                    if let Some(bin) = &row.binary {
                        let st = if row.binary_found { "found" } else { "MISSING" };
                        lines.push(Line::from(format!("binary: {bin} ({st})")));
                    }
                    if !row.binary_found
                        && let Some(recipe) = row.recipe_id.as_deref().and_then(|rid| {
                            app.status
                                .as_ref()?
                                .recipes
                                .iter()
                                .find(|r| r.descriptor.id == rid)
                        })
                    {
                        if let Some(homepage) = recipe
                            .descriptor
                            .homepage
                            .as_deref()
                            .map(sanitize_remote_text)
                            .filter(|h| !h.is_empty())
                        {
                            lines.push(Line::from(format!("homepage: {homepage}")));
                        }
                        if let Some(hint) = recipe
                            .descriptor
                            .install_hint
                            .as_deref()
                            .map(sanitize_remote_text)
                            .filter(|h| !h.is_empty())
                        {
                            lines.push(Line::from(Span::styled(
                                format!("install hint: {hint}"),
                                Style::default().fg(Color::Yellow),
                            )));
                        }
                    }
                    if let Some(cmd) = &row.command {
                        lines.push(Line::from(format!("install: {cmd}")));
                    }
                    lines.push(Line::from(format!(
                        "state: {}",
                        if row.recipe_installed {
                            "installed"
                        } else {
                            "pending install"
                        }
                    )));
                    if let Some(output) = app.last_recipe_outputs.get(&row.hook_id) {
                        lines.push(Line::from(""));
                        lines.push(Line::from(Span::styled(
                            "Last recipe output:",
                            Style::default().fg(Color::Yellow),
                        )));
                        let clean = skm_core::registry::sanitize_terminal_multiline(output);
                        for line in clean.lines().take(8) {
                            lines.push(Line::from(Span::styled(
                                format!("  {line}"),
                                Style::default().fg(Color::Gray),
                            )));
                        }
                    }
                    lines.push(Line::from(Span::styled(
                        "Space / d disables and stages uninstall",
                        Style::default().fg(Color::DarkGray),
                    )));
                }
                HookKind::Command => {
                    if let Some(ev) = row.event {
                        lines.push(Line::from(format!("event: {}", ev.as_str())));
                    }
                    if let Some(m) = &row.matcher {
                        lines.push(Line::from(format!("matcher: {m}")));
                    }
                    if let Some(cmd) = &row.command {
                        lines.push(Line::from(format!("command: {cmd}")));
                    }
                    if let Some(agent) = app.visible_agents().get(selected_agent) {
                        lines.push(Line::from(Span::styled(
                            format!("── Agent: {} ──", agent.id()),
                            Style::default().fg(Color::DarkGray),
                        )));
                        let hooks_text = hooks_support_text(agent);
                        if agent.supports_native_hooks() {
                            lines.push(Line::from(format!("hooks: {hooks_text}")));
                            if let Some(p) =
                                agent.target_hooks_file(app.scope, app.workspace_root.as_deref())
                            {
                                lines.push(Line::from(format!("file: {}", p.display())));
                            }
                        } else {
                            lines.push(Line::from(Span::styled(
                                format!("hooks: {hooks_text}"),
                                Style::default().fg(Color::Yellow),
                            )));
                        }
                    }
                }
            }
        }
    }
    render_scrollable_preview(frame, app, area, title, lines);
}

// ---------------------------------------------------------------------------
// Footer + modals
// ---------------------------------------------------------------------------

fn format_footer_hints(
    tab: Tab,
    has_updates: bool,
    has_fixable_doctor: bool,
    max_width: usize,
) -> String {
    let (leading, tail): (&[&str], &[&str]) = match tab {
        Tab::Matrix if has_updates => (
            &[
                "Space toggle",
                "+ add",
                "d remove",
                "u undo",
                "U apply updates",
                "s diff",
                "m mode",
            ],
            &["? help", "q quit"],
        ),
        Tab::Matrix => (
            &[
                "Space toggle",
                "+ add",
                "a all",
                "d remove",
                "u undo",
                "U updates",
                "s diff",
                "m mode",
            ],
            &["? help", "q quit"],
        ),
        Tab::Discover => (
            &[
                "Type query/URL",
                "↑/↓ select",
                "Enter add",
                "Ctrl+p preview",
                "Ctrl+u source",
                "Tab/Alt+1-8 tabs",
            ],
            &["Esc back"],
        ),
        Tab::Agents => (
            &[
                "j/k select",
                "p pin/unpin",
                "i ignore",
                "o open TOML",
                "a toggle undetected",
            ],
            &["? help", "q quit"],
        ),
        Tab::Doctor if has_fixable_doctor => (
            &["j/k select", "f repair", "r re-run"],
            &["? help", "q quit"],
        ),
        Tab::Doctor => (&["j/k select", "r re-run"], &["? help", "q quit"]),
        Tab::Mcp => (
            &[
                "+ add",
                "Space toggle",
                "a all",
                "d remove",
                "u undo",
                "s diff",
                "m mode",
            ],
            &["? help", "q quit"],
        ),
        Tab::Hooks => (
            &[
                "+ add hook",
                "Space toggle",
                "a all",
                "d remove",
                "u undo",
                "s diff",
                "m mode",
            ],
            &["? help", "q quit"],
        ),
        Tab::Subagents => (
            &[
                "/ filter",
                "Space toggle",
                "a all",
                "d remove",
                "u undo",
                "s diff",
                "m mode",
            ],
            &["? help", "q quit"],
        ),
        Tab::Recipes => (
            &[
                "Space enable/remove",
                "d remove",
                "u undo",
                "s diff",
                "m mode",
            ],
            &["? help", "q quit"],
        ),
    };

    const SEP: &str = " · ";
    let sep_w = display_width(SEP);

    // Choose the fullest tail that fits; always keep at least `? help` (or `Esc back` on Discover)
    let full_tail = tail.join(SEP);
    let chosen_tail = if display_width(&full_tail) <= max_width {
        full_tail
    } else if let Some(&first) = tail.first()
        && display_width(first) <= max_width
    {
        first.to_string()
    } else {
        return truncate_end_ellipsis(tail.first().copied().unwrap_or("?"), max_width);
    };
    let tail_w = display_width(&chosen_tail);

    let mut kept: Vec<&str> = Vec::new();
    let mut kept_w = 0usize;
    for &chip in leading {
        let chip_w = display_width(chip);
        let needed = if kept.is_empty() {
            chip_w + sep_w + tail_w
        } else {
            kept_w + sep_w + chip_w + sep_w + tail_w
        };
        if needed <= max_width {
            if !kept.is_empty() {
                kept_w += sep_w;
            }
            kept.push(chip);
            kept_w += chip_w;
        } else {
            break;
        }
    }

    if kept.is_empty() {
        chosen_tail
    } else {
        format!("{}{SEP}{chosen_tail}", kept.join(SEP))
    }
}

fn render_footer(frame: &mut Frame, app: &App, area: Rect) {
    let raw_right = match app.status.as_ref() {
        Some(status) if status.conflicts > 0 => format!("{} conflict(s)", status.conflicts),
        _ => app
            .workspace_root
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "global".to_string()),
    };

    let max_right = if area.width >= 110 {
        34usize
    } else {
        ((area.width as usize) / 4).clamp(12, 24)
    };
    let right_text = shorten_right_label(&raw_right, max_right);
    let right_w = (display_width(&right_text) as u16).min(area.width.saturating_sub(16));
    let left_w = area.width.saturating_sub(right_w + 1);

    let chunks = Layout::horizontal([
        Constraint::Length(left_w),
        Constraint::Length(1),
        Constraint::Length(right_w),
    ])
    .split(area);

    let left = if let Some(toast) = &app.toast {
        Line::from(Span::styled(
            truncate_end_ellipsis(&toast.message, left_w as usize),
            if toast.is_error {
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Green)
            },
        ))
    } else if app.plan_error.is_some() || app.detail_error.is_some() {
        let err = app
            .plan_error
            .as_deref()
            .or(app.detail_error.as_deref())
            .unwrap_or("error");
        Line::from(Span::styled(
            truncate_end_ellipsis(&format!("Error: {err}"), left_w as usize),
            Style::default().fg(Color::Red),
        ))
    } else {
        let hints = format_footer_hints(
            app.tab,
            !app.update_available.is_empty() || !app.update_available_subagents.is_empty(),
            app.doctor
                .as_ref()
                .is_some_and(skm_core::engine::DoctorReport::has_fixable_issues),
            left_w as usize,
        );
        Line::from(Span::styled(hints, Style::default().fg(Color::DarkGray)))
    };
    frame.render_widget(Paragraph::new(left), chunks[0]);

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            right_text,
            Style::default().fg(Color::DarkGray),
        )))
        .alignment(Alignment::Right),
        chunks[2],
    );
}

fn render_modal(frame: &mut Frame, app: &App, modal: ModalState, area: Rect) {
    match modal {
        ModalState::Help => render_help_modal(frame, app, area),
        ModalState::QuitConfirm => render_quit_modal(frame, app, area),
        ModalState::DiffApply => render_diff_modal(frame, app, area),
        ModalState::SourcePicker => render_source_picker(frame, app, area),
        ModalState::SubagentPicker => render_subagent_picker(frame, app, area),
        ModalState::SourceKindPicker => render_source_kind_picker(frame, app, area),
        ModalState::InitProject => render_init_modal(frame, app, area),
        ModalState::ReplaceConfirm => render_replace_modal(frame, app, area),
        ModalState::InstallConfirm => render_install_confirm_modal(frame, app, area),
        ModalState::UpdateReview => render_update_review_modal(frame, app, area),
        ModalState::RecipeConfirm => render_recipe_confirm_modal(frame, app, area),
        ModalState::ImportPreview => render_import_preview_modal(frame, app, area),
        ModalState::McpAdd => render_mcp_add_modal(frame, app, area),
        ModalState::HookAdd => render_hook_add_modal(frame, app, area),
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::vertical([
        Constraint::Percentage((100 - percent_y) / 2),
        Constraint::Percentage(percent_y),
        Constraint::Percentage((100 - percent_y) / 2),
    ])
    .split(area);
    let horizontal = Layout::horizontal([
        Constraint::Percentage((100 - percent_x) / 2),
        Constraint::Percentage(percent_x),
        Constraint::Percentage((100 - percent_x) / 2),
    ])
    .split(vertical[1]);
    horizontal[1]
}

fn render_help_modal(frame: &mut Frame, app: &App, area: Rect) {
    let rect = centered_rect(82, 86, area);
    frame.render_widget(Clear, rect);
    let block = Block::bordered().title(" Help — keybindings (? / Esc / q to close) ");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.height < 2 {
        return;
    }
    let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);

    let section = |title: &str| {
        Line::from(Span::styled(
            title.to_string(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))
    };

    let lines = vec![
        section("Global"),
        Line::from(
            "  1-8 / Alt+1-8      Switch tabs (use Alt+1-8 or Tab while typing in Discover)",
        ),
        Line::from("  Tab / Shift+Tab    Cycle tabs forward / backward"),
        Line::from("  g                  Toggle Global vs Project scope (or initialize project)"),
        Line::from("  m                  Toggle Instant apply vs Staged review mode"),
        Line::from("  s                  Open Diff & Apply / Conflict Resolution modal"),
        Line::from("  u / U              Undo last edit / check or apply upstream updates"),
        Line::from(
            "  Updates            Auto-checked on launch and every 15 min; top bar shows last check/errors",
        ),
        Line::from(
            "                     Undo history is in-memory for this session (cleared on quit)",
        ),
        Line::from("  r                  Re-scan filesystem & recompute SyncPlan"),
        Line::from("  ? / q              Toggle this help overlay / quit"),
        Line::from(""),
        section("Matrix (1)"),
        Line::from("  h/j/k/l or arrows  Move across skills and agent columns"),
        Line::from("  Space / a          Toggle focused skill for one agent / all agents"),
        Line::from("  d / + or n         Remove focused skill / jump to Discover to add"),
        Line::from("  Enter / p          Open or toggle skill preview drawer"),
        Line::from("  PgUp/PgDn · J/K    Scroll preview drawer (Ctrl+d/u or mouse wheel too)"),
        Line::from(
            "  Mouse              Click tabs/rows/cells to focus; click focused cell to toggle",
        ),
        Line::from("  / / Esc            Fuzzy filter skills / clear active filter"),
        Line::from(
            "  Input editing      ←/→ Home/End Delete · Ctrl+A/E/W/K · bracketed paste supported",
        ),
        Line::from(""),
        section("Discover (2) & Source Picker"),
        Line::from(
            "  Type + Enter       Search registries or paste owner/repo, URL, ./path, preset:<url>",
        ),
        Line::from("  Empty state        Starter queries, featured repos, and source examples"),
        Line::from("  Up/Down / Ctrl+u   Select result / toggle Search vs Direct Source input"),
        Line::from("  Ctrl+p             Toggle pre-install preview (metadata + SKILL.md)"),
        Line::from("  After install      Press u on Matrix to undo (session-only history)"),
        Line::from("  Esc                Clear input or return to Matrix"),
        Line::from("  Picker: j/k        Move through discovered skills"),
        Line::from("  Picker: Space / a  Toggle skill / select or deselect all"),
        Line::from("  Picker: Enter/Esc  Add selected skills / cancel"),
        Line::from(
            "  Both kinds         Pasting a source with skills and subagents asks which kind to add",
        ),
        Line::from(""),
        section("Agents (3) & Doctor (4)"),
        Line::from("  Agents: j/k        Move across detected and undetected agents"),
        Line::from("  Agents: p / i      Pin or unpin / ignore or unignore selected agent"),
        Line::from("  Agents: o / a      Open agent TOML / show or hide undetected agents"),
        Line::from(
            "  Doctor: j/k / f / i  Move diagnostics / repair safe / import existing agent configs",
        ),
        Line::from(""),
        section("MCP (5), Hooks (6), Subagents (7) & Recipes (8)"),
        Line::from("  MCP: h/j/k/l       Navigate MCP servers and agent columns"),
        Line::from("  MCP: Space / a     Toggle server for focused agent / all MCP agents"),
        Line::from("  MCP: + / n         Open the Add MCP Server form"),
        Line::from("  MCP: d / Enter,p   Remove focused MCP server / toggle preview"),
        Line::from("  Hooks: h/j/k/l     Navigate native command hooks and agent columns"),
        Line::from("  Hooks: Space / a   Toggle hook for agent / all agents"),
        Line::from("  Hooks: + / n       Open the Add Native Command Hook form"),
        Line::from("  Hooks: d / Enter,p Remove hook / toggle preview"),
        Line::from("  Subagents: h/j/k/l Navigate subagents and agent columns"),
        Line::from(
            "  Subagents: Space/a Toggle subagent for focused agent / all subagent-capable agents",
        ),
        Line::from("  Subagents: d/Enter,p Remove focused subagent / toggle preview drawer"),
        Line::from("  Recipes: h/j/k/l   Navigate recipes/integrations and agent columns"),
        Line::from("  Recipes: Space / d Enable an available recipe or remove/uninstall it"),
        Line::from("  Recipes: Enter,p   Toggle recipe preview"),
        Line::from(""),
        section("Diff & Apply / Conflicts"),
        Line::from("  j/k or arrows      Select planned operation or conflict"),
        Line::from("  a / r / s          Resolve conflict: Adopt / Replace / Skip"),
        Line::from("  Ctrl+R             Re-scan without closing (keeps your choices)"),
        Line::from("  Enter / Esc        Apply staged changes / close modal"),
        Line::from(""),
        Line::from(Span::styled(
            "Cell glyphs",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            "  ● linked/synced  ◐ copied  ⫘ shared-root  ◇ pending  × remove",
            Style::default().fg(Color::Cyan),
        )),
        Line::from(Span::styled(
            "  ⚠ conflict  ⊘ hooks unsupported  — MCP/subagents unsupported  ○ off",
            Style::default().fg(Color::Cyan),
        )),
        Line::from(Span::styled(
            "  ASCII: * linked  ~ copied  + shared  > pending  x remove  ! conflict  ? unsupported  - off",
            Style::default().fg(Color::Gray),
        )),
        Line::from(Span::styled(
            "  Accessibility: set tui.ascii_glyphs = true and tui.monochrome = true in config.toml",
            Style::default().fg(Color::Gray),
        )),
        Line::from(Span::styled(
            "  Plain-text/screen reader equivalent: run `skm status --json` in a shell",
            Style::default().fg(Color::Gray),
        )),
    ];

    let content_width = chunks[0].width.max(1);
    let visible_height = chunks[0].height as usize;
    let paragraph = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
    // Ask ratatui itself how many rows the wrapped text takes, so the scroll limit matches
    // what is actually drawn (wide glyphs and whitespace at wrap points included).
    let total_lines = paragraph.line_count(content_width);
    let max_scroll = total_lines
        .saturating_sub(visible_height)
        .min(u16::MAX as usize) as u16;
    app.help_max_scroll.set(Some(max_scroll));
    app.help_page_height.set(chunks[0].height.max(1));
    let scroll = app.help_scroll.min(max_scroll);

    frame.render_widget(paragraph.scroll((scroll, 0)), chunks[0]);

    let footer = if max_scroll > 0 {
        let first = scroll as usize + 1;
        let last = (scroll as usize + visible_height).min(total_lines);
        let dir = match (scroll > 0, scroll < max_scroll) {
            (true, true) => "↑↓ more",
            (false, true) => "↓ more",
            (true, false) => "↑ top",
            (false, false) => "",
        };
        let full = format!(
            "Lines {first}-{last}/{total_lines} ({dir}) · j/k PgUp/PgDn scroll · ?/Esc/q close"
        );
        let compact = format!("Lines {first}-{last}/{total_lines} ({dir}) · j/k · ?/Esc close");
        let minimal = format!("{first}-{last}/{total_lines} · Esc");
        let width = chunks[1].width as usize;
        truncate_end_ellipsis(
            pick_fitting_str(width, &[full.as_str(), compact.as_str(), minimal.as_str()]),
            width,
        )
    } else {
        pick_fitting_str(
            chunks[1].width as usize,
            &[
                "All keybindings shown · ? / Esc / Enter / q to close",
                "All shown · ? / Esc / q close",
            ],
        )
        .to_string()
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            footer,
            Style::default().fg(Color::Yellow),
        ))),
        chunks[1],
    );
}

fn render_quit_modal(frame: &mut Frame, app: &App, area: Rect) {
    let rect = centered_rect(58, 22, area);
    frame.render_widget(Clear, rect);
    let block = Block::bordered()
        .title(" Unsaved staged changes ")
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let (adds, updates, removes, conflicts) = app.staged_counts();
    let lines = vec![
        Line::from(format!(
            "{} staged operation(s) have not been applied (+{adds} ~{updates} -{removes} ⚠{conflicts}).",
            app.plan.ops.len()
        )),
        Line::from("Quit without applying? (skm.toml edits are already saved)"),
        Line::from(""),
        Line::from(Span::styled(
            "[y] Quit    [n / Esc] Stay",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )),
    ];
    frame.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: true }),
        inner,
    );
}

fn render_diff_modal(frame: &mut Frame, app: &App, area: Rect) {
    let rect = centered_rect(88, 84, area);
    frame.render_widget(Clear, rect);
    let (_, _, _, conflicts) = app.staged_counts();
    let title = format!(
        " Diff & Apply — {} op(s), {conflicts} conflict(s) ",
        app.plan.ops.len()
    );
    let block = Block::bordered().title(title);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.height < 2 {
        return;
    }

    let selected_conflict = match app.plan.ops.get(app.diff_modal.selected_op) {
        Some(SyncOp::SkipConflict {
            artifact_id,
            agent_ids,
            target,
            reason,
        }) => Some((artifact_id, agent_ids, target, reason)),
        _ => None,
    };

    let (list_area, guidance_area, footer_area) =
        if selected_conflict.is_some() && inner.height >= 10 {
            let guidance_height = if inner.height >= 16 { 9 } else { 6 };
            let chunks = Layout::vertical([
                Constraint::Min(3),
                Constraint::Length(guidance_height),
                Constraint::Length(1),
            ])
            .split(inner);
            (chunks[0], Some(chunks[1]), chunks[2])
        } else {
            let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
            (chunks[0], None, chunks[1])
        };

    let mut lines: Vec<Line> = Vec::new();
    if app.plan.ops.is_empty() {
        lines.push(Line::from(Span::styled(
            "No pending operations — already in sync.",
            Style::default().fg(Color::Green),
        )));
    } else {
        for (group, indices) in plan_groups(&app.plan) {
            lines.push(Line::from(Span::styled(
                format!("── {group} ──"),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )));
            for idx in indices {
                let selected = idx == app.diff_modal.selected_op;
                let op = &app.plan.ops[idx];
                let mut spans = Vec::new();
                let text: Option<String> = match op {
                    SyncOp::Install {
                        artifact_id,
                        agent_ids,
                        target,
                        strategy,
                        ..
                    } => Some(format!(
                        "  + install  {artifact_id} [{}] -> {} ({strategy:?})",
                        agent_ids.join(","),
                        target.display()
                    )),
                    SyncOp::Update {
                        artifact_id,
                        agent_ids,
                        target,
                        old_hash,
                        new_hash,
                        ..
                    } => Some(format!(
                        "  ~ update   {artifact_id} [{}] -> {} ({}→{})",
                        agent_ids.join(","),
                        target.display(),
                        short_hash(old_hash),
                        short_hash(new_hash)
                    )),
                    SyncOp::Remove {
                        artifact_id,
                        agent_ids,
                        target,
                        ..
                    } => Some(format!(
                        "  - remove   {artifact_id} [{}] -> {}",
                        agent_ids.join(","),
                        target.display()
                    )),
                    SyncOp::Adopt {
                        artifact_id,
                        agent_ids,
                        target,
                        ..
                    } => Some(format!(
                        "  * adopt    {artifact_id} [{}] -> {}",
                        agent_ids.join(","),
                        target.display()
                    )),
                    SyncOp::SkipConflict {
                        artifact_id,
                        agent_ids,
                        target,
                        reason,
                    } => {
                        let plain = conflict_reason_plain(reason);
                        spans.push(Span::styled(
                            format!(
                                "  ! conflict {artifact_id} [{}] -> {} — {plain} ",
                                agent_ids.join(","),
                                target.display()
                            ),
                            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                        ));
                        if conflict_is_resolvable(reason) {
                            let resolution =
                                app.resolution_for(&ConflictKey::for_conflict(target, reason));
                            for (res, label) in [
                                (ConflictResolution::Adopt, "[A]dopt"),
                                (ConflictResolution::Replace, "[R]eplace"),
                                (ConflictResolution::Skip, "[S]kip"),
                            ] {
                                let style = if resolution == res {
                                    Style::default()
                                        .fg(Color::Black)
                                        .bg(Color::Yellow)
                                        .add_modifier(Modifier::BOLD)
                                } else {
                                    Style::default().fg(Color::Gray)
                                };
                                spans.push(Span::styled(label.to_string(), style));
                                spans.push(Span::raw(" "));
                            }
                        } else {
                            spans.push(Span::styled(
                                "[Skipped — manual fix required]",
                                Style::default().fg(Color::Yellow),
                            ));
                        }
                        None
                    }
                    SyncOp::UpdateGitExclude {
                        exclude_file,
                        entries,
                        ..
                    } => {
                        spans.push(Span::styled(
                            format!(
                                "  # exclude  {} ({} entry(s))",
                                exclude_file.display(),
                                entries.len()
                            ),
                            Style::default().fg(Color::Magenta),
                        ));
                        spans.push(Span::styled(
                            format!(" [{}]", entries.join(", ")),
                            Style::default().fg(Color::DarkGray),
                        ));
                        None
                    }
                    SyncOp::PatchConfig {
                        artifact_kind,
                        artifact_ids,
                        agent_ids,
                        target,
                        format,
                        diff,
                        ..
                    } => {
                        let added_lines = diff
                            .after
                            .lines()
                            .filter(|l| !diff.before.lines().any(|bl| bl == *l))
                            .count();
                        let removed_lines = diff
                            .before
                            .lines()
                            .filter(|l| !diff.after.lines().any(|al| al == *l))
                            .count();
                        spans.push(Span::styled(
                            format!(
                                "  ~ patch    [{artifact_kind:?}] {} [{}] -> {} ({format:?}, +{added_lines}/-{removed_lines}L)",
                                artifact_ids.join(","),
                                agent_ids.join(","),
                                target.display()
                            ),
                            Style::default().fg(Color::Cyan),
                        ));
                        None
                    }
                    SyncOp::RunHookRecipe {
                        hook_id,
                        recipe_id,
                        action,
                        agent_ids,
                        command,
                        ..
                    } => {
                        let (verb, color) = match action {
                            RecipeAction::Install if command.is_empty() => {
                                ("re-tag", Color::Yellow)
                            }
                            RecipeAction::Install => ("install", Color::Green),
                            RecipeAction::Uninstall => ("uninstall", Color::Red),
                        };
                        let agent_tag = if agent_ids.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", agent_ids.join(","))
                        };
                        let detail = if command.is_empty() {
                            "(ledger re-tag, no command run)".to_string()
                        } else {
                            command.join(" ")
                        };
                        spans.push(Span::styled(
                            format!(
                                "  > recipe   {verb} {hook_id} ({recipe_id}){agent_tag}: {detail}"
                            ),
                            Style::default().fg(color),
                        ));
                        None
                    }
                    SyncOp::Notice {
                        artifact_id,
                        agent_id,
                        code,
                        message,
                        ..
                    } => {
                        spans.push(Span::styled(
                            format!("  i notice   {artifact_id} [{agent_id}] ({code}): {message}"),
                            Style::default().fg(Color::Yellow),
                        ));
                        None
                    }
                };
                if let Some(text) = text {
                    spans.push(Span::raw(text));
                }
                let mut line = Line::from(spans);
                if selected {
                    line = line.style(Style::default().bg(Color::DarkGray));
                }
                lines.push(line);
            }
        }
    }
    let visible_height = list_area.height as usize;
    let mut selected_line_idx = 0usize;
    if let Some(pos) = app
        .plan
        .ops
        .iter()
        .enumerate()
        .position(|(idx, _)| idx == app.diff_modal.selected_op)
    {
        // Map selected op index to its rendered line (group headers add lines)
        let mut line_no = 0usize;
        for (group, indices) in plan_groups(&app.plan) {
            let _ = group;
            line_no += 1;
            if let Some(offset) = indices.iter().position(|i| *i == pos) {
                line_no += offset;
                break;
            }
            line_no += indices.len();
        }
        selected_line_idx = line_no;
    }
    let scroll = if visible_height > 0 && selected_line_idx >= visible_height {
        (selected_line_idx + 1 - visible_height) as u16
    } else {
        0
    };
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        list_area,
    );

    if let (Some(g_area), Some((artifact_id, agent_ids, target, reason))) =
        (guidance_area, selected_conflict)
    {
        render_conflict_guidance(frame, g_area, app, artifact_id, agent_ids, target, reason);
    }

    let diff_footer = pick_fitting_str(
        footer_area.width as usize,
        &[
            "j/k move · a Adopt · r Replace · s Skip · Ctrl+R re-scan · Enter apply · Esc cancel",
            "j/k · a Adopt · r Replace · s Skip · Ctrl+R · Enter apply · Esc",
            "j/k · a/r/s resolve · Enter apply · Esc cancel",
        ],
    );
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            diff_footer,
            Style::default().fg(Color::Yellow),
        ))),
        footer_area,
    );
}

fn render_conflict_guidance(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    artifact_id: &str,
    agent_ids: &[String],
    target: &std::path::Path,
    reason: &skm_core::engine::plan::ConflictReason,
) {
    use skm_core::engine::plan::ConflictReason;

    let resolution = app.resolution_for(&ConflictKey::for_conflict(target, reason));

    let block = Block::bordered()
        .title(" Conflict details & consequences ")
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let agents = agent_ids.join(", ");
    let mut lines = vec![
        Line::from(vec![
            Span::styled("Item: ", Style::default().fg(Color::Gray)),
            Span::styled(
                artifact_id.to_string(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("  [{agents}]  ->  "),
                Style::default().fg(Color::Gray),
            ),
            Span::raw(target.display().to_string()),
        ]),
        Line::from(vec![
            Span::styled("Why:  ", Style::default().fg(Color::Gray)),
            Span::styled(
                conflict_reason_plain(reason),
                Style::default().fg(Color::Red),
            ),
        ]),
    ];

    if conflict_is_resolvable(reason) {
        let is_config = matches!(
            reason,
            ConflictReason::UnmanagedConfigKey { .. } | ConflictReason::ConfigKeyDrift { .. }
        );
        let adopt_desc = if is_config {
            "Take ownership in skm and overwrite this entry in the config file with skm's definition; managed on future syncs."
        } else if matches!(
            reason,
            ConflictReason::LocalEditsDetected | ConflictReason::UnreadableManagedCopy
        ) {
            "Overwrite local edits (or an unreadable copy) with skm's version (or remove if unstaged) and keep managing this target."
        } else {
            "Take ownership in skm by replacing the existing path with skm's version; managed on future syncs."
        };
        let replace_desc = if is_config {
            "Overwrite this entry in the config file with skm's definition and track it in skm going forward."
        } else {
            "Overwrite the existing files at this target with skm's version and manage going forward."
        };
        let skip_desc = if is_config {
            "Leave this existing entry untouched in the config file and skip syncing it (safe default)."
        } else {
            "Leave your existing files untouched on disk and skip syncing this target (safe default)."
        };

        for (choice, tag, desc) in [
            (ConflictResolution::Adopt, "[A]dopt  ", adopt_desc),
            (ConflictResolution::Replace, "[R]eplace", replace_desc),
            (ConflictResolution::Skip, "[S]kip   ", skip_desc),
        ] {
            let active = resolution == choice;
            let marker = if active { "▶ " } else { "  " };
            let tag_style = if active {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{marker}{tag} "), tag_style),
                Span::raw(desc),
            ]));
        }

        lines.push(Line::from(Span::styled(
            "Warning: Adopt and Replace overwrite existing content with no automatic backup — copy or git-commit files first to keep them.",
            Style::default().fg(Color::Yellow),
        )));
    } else {
        let guidance = match reason {
            ConflictReason::MissingRecipeBinary { binary } => format!(
                "Action: Install '{binary}' on your PATH, then press Ctrl+R to re-scan. (Skipped until resolved.)"
            ),
            ConflictReason::RecipeVersionTooLow {
                binary, required, ..
            } => format!(
                "Action: Upgrade '{binary}' to {required} or newer, then press Ctrl+R to re-scan. (Skipped until resolved.)"
            ),
            ConflictReason::InvalidMcpServer { .. } => {
                "Action: Fix this MCP server where it is declared (project or global skm.toml, or its preset) so the agent's config format can express it — see the reason above — then press Ctrl+R to re-scan."
                    .to_string()
            }
            ConflictReason::UntrustedRecipeCommand { hint, .. } => {
                format!("Skipped for safety. {hint}")
            }
            _ => "Skipped — fix the underlying issue, then press Ctrl+R to re-scan.".to_string(),
        };
        lines.push(Line::from(Span::styled(
            guidance,
            Style::default().fg(Color::Yellow),
        )));
    }

    frame.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
        inner,
    );
}

fn short_hash(hash: &str) -> String {
    let stripped = hash.strip_prefix("blake3:").unwrap_or(hash);
    stripped.chars().take(8).collect()
}

fn render_source_picker(frame: &mut Frame, app: &App, area: Rect) {
    let Some(picker) = &app.source_picker else {
        return;
    };
    let rect = centered_rect(78, 72, area);
    frame.render_widget(Clear, rect);
    let block = Block::bordered().title(format!(" Select skills from {} ", picker.source));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.height < 2 {
        return;
    }
    let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
    let items: Vec<ListItem> = picker
        .candidates
        .iter()
        .enumerate()
        .map(|(idx, candidate)| {
            let mark = if picker.chosen.contains(&idx) {
                "[x]"
            } else {
                "[ ]"
            };
            let mut spans = vec![
                Span::styled(
                    format!("{mark} {}", candidate.name),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("  ({})", candidate.rel_subpath),
                    Style::default().fg(Color::DarkGray),
                ),
            ];
            if let Some(desc) = &candidate.description {
                spans.push(Span::styled(
                    format!(" — {desc}"),
                    Style::default().fg(Color::Gray),
                ));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    let selected = if picker.candidates.is_empty() {
        None
    } else {
        Some(picker.selected.min(picker.candidates.len() - 1))
    };
    let list = List::new(items).highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    let mut state = ListState::default().with_selected(selected);
    frame.render_stateful_widget(list, chunks[0], &mut state);
    let picker_footer = pick_fitting_str(
        chunks[1].width as usize,
        &[
            "j/k move · Space toggle · a select/deselect all · Enter add selected · Esc cancel",
            "j/k · Space toggle · a all · Enter add · Esc cancel",
        ],
    );
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            picker_footer,
            Style::default().fg(Color::Yellow),
        ))),
        chunks[1],
    );
}

fn render_subagent_picker(frame: &mut Frame, app: &App, area: Rect) {
    let Some(picker) = &app.subagent_picker else {
        return;
    };
    let rect = centered_rect(78, 72, area);
    frame.render_widget(Clear, rect);
    let block = Block::bordered().title(format!(
        " Select subagents from {} ",
        skm_core::registry::sanitize_remote_text(&picker.source)
    ));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.height < 2 {
        return;
    }
    let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
    let items: Vec<ListItem> = picker
        .candidates
        .iter()
        .enumerate()
        .map(|(idx, candidate)| {
            let mark = if picker.chosen.contains(&idx) {
                "[x]"
            } else {
                "[ ]"
            };
            let mut spans = vec![
                Span::styled(
                    format!("{mark} {}", candidate.id),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(
                        "  ({})",
                        skm_core::registry::sanitize_remote_text(&candidate.display_name)
                    ),
                    Style::default().fg(Color::Cyan),
                ),
                Span::styled(
                    format!(
                        "  {}",
                        skm_core::registry::sanitize_remote_text(&candidate.rel_subpath)
                    ),
                    Style::default().fg(Color::DarkGray),
                ),
            ];
            if let Some(desc) = candidate
                .description
                .as_deref()
                .map(skm_core::registry::sanitize_remote_text)
                .filter(|d| !d.is_empty())
            {
                spans.push(Span::styled(
                    format!(" — {desc}"),
                    Style::default().fg(Color::Gray),
                ));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    let selected = if picker.candidates.is_empty() {
        None
    } else {
        Some(picker.selected.min(picker.candidates.len() - 1))
    };
    let list = List::new(items).highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    let mut state = ListState::default().with_selected(selected);
    frame.render_stateful_widget(list, chunks[0], &mut state);
    let picker_footer = pick_fitting_str(
        chunks[1].width as usize,
        &[
            "j/k move · Space toggle · a select/deselect all · Enter add selected · Esc cancel",
            "j/k · Space toggle · a all · Enter add · Esc cancel",
        ],
    );
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            picker_footer,
            Style::default().fg(Color::Yellow),
        ))),
        chunks[1],
    );
}

fn render_source_kind_picker(frame: &mut Frame, app: &App, area: Rect) {
    let Some(choice) = &app.source_kind_choice else {
        return;
    };
    let rect = centered_rect(64, 34, area);
    frame.render_widget(Clear, rect);
    let block = Block::bordered()
        .title(" What kind of items should be added? ")
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.height < 2 {
        return;
    }
    let mut lines = vec![
        Line::from(format!(
            "Source: {}",
            skm_core::registry::sanitize_remote_text(&choice.source)
        )),
        Line::from(format!(
            "This source contains {} skill(s) and {} subagent(s).",
            choice.skills.len(),
            choice.subagents.len()
        )),
        Line::from(""),
    ];
    for (idx, label) in [
        format!("Skills ({})", choice.skills.len()),
        format!("Subagents ({})", choice.subagents.len()),
    ]
    .into_iter()
    .enumerate()
    {
        let marker = if idx == choice.selected { "›" } else { " " };
        let style = if idx == choice.selected {
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD | Modifier::REVERSED)
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(
            format!(" {marker} {label} "),
            style,
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "j/k move · Enter choose · s Skills · u Subagents · Esc cancel",
        Style::default().fg(Color::Yellow),
    )));
    frame.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: true }),
        inner,
    );
}

fn mcp_transport_label(transport: McpTransport) -> &'static str {
    match transport {
        McpTransport::Stdio => "command (stdio)",
        McpTransport::Http => "HTTP (URL)",
        McpTransport::Sse => "SSE (URL)",
    }
}

fn form_input_line(label: &str, text: &str, cursor: usize, focused: bool) -> Line<'static> {
    let (before, after) = input_cursor_parts(text, cursor);
    let label_style = if focused {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    };
    let mut spans = vec![
        Span::styled(if focused { "> " } else { "  " }, label_style),
        Span::styled(format!("{label}: "), label_style),
        Span::raw(before),
    ];
    if focused {
        spans.push(Span::styled("▌", Style::default().fg(Color::Yellow)));
    }
    spans.push(Span::raw(after));
    Line::from(spans)
}

fn form_scope_line(app: &App) -> Line<'static> {
    let scope_label = match app.scope {
        LedgerScope::Global => "Global".to_string(),
        LedgerScope::Project => match app.workspace_root.as_deref() {
            Some(ws) => format!("Project ({})", ws.display()),
            None => "Project".to_string(),
        },
    };
    Line::from(vec![
        Span::styled("Scope: ", Style::default().fg(Color::Gray)),
        Span::styled(
            scope_label,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
    ])
}

fn render_mcp_add_modal(frame: &mut Frame, app: &App, area: Rect) {
    let Some(form) = &app.mcp_add else {
        return;
    };
    let rect = centered_rect(76, 72, area);
    frame.render_widget(Clear, rect);
    let block = Block::bordered().title(" Add MCP Server ");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let mut lines = vec![form_scope_line(app), Line::from("")];
    lines.push(form_input_line(
        "ID",
        &form.id,
        form.id_cursor,
        form.focus == 0,
    ));
    let type_focused = form.focus == 1;
    let type_style = if type_focused {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::White)
    };
    lines.push(Line::from(vec![
        Span::styled(if type_focused { "> " } else { "  " }, type_style),
        Span::styled("Type: ", Style::default().fg(Color::Gray)),
        Span::styled(
            format!(
                "{}  (Left/Right or Space changes)",
                mcp_transport_label(form.transport)
            ),
            type_style,
        ),
    ]));
    let target_label = if form.transport == McpTransport::Stdio {
        "Command + args"
    } else {
        "URL"
    };
    lines.push(form_input_line(
        target_label,
        &form.target,
        form.target_cursor,
        form.focus == 2,
    ));
    let kv_label = if form.transport == McpTransport::Stdio {
        "Env vars (KEY=value, ...)"
    } else {
        "Headers (Key=value, ...)"
    };
    lines.push(form_input_line(
        kv_label,
        &form.key_values,
        form.key_values_cursor,
        form.focus == 3,
    ));
    lines.push(Line::from(Span::styled(
        "  Reference secrets as ${ENV_VAR}; raw token literals are rejected. Separate pairs with commas.",
        Style::default().fg(Color::DarkGray),
    )));
    lines.push(form_input_line(
        "Agents (blank = all)",
        &form.agents,
        form.agents_cursor,
        form.focus == 4,
    ));
    let allow_focused = form.focus == 5;
    let allow_style = if allow_focused {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::White)
    };
    lines.push(Line::from(vec![
        Span::styled(if allow_focused { "> " } else { "  " }, allow_style),
        Span::styled(
            "Allow missing command binary: ",
            Style::default().fg(Color::Gray),
        ),
        Span::styled(
            format!(
                "{}  (Left/Right or Space changes)",
                if form.allow_missing_binary {
                    "yes"
                } else {
                    "no"
                }
            ),
            allow_style,
        ),
    ]));
    if let Some(err) = &form.error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("Error: {err}"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Tab/Up/Down: move fields · Left/Right: cursor or change type · Enter: save · Esc: cancel",
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )));
    frame.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
        inner,
    );
}

fn render_hook_add_modal(frame: &mut Frame, app: &App, area: Rect) {
    let Some(form) = &app.hook_add else {
        return;
    };
    let rect = centered_rect(76, 74, area);
    frame.render_widget(Clear, rect);
    let block = Block::bordered().title(" Add Native Command Hook ");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let mut lines = vec![form_scope_line(app), Line::from("")];
    lines.push(form_input_line(
        "ID",
        &form.id,
        form.id_cursor,
        form.focus == 0,
    ));
    let event_focused = form.focus == 1;
    let event_style = if event_focused {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::White)
    };
    lines.push(Line::from(vec![
        Span::styled(if event_focused { "> " } else { "  " }, event_style),
        Span::styled("Event: ", Style::default().fg(Color::Gray)),
        Span::styled(
            format!("{}  (Left/Right or Space changes)", form.event.as_str()),
            event_style,
        ),
    ]));
    lines.push(Line::from(Span::styled(
        format!("  {}", form.event.description()),
        Style::default().fg(Color::DarkGray),
    )));
    lines.push(form_input_line(
        "Matcher (optional)",
        &form.matcher,
        form.matcher_cursor,
        form.focus == 2,
    ));
    lines.push(form_input_line(
        "Command",
        &form.command,
        form.command_cursor,
        form.focus == 3,
    ));
    lines.push(Line::from(Span::styled(
        "  Use ${ENV_VAR} references for secrets in commands.",
        Style::default().fg(Color::DarkGray),
    )));
    lines.push(form_input_line(
        "Agents (blank = all)",
        &form.agents,
        form.agents_cursor,
        form.focus == 4,
    ));
    if let Some(err) = &form.error {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            format!("Error: {err}"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Tab/Up/Down: move fields · Left/Right: cursor or change event · Enter: save · Esc: cancel",
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )));
    frame.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }),
        inner,
    );
}

fn render_replace_modal(frame: &mut Frame, app: &App, area: Rect) {
    let rect = centered_rect(72, 40, area);
    frame.render_widget(Clear, rect);
    let is_subagent = app.pending_replace.is_none();
    let block = Block::bordered()
        .title(if is_subagent {
            " Subagent ID already in use "
        } else {
            " Skill ID already in use "
        })
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let conflicts = if let Some(pending) = app.pending_replace.as_ref() {
        &pending.conflicts
    } else if let Some(pending) = app.pending_replace_subagent.as_ref() {
        &pending.conflicts
    } else {
        return;
    };
    let noun = if is_subagent { "subagent" } else { "skill" };
    let dim = Style::default().fg(Color::Gray);
    let mut lines = vec![Line::from(if conflicts.len() == 1 {
        format!("This {noun} ID is already defined from a different source:")
    } else {
        format!(
            "{} {noun} IDs are already defined from different sources:",
            conflicts.len()
        )
    })];
    for c in conflicts {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            c.skill_id.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        )));
        lines.push(Line::from(vec![
            Span::styled("  current: ", dim),
            Span::raw(c.existing_source.clone()),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  new:     ", dim),
            Span::raw(c.new_source.clone()),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "[y] Replace with the new source    [n / Esc] Keep existing",
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    )));
    frame.render_widget(
        Paragraph::new(Text::from(lines)).wrap(Wrap { trim: true }),
        inner,
    );
}

fn render_init_modal(frame: &mut Frame, app: &App, area: Rect) {
    use skm_core::registry::sanitize_remote_text;

    let rect = centered_rect(78, 70, area);
    frame.render_widget(Clear, rect);
    let block = Block::bordered()
        .title(" Initialize Project ")
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.height < 2 {
        return;
    }
    let chunks = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(inner);
    let body_area = chunks[0];
    let footer_area = chunks[1];
    let max_w = inner.width.saturating_sub(1) as usize;

    let loaded = !app.init_preview_loading();
    let mut lines: Vec<Line> = vec![Line::from(truncate_end_ellipsis(
        &format!(
            "No skm.toml found. Initialize one in {}?",
            sanitize_remote_text(&app.cwd.display().to_string())
        ),
        max_w,
    ))];
    let footer = if !loaded {
        lines.push(Line::from(Span::styled(
            "Scanning for existing project skills...",
            Style::default().fg(Color::Gray),
        )));
        "[n / Esc] Cancel"
    } else if let Some(err) = &app.init_preview_error {
        lines.push(Line::from(Span::styled(
            truncate_end_ellipsis(
                &format!(
                    "Could not scan existing skills: {}",
                    sanitize_remote_text(err)
                ),
                max_w,
            ),
            Style::default().fg(Color::Red),
        )));
        "[e] Initialize empty    [n / Esc] Cancel"
    } else if let Some(preview) = &app.init_preview {
        if preview.discovered_skills.is_empty() {
            lines.push(Line::from(Span::styled(
                "No existing project skills found.",
                Style::default().fg(Color::Gray),
            )));
            if !preview.invalid_skill_ids.is_empty() {
                lines.push(Line::from(Span::styled(
                    truncate_end_ellipsis(
                        &format!(
                            "Skipped invalid skill folder(s): {}",
                            sanitize_remote_text(&preview.invalid_skill_ids.join(", "))
                        ),
                        max_w,
                    ),
                    Style::default().fg(Color::Red),
                )));
            }
            "[y / Enter] Initialize project    [e] Initialize empty    [n / Esc] Stay in Global"
        } else {
            lines.push(Line::from(Span::styled(
                truncate_end_ellipsis(
                    &format!(
                        "Found {} existing skill(s) to adopt and sync:",
                        preview.discovered_skills.len()
                    ),
                    max_w,
                ),
                Style::default().fg(Color::Yellow),
            )));
            if !preview.invalid_skill_ids.is_empty() {
                lines.push(Line::from(Span::styled(
                    truncate_end_ellipsis(
                        &format!(
                            "Skipped invalid skill folder(s): {}",
                            sanitize_remote_text(&preview.invalid_skill_ids.join(", "))
                        ),
                        max_w,
                    ),
                    Style::default().fg(Color::Red),
                )));
            }
            "[y / Enter] Adopt & sync all    [e] Initialize empty    [n / Esc] Cancel"
        }
    } else {
        "[e] Initialize empty    [n / Esc] Cancel"
    };

    if loaded
        && app.init_preview_error.is_none()
        && let Some(preview) = &app.init_preview
        && !preview.discovered_skills.is_empty()
    {
        let total = preview.discovered_skills.len();
        let remaining = (body_area.height as usize).saturating_sub(lines.len());
        if remaining > 0 {
            let show = if total <= remaining {
                total
            } else {
                remaining.saturating_sub(1)
            };
            for (idx, skill) in preview.discovered_skills.iter().take(show).enumerate() {
                let found = if skill.found_in_agents.is_empty() {
                    "unknown".to_string()
                } else {
                    skill.found_in_agents.join(", ")
                };
                let targets = if skill.target_agents.is_empty() {
                    "none".to_string()
                } else {
                    skill.target_agents.join(", ")
                };
                let row = format!(
                    "{:>2}. {}  ({})  found: {}  → {}",
                    idx + 1,
                    sanitize_remote_text(&skill.skill_id),
                    sanitize_remote_text(&skill.rel_path),
                    sanitize_remote_text(&found),
                    sanitize_remote_text(&targets),
                );
                lines.push(Line::from(truncate_end_ellipsis(&row, max_w)));
            }
            if show < total && lines.len() < body_area.height as usize {
                lines.push(Line::from(Span::styled(
                    truncate_end_ellipsis(
                        &format!(
                            "… and {} more (run `skm init --dry-run` in a shell for all)",
                            total - show
                        ),
                        max_w,
                    ),
                    Style::default().fg(Color::Gray),
                )));
            }
        }
    }
    let max_body_rows = body_area.height as usize;
    lines.truncate(max_body_rows);
    frame.render_widget(Paragraph::new(Text::from(lines)), body_area);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            truncate_end_ellipsis(footer, max_w),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))),
        footer_area,
    );
}
fn render_import_preview_modal(frame: &mut Frame, app: &App, area: Rect) {
    use skm_core::registry::sanitize_remote_text;

    let rect = centered_rect(80, 76, area);
    frame.render_widget(Clear, rect);
    let block = Block::bordered()
        .title(" Import Existing Agent Configs ")
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.height < 2 {
        return;
    }
    let chunks = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(inner);
    let body_area = chunks[0];
    let footer_area = chunks[1];
    let max_w = inner.width.saturating_sub(1) as usize;
    let scope_label = match app.scope {
        LedgerScope::Global => "Global scope".to_string(),
        LedgerScope::Project => match app.workspace_root.as_deref() {
            Some(ws) => format!("Project ({})", ws.display()),
            None => "Project scope".to_string(),
        },
    };
    let loaded = !app.import_preview_loading();
    let mut lines = vec![Line::from(truncate_end_ellipsis(
        &format!(
            "Import existing unmanaged agent configs into {}?",
            sanitize_remote_text(&scope_label)
        ),
        max_w,
    ))];
    let mut detail: Vec<String> = Vec::new();
    let mut footer = "[n / Esc] Close";
    if !loaded {
        lines.push(Line::from(Span::styled(
            "Scanning existing agent files...",
            Style::default().fg(Color::Gray),
        )));
        footer = "[n / Esc] Cancel";
    } else if let Some(err) = &app.import_preview_error {
        lines.push(Line::from(Span::styled(
            truncate_end_ellipsis(
                &format!(
                    "Could not scan existing configs: {}",
                    sanitize_remote_text(err)
                ),
                max_w,
            ),
            Style::default().fg(Color::Red),
        )));
    } else if let Some(preview) = &app.import_preview {
        if preview.total_items() == 0 {
            lines.push(Line::from(Span::styled(
                format!(
                    "No existing unmanaged items found (skipped {}).",
                    preview.skipped.len()
                ),
                Style::default().fg(Color::Gray),
            )));
        } else {
            lines.push(Line::from(Span::styled(
                truncate_end_ellipsis(
                    &format!(
                        "Found {} skill(s), {} MCP server(s), {} hook(s) to import ({} skipped)",
                        preview.skills.len(),
                        preview.mcp.len(),
                        preview.hooks.len(),
                        preview.skipped.len()
                    ),
                    max_w,
                ),
                Style::default().fg(Color::Yellow),
            )));
            footer = "[y / Enter] Import selected    [n / Esc] Cancel";
            let local_only_count = preview.mcp.iter().filter(|m| m.local_only).count()
                + preview.hooks.iter().filter(|h| h.local_only).count();
            if local_only_count > 0 {
                lines.push(Line::from(Span::styled(
                    truncate_end_ellipsis(
                        &format!(
                            "Warning: {local_only_count} local-only Claude item(s) will be written to shared skm.toml and shared agent configs."
                        ),
                        max_w,
                    ),
                    Style::default().fg(Color::Yellow),
                )));
            }
        }
        if preview.total_items() > 0 {
            let mut items: Vec<(String, String)> = Vec::new();
            for skill in &preview.skills {
                items.push((
                    format!("skill:{}", skill.id),
                    format!(
                        "skill {} — {} (agents: {})",
                        sanitize_remote_text(&skill.id),
                        sanitize_remote_text(&skill.display_path),
                        sanitize_remote_text(&skill.agents.join(", "))
                    ),
                ));
            }
            for server in &preview.mcp {
                let transport = server.spec.transport.unwrap_or(McpTransport::Stdio);
                let endpoint = match transport {
                    McpTransport::Stdio => {
                        let cmd = skm_core::adapters::mcp::redact_mcp_command_line(
                            server.spec.command.as_deref(),
                            server.spec.args.as_deref(),
                        );
                        format!("stdio: {}", sanitize_remote_text(&cmd))
                    }
                    McpTransport::Http | McpTransport::Sse => format!(
                        "{}: {}",
                        transport.as_str(),
                        sanitize_remote_text(&skm_core::adapters::mcp::redact_mcp_url(
                            server.spec.url.as_deref().unwrap_or("")
                        ))
                    ),
                };
                let local_flag = if server.local_only {
                    " [local-only → shared]"
                } else {
                    ""
                };
                items.push((
                    format!("mcp:{}", server.id),
                    format!(
                        "mcp {}{local_flag} — {endpoint} (agents: {})",
                        sanitize_remote_text(&server.id),
                        sanitize_remote_text(&server.agents.join(", "))
                    ),
                ));
            }
            for hook in &preview.hooks {
                let local_flag = if hook.local_only {
                    " [local-only → shared]"
                } else {
                    ""
                };
                items.push((
                    format!("hook:{}", hook.id),
                    format!(
                        "hook {}{local_flag} — [{}] command: {} (agents: {})",
                        sanitize_remote_text(&hook.id),
                        hook.spec.event.map(|e| e.as_str()).unwrap_or("?"),
                        sanitize_remote_text(hook.spec.command.as_deref().unwrap_or("")),
                        sanitize_remote_text(&hook.agents.join(", "))
                    ),
                ));
            }
            let total = items.len();
            let remaining_rows = (body_area.height as usize).saturating_sub(lines.len());
            let budget = remaining_rows.saturating_sub(2).max(1);
            let window = budget.saturating_sub(1).max(1);
            let target = app.import_cursor.min(total.saturating_sub(1));
            let mut start = target.saturating_sub(window.saturating_sub(1));
            let end = (start + window).min(total);
            if end == total {
                start = end.saturating_sub(window);
            }
            let mut header = format!(
                "Select items ({} of {total}; j/k move · Space toggle · a all",
                app.selected_import_count()
            );
            if total > window {
                header.push_str(&format!("; showing {}-{}", start + 1, end));
            }
            header.push_str("):");
            detail.push(header);
            for (idx, (key, label)) in items.iter().enumerate().take(end).skip(start) {
                let mark = if app.import_selected.contains(key) {
                    "[x]"
                } else {
                    "[ ]"
                };
                let cursor = if idx == app.import_cursor { ">" } else { " " };
                detail.push(format!("{cursor} {mark} {label}"));
            }
        }
        detail.push("Scanned files:".to_string());
        for source in &preview.scanned {
            detail.push(format!(
                "  - {} {}: {}",
                sanitize_remote_text(&source.agent_id),
                source.kind.as_str(),
                sanitize_remote_text(&source.path.to_string_lossy())
            ));
        }
        if !preview.skipped.is_empty() {
            detail.push(format!("Skipped ({}):", preview.skipped.len()));
            for skip in &preview.skipped {
                detail.push(format!(
                    "  - [{}] {}: {}",
                    skip.kind.as_str(),
                    sanitize_remote_text(skip.id.as_deref().unwrap_or("?")),
                    sanitize_remote_text(&skip.reason)
                ));
            }
        }
    }
    let remaining = (body_area.height as usize).saturating_sub(lines.len());
    if remaining > 0 && !detail.is_empty() {
        if detail.len() <= remaining {
            for row in detail {
                lines.push(Line::from(truncate_end_ellipsis(&row, max_w)));
            }
        } else {
            let show = remaining.saturating_sub(1);
            let total = detail.len();
            for row in detail.into_iter().take(show) {
                lines.push(Line::from(truncate_end_ellipsis(&row, max_w)));
            }
            if show < total && lines.len() < body_area.height as usize {
                lines.push(Line::from(Span::styled(
                    truncate_end_ellipsis(
                        &format!(
                            "… and {} more line(s) (run `skm import --dry-run` for full details)",
                            total - show
                        ),
                        max_w,
                    ),
                    Style::default().fg(Color::Gray),
                )));
            }
        }
    }
    lines.truncate(body_area.height as usize);
    frame.render_widget(Paragraph::new(Text::from(lines)), body_area);
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            truncate_end_ellipsis(footer, max_w),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))),
        footer_area,
    );
}

fn render_install_confirm_modal(frame: &mut Frame, app: &App, area: Rect) {
    use skm_core::registry::{
        format_install_count, sanitize_remote_text, sanitize_terminal_multiline,
    };
    use skm_core::security::RiskSeverity;

    let Some(pending) = &app.pending_install else {
        return;
    };
    let has_warnings = pending.previews.iter().any(|p| p.has_blocking_risks())
        || pending
            .preset_preview
            .as_ref()
            .is_some_and(|p| p.has_blocking_risks());
    let rect = centered_rect(80, 78, area);
    frame.render_widget(Clear, rect);
    let title = if has_warnings {
        " Review Security Warnings & Confirm Install "
    } else if pending.preset_preview.is_some() {
        " Confirm Preset Install "
    } else {
        " Confirm Skill Install "
    };
    let border_color = if has_warnings {
        Color::Red
    } else {
        Color::Yellow
    };
    let block = Block::bordered()
        .title(title)
        .border_style(Style::default().fg(border_color));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.height < 2 {
        return;
    }

    let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(2)]).split(inner);
    let scope_label = match pending.scope {
        LedgerScope::Global => "Global (applies to all projects)".to_string(),
        LedgerScope::Project => match app.workspace_root.as_deref() {
            Some(ws) => format!("Project ({})", ws.display()),
            None => "Project".to_string(),
        },
    };
    let mut lines: Vec<Line> = vec![
        Line::from(vec![
            Span::styled("Scope: ", Style::default().fg(Color::Gray)),
            Span::styled(
                scope_label,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(""),
    ];

    if let Some(preset) = &pending.preset_preview {
        let id = sanitize_remote_text(&preset.preset_id);
        let title = match preset
            .name
            .as_deref()
            .map(sanitize_remote_text)
            .filter(|n| !n.is_empty() && n != &id)
        {
            Some(name) => format!("{name} ({id})"),
            None => id,
        };
        lines.push(Line::from(vec![
            Span::styled("Preset: ", Style::default().fg(Color::Gray)),
            Span::styled(title, Style::default().add_modifier(Modifier::BOLD)),
        ]));
        let short_commit: String = preset.resolved_commit.chars().take(10).collect();
        let mut src_txt = format!("  Source: {}", sanitize_remote_text(&preset.source));
        if let Some(r) = &preset.ref_name {
            src_txt.push_str(&format!("  ref: {}", sanitize_remote_text(r)));
        }
        if !preset.path.is_empty() {
            src_txt.push_str(&format!("  path: {}", sanitize_remote_text(&preset.path)));
        }
        src_txt.push_str(&format!("  @{short_commit}"));
        lines.push(Line::from(Span::styled(
            src_txt,
            Style::default().fg(Color::Gray),
        )));
        if preset.artifact_count() == 0 {
            lines.push(Line::from(Span::styled(
                "  (no enabled skills, hooks, or MCP servers)",
                Style::default().fg(Color::DarkGray),
            )));
        }
        lines.push(Line::from(""));
    }

    for preview in &pending.previews {
        let clean_id = sanitize_remote_text(&preview.skill_id);
        let mut title_spans = vec![Span::styled(
            clean_id,
            Style::default().add_modifier(Modifier::BOLD),
        )];
        if let Some(marker) = preview.trust_marker() {
            title_spans.push(Span::styled(
                format!("  [{marker}]"),
                Style::default()
                    .fg(if marker == "official" {
                        Color::Cyan
                    } else {
                        Color::Green
                    })
                    .add_modifier(Modifier::BOLD),
            ));
        }
        lines.push(Line::from(title_spans));
        if let Some(author) = preview.author.as_deref().map(sanitize_remote_text) {
            let mut txt = format!("  Author: {author}");
            if let Some(n) = preview.installs {
                txt.push_str(&format!(" ({} installs)", format_install_count(n)));
            }
            lines.push(Line::from(Span::styled(
                txt,
                Style::default().fg(Color::Gray),
            )));
        }
        let mut src_txt = format!("  Source: {}", sanitize_remote_text(&preview.source));
        if let Some(reg) = &preview.registry {
            src_txt.push_str(&format!("  [registry: {}]", sanitize_remote_text(reg)));
        }
        if let Some(commit) = &preview.resolved_commit {
            let short: String = commit.chars().take(10).collect();
            src_txt.push_str(&format!("  @{short}"));
        }
        lines.push(Line::from(Span::styled(
            src_txt,
            Style::default().fg(Color::Gray),
        )));
        if let Some(desc) = preview
            .description
            .as_deref()
            .map(sanitize_remote_text)
            .filter(|d| !d.is_empty())
        {
            lines.push(Line::from(format!("  {desc}")));
        }
        if !preview.supporting_files.is_empty() {
            let shown: Vec<String> = preview
                .supporting_files
                .iter()
                .take(5)
                .map(|f| sanitize_remote_text(f))
                .collect();
            let extra = preview.supporting_files.len().saturating_sub(shown.len())
                + preview.files_truncated;
            let suffix = if extra > 0 {
                if preview.files_truncated_lower_bound {
                    format!(" (+at least {extra} more)")
                } else {
                    format!(" (+{extra} more)")
                }
            } else {
                String::new()
            };
            lines.push(Line::from(Span::styled(
                format!("  Files: {}{suffix}", shown.join(", ")),
                Style::default().fg(Color::DarkGray),
            )));
        }
        if !preview.risks.is_empty() {
            for risk in &preview.risks {
                let (badge, color) = match risk.severity {
                    RiskSeverity::High => ("[HIGH]", Color::Red),
                    RiskSeverity::Medium => ("[WARN]", Color::Yellow),
                    RiskSeverity::Info => ("[INFO]", Color::DarkGray),
                };
                let loc = match risk.line {
                    Some(l) => format!("{}:{l}", sanitize_remote_text(&risk.file)),
                    None => sanitize_remote_text(&risk.file),
                };
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  {badge} "),
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(
                            "{} ({loc}): {}",
                            risk.category.label(),
                            sanitize_remote_text(&risk.summary)
                        ),
                        Style::default().fg(color),
                    ),
                ]));
                if let Some(snip) = &risk.snippet {
                    lines.push(Line::from(Span::styled(
                        format!("    {}", sanitize_remote_text(snip)),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
            if preview.risks_truncated > 0 {
                lines.push(Line::from(Span::styled(
                    format!("  … +{} more finding(s) omitted", preview.risks_truncated),
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
        if (pending.previews.len() == 1 || preview.has_blocking_risks())
            && let Some(md) = &preview.skill_md_preview
        {
            lines.push(Line::from(Span::styled(
                "  --- SKILL.md preview ---",
                Style::default().fg(Color::DarkGray),
            )));
            for line in sanitize_terminal_multiline(md).lines().take(12) {
                lines.push(Line::from(format!("  {line}")));
            }
        }
        lines.push(Line::from(""));
    }

    if let Some(preset) = &pending.preset_preview {
        if !preset.hooks.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("Hooks ({}):", preset.hooks.len()),
                Style::default().add_modifier(Modifier::BOLD),
            )));
            for hook in &preset.hooks {
                push_preset_hook_preview_lines(&mut lines, hook);
            }
            lines.push(Line::from(""));
        }
        if !preset.mcp.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("MCP servers ({}):", preset.mcp.len()),
                Style::default().add_modifier(Modifier::BOLD),
            )));
            for server in &preset.mcp {
                push_preset_mcp_preview_lines(&mut lines, server);
            }
            lines.push(Line::from(""));
        }
    }

    let paragraph = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
    let content_width = chunks[0].width.max(1);
    let visible_height = chunks[0].height as usize;
    let total_lines = paragraph.line_count(content_width);
    let max_scroll = total_lines
        .saturating_sub(visible_height)
        .min(u16::MAX as usize) as u16;
    pending.max_scroll.set(Some(max_scroll));
    pending.page_height.set(chunks[0].height.max(1));
    let scroll = pending.scroll.min(max_scroll);

    frame.render_widget(paragraph.scroll((scroll, 0)), chunks[0]);
    let hint = if max_scroll > 0 {
        "[↑/↓] Scroll    [y] Install    [n / Enter / Esc] Cancel"
    } else {
        "[y] Install    [n / Enter / Esc] Cancel"
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            hint,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))),
        chunks[1],
    );
}

fn push_preset_risk_lines(
    lines: &mut Vec<Line<'static>>,
    risks: &[skm_core::security::RiskFinding],
) {
    use skm_core::registry::sanitize_remote_text;
    use skm_core::security::RiskSeverity;

    for risk in risks {
        let (badge, color) = match risk.severity {
            RiskSeverity::High => ("[HIGH]", Color::Red),
            RiskSeverity::Medium => ("[WARN]", Color::Yellow),
            RiskSeverity::Info => ("[INFO]", Color::DarkGray),
        };
        let loc = match risk.line {
            Some(l) => format!("{}:{l}", sanitize_remote_text(&risk.file)),
            None => sanitize_remote_text(&risk.file),
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {badge} "),
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "{} ({loc}): {}",
                    risk.category.label(),
                    sanitize_remote_text(&risk.summary)
                ),
                Style::default().fg(color),
            ),
        ]));
        if let Some(snip) = &risk.snippet {
            lines.push(Line::from(Span::styled(
                format!("    {}", sanitize_remote_text(snip)),
                Style::default().fg(Color::DarkGray),
            )));
        }
    }
}

fn push_preset_hook_preview_lines(lines: &mut Vec<Line<'static>>, hook: &PresetHookPreview) {
    use skm_core::registry::sanitize_remote_text;

    let kind = hook.kind.map(|k| k.as_str()).unwrap_or("invalid");
    lines.push(Line::from(Span::styled(
        format!("  {} [{kind}]", sanitize_remote_text(&hook.hook_id)),
        Style::default().add_modifier(Modifier::BOLD),
    )));
    if let Some(recipe) = &hook.recipe_id {
        lines.push(Line::from(Span::styled(
            format!("    Recipe: {}", sanitize_remote_text(recipe)),
            Style::default().fg(Color::Gray),
        )));
    }
    if let Some(binary) = &hook.binary {
        lines.push(Line::from(Span::styled(
            format!("    Program: {}", sanitize_remote_text(binary)),
            Style::default().fg(Color::Gray),
        )));
    }
    if !hook.install_cmd.is_empty() {
        lines.push(Line::from(Span::styled(
            format!(
                "    Install command: {}",
                sanitize_remote_text(&hook.install_cmd.join(" "))
            ),
            Style::default().fg(Color::Gray),
        )));
    }
    if let Some(event) = hook.event {
        let matcher = hook
            .matcher
            .as_deref()
            .map(sanitize_remote_text)
            .map(|m| format!("  matcher: {m}"))
            .unwrap_or_default();
        lines.push(Line::from(Span::styled(
            format!("    Event: {}{matcher}", event.as_str()),
            Style::default().fg(Color::Gray),
        )));
    }
    if let Some(command) = &hook.command {
        lines.push(Line::from(Span::styled(
            format!("    Command: {}", sanitize_remote_text(command)),
            Style::default().fg(Color::Gray),
        )));
    }
    push_preset_risk_lines(lines, &hook.risks);
}

fn push_preset_mcp_preview_lines(lines: &mut Vec<Line<'static>>, server: &PresetMcpPreview) {
    use skm_core::registry::sanitize_remote_text;

    lines.push(Line::from(Span::styled(
        format!(
            "  {} [{}]",
            sanitize_remote_text(&server.mcp_id),
            server.transport.as_str()
        ),
        Style::default().add_modifier(Modifier::BOLD),
    )));
    if !server.command_line.is_empty() {
        lines.push(Line::from(Span::styled(
            format!(
                "    Command: {}",
                sanitize_remote_text(&server.command_line)
            ),
            Style::default().fg(Color::Gray),
        )));
    }
    if let Some(url) = &server.url {
        lines.push(Line::from(Span::styled(
            format!("    URL: {}", sanitize_remote_text(url)),
            Style::default().fg(Color::Gray),
        )));
    }
    if !server.env_vars.is_empty() {
        lines.push(Line::from(Span::styled(
            format!(
                "    Env vars: {}",
                sanitize_remote_text(&server.env_vars.join(", "))
            ),
            Style::default().fg(Color::Gray),
        )));
    }
    if !server.headers.is_empty() {
        lines.push(Line::from(Span::styled(
            format!(
                "    Headers: {}",
                sanitize_remote_text(&server.headers.join(", "))
            ),
            Style::default().fg(Color::Gray),
        )));
    }
    push_preset_risk_lines(lines, &server.risks);
}

fn collect_recipe_touches_for_scope(
    desc: &skm_core::recipes::RecipeDescriptor,
    app: &App,
) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    if desc.uses_per_agent_commands() {
        for agent in app.visible_agents() {
            if agent.state.included_in_sync() && desc.supports_agent(agent.id()) {
                for t in desc.touches_for_agent(app.scope, agent.id()) {
                    seen.insert(t);
                }
            }
        }
    }
    if seen.is_empty() {
        for t in desc.touches_for(app.scope) {
            seen.insert(t);
        }
    }
    seen.into_iter().collect()
}

fn render_update_review_modal(frame: &mut Frame, app: &App, area: Rect) {
    use skm_core::git::FileChangeKind;
    use skm_core::registry::{sanitize_remote_text, sanitize_terminal_multiline};
    use skm_core::security::RiskSeverity;

    let Some(pending) = &app.pending_update_review else {
        return;
    };
    let has_warnings = pending.diffs.iter().any(|d| d.has_blocking_risks());
    let rect = centered_rect(86, 84, area);
    frame.render_widget(Clear, rect);
    let title = if has_warnings {
        format!(
            " Review Upstream Updates ({} — Security Warnings!) ",
            pending.diffs.len()
        )
    } else {
        format!(" Review Upstream Updates ({}) ", pending.diffs.len())
    };
    let border_color = if has_warnings {
        Color::Red
    } else {
        Color::Cyan
    };
    let block = Block::bordered()
        .title(title)
        .border_style(Style::default().fg(border_color));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.height < 2 {
        return;
    }

    let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(2)]).split(inner);
    let scope_label = match pending.scope {
        LedgerScope::Global => "Global".to_string(),
        LedgerScope::Project => match app.workspace_root.as_deref() {
            Some(ws) => format!("Project ({})", ws.display()),
            None => "Project".to_string(),
        },
    };
    let mut lines: Vec<Line> = vec![Line::from(vec![
        Span::styled("Scope: ", Style::default().fg(Color::Gray)),
        Span::styled(
            scope_label,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
    ])];
    if !pending.subagent_updates.is_empty() {
        let names = pending
            .subagent_updates
            .iter()
            .map(|id| sanitize_remote_text(id))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(Line::from(vec![
            Span::styled("Subagents: ", Style::default().fg(Color::Gray)),
            Span::styled(
                names,
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
        lines.push(Line::from(Span::styled(
            format!(
                "  {} subagent update(s) will also be applied on confirm (no content diff preview).",
                pending.subagent_updates.len()
            ),
            Style::default().fg(Color::DarkGray),
        )));
    }
    lines.push(Line::from(""));

    for diff in &pending.diffs {
        let cur: String = diff
            .current_commit
            .as_deref()
            .map(|s| s.chars().take(10).collect())
            .unwrap_or_else(|| "unlocked".to_string());
        let latest: String = diff.latest_commit.chars().take(10).collect();
        lines.push(Line::from(vec![
            Span::styled(
                sanitize_remote_text(&diff.skill_id),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            Span::raw("  "),
            Span::styled(cur, Style::default().fg(Color::DarkGray)),
            Span::raw(" -> "),
            Span::styled(latest, Style::default().fg(Color::Yellow)),
        ]));
        let agents_txt = if diff.affected_agents.is_empty() {
            "none active".to_string()
        } else {
            diff.affected_agents
                .iter()
                .map(|a| sanitize_remote_text(a))
                .collect::<Vec<_>>()
                .join(", ")
        };
        lines.push(Line::from(Span::styled(
            format!("  Agents:  {agents_txt}"),
            Style::default().fg(Color::Gray),
        )));
        if diff.is_preset && !diff.preset_skills.is_empty() {
            let skills_txt = diff
                .preset_skills
                .iter()
                .map(|s| sanitize_remote_text(s))
                .collect::<Vec<_>>()
                .join(", ");
            lines.push(Line::from(Span::styled(
                format!("  Skills:  {skills_txt}"),
                Style::default().fg(Color::Gray),
            )));
        }
        if !diff.preset_hooks.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("  Hooks changed ({}):", diff.preset_hooks.len()),
                Style::default().fg(Color::Gray),
            )));
            for hook in &diff.preset_hooks {
                push_preset_hook_preview_lines(&mut lines, hook);
            }
        }
        if !diff.preset_mcp.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("  MCP servers changed ({}):", diff.preset_mcp.len()),
                Style::default().fg(Color::Gray),
            )));
            for server in &diff.preset_mcp {
                push_preset_mcp_preview_lines(&mut lines, server);
            }
        }
        match &diff.compare_url {
            Some(url) => lines.push(Line::from(Span::styled(
                format!("  Compare: {}", sanitize_remote_text(url)),
                Style::default().fg(Color::Cyan),
            ))),
            None => lines.push(Line::from(Span::styled(
                "  Compare: local diff below (no web compare link for this source)",
                Style::default().fg(Color::DarkGray),
            ))),
        }
        if !diff.file_changes.is_empty() {
            lines.push(Line::from(Span::styled(
                "  Files changed:",
                Style::default().fg(Color::Gray),
            )));
            for ch in diff.file_changes.iter().take(12) {
                let (tag, color) = match ch.kind {
                    FileChangeKind::Added => ("+ added   ", Color::Green),
                    FileChangeKind::Modified => ("~ modified", Color::Yellow),
                    FileChangeKind::Removed => ("- removed ", Color::Red),
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("    {tag} "), Style::default().fg(color)),
                    Span::raw(sanitize_remote_text(&ch.path)),
                ]));
            }
            let extra = diff.file_changes.len().saturating_sub(12) + diff.file_changes_truncated;
            if extra > 0 {
                lines.push(Line::from(Span::styled(
                    format!("    … +{extra} more file(s)"),
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
        if !diff.risks.is_empty() {
            for risk in &diff.risks {
                let (badge, color) = match risk.severity {
                    RiskSeverity::High => ("[HIGH]", Color::Red),
                    RiskSeverity::Medium => ("[WARN]", Color::Yellow),
                    RiskSeverity::Info => ("[INFO]", Color::DarkGray),
                };
                let loc = match risk.line {
                    Some(l) => format!("{}:{l}", sanitize_remote_text(&risk.file)),
                    None => sanitize_remote_text(&risk.file),
                };
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("  {badge} "),
                        Style::default().fg(color).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(
                            "{} ({loc}): {}",
                            risk.category.label(),
                            sanitize_remote_text(&risk.summary)
                        ),
                        Style::default().fg(color),
                    ),
                ]));
                if let Some(snip) = &risk.snippet {
                    lines.push(Line::from(Span::styled(
                        format!("    {}", sanitize_remote_text(snip)),
                        Style::default().fg(Color::DarkGray),
                    )));
                }
            }
            if diff.risks_truncated > 0 {
                lines.push(Line::from(Span::styled(
                    format!("  … +{} more finding(s) omitted", diff.risks_truncated),
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
        let header = if diff.is_preset {
            "  --- preset diff ---"
        } else {
            "  --- SKILL.md diff ---"
        };
        if let Some(md_diff) = &diff.skill_md_diff {
            lines.push(Line::from(Span::styled(
                header,
                Style::default().fg(Color::DarkGray),
            )));
            for line in sanitize_terminal_multiline(md_diff).lines() {
                let style = if line.starts_with("@@") {
                    Style::default().fg(Color::Cyan)
                } else if line.starts_with('+') && !line.starts_with("+++") {
                    Style::default().fg(Color::Green)
                } else if line.starts_with('-') && !line.starts_with("---") {
                    Style::default().fg(Color::Red)
                } else {
                    Style::default()
                };
                lines.push(Line::from(Span::styled(format!("  {line}"), style)));
            }
            if diff.skill_md_diff_truncated {
                lines.push(Line::from(Span::styled(
                    "  … (diff truncated; see upstream compare link or `skm update --check --diff`)",
                    Style::default().fg(Color::DarkGray),
                )));
            }
        } else if let Some(err) = &diff.local_diff_error {
            lines.push(Line::from(Span::styled(
                format!("  Local diff unavailable: {}", sanitize_remote_text(err)),
                Style::default().fg(Color::Yellow),
            )));
        } else {
            let unchanged = if diff.is_preset {
                "  (preset manifest unchanged)"
            } else {
                "  (SKILL.md unchanged)"
            };
            lines.push(Line::from(Span::styled(
                unchanged,
                Style::default().fg(Color::DarkGray),
            )));
        }
        lines.push(Line::from(Span::styled(
            format!("  {}", sanitize_remote_text(&diff.recovery_note)),
            Style::default().fg(Color::DarkGray),
        )));
        lines.push(Line::from(""));
    }

    let paragraph = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
    let content_width = chunks[0].width.max(1);
    let visible_height = chunks[0].height as usize;
    let total_lines = paragraph.line_count(content_width);
    let max_scroll = total_lines
        .saturating_sub(visible_height)
        .min(u16::MAX as usize) as u16;
    pending.max_scroll.set(Some(max_scroll));
    pending.page_height.set(chunks[0].height.max(1));
    let scroll = pending.scroll.min(max_scroll);

    frame.render_widget(paragraph.scroll((scroll, 0)), chunks[0]);
    let apply_keys = if has_warnings {
        "[y] Apply anyway    [n / Enter / Esc] Cancel"
    } else {
        "[y / Enter] Apply updates    [n / Esc] Cancel"
    };
    let hint = if max_scroll > 0 {
        format!("[↑/↓] Scroll    {apply_keys}")
    } else {
        apply_keys.to_string()
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            hint,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))),
        chunks[1],
    );
}

fn render_recipe_confirm_modal(frame: &mut Frame, app: &App, area: Rect) {
    use skm_core::engine::plan::RecipeAction;
    use skm_core::registry::{sanitize_remote_text, sanitize_terminal_multiline};

    let Some(pending) = &app.pending_recipe_action else {
        return;
    };
    let rect = centered_rect(82, 74, area);
    frame.render_widget(Clear, rect);
    let verb = match pending.action {
        RecipeAction::Install => "Enable",
        RecipeAction::Uninstall => "Disable / Uninstall",
    };
    let kind = skm_core::recipes::recipe_kind_label(pending.category.as_deref(), &pending.provides);
    let noun = if matches!(kind.as_str(), "hook" | "hook recipe") {
        "Hook Recipe"
    } else if kind == "integration" {
        "Integration"
    } else {
        "Recipe"
    };
    let title = format!(" Confirm External {noun} ({verb}) ");
    let block = Block::bordered()
        .title(title)
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    if inner.height < 2 {
        return;
    }

    let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(2)]).split(inner);
    let scope_label = match pending.scope {
        LedgerScope::Global => "Global (affects all projects for these agents)".to_string(),
        LedgerScope::Project => match app.workspace_root.as_deref() {
            Some(ws) => format!("Project ({})", ws.display()),
            None => "Project".to_string(),
        },
    };
    let mut lines: Vec<Line> = vec![
        Line::from(vec![
            Span::styled("Recipe:  ", Style::default().fg(Color::Gray)),
            Span::styled(
                sanitize_remote_text(&pending.display_name),
                Style::default().add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("Scope:   ", Style::default().fg(Color::Gray)),
            Span::styled(
                scope_label,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("Program: ", Style::default().fg(Color::Gray)),
            Span::styled(
                sanitize_remote_text(&pending.binary),
                Style::default().fg(Color::Yellow),
            ),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "Command(s) to run:",
            Style::default().add_modifier(Modifier::BOLD),
        )),
    ];

    if pending.steps.is_empty() {
        lines.push(Line::from(Span::styled(
            "  (No supported active agents in this scope — updates skm.toml only)",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for step in &pending.steps {
            let agents = if step.agent_ids.is_empty() {
                String::new()
            } else {
                format!("[{}] ", step.agent_ids.join(", "))
            };
            lines.push(Line::from(format!(
                "  {agents}{}",
                sanitize_remote_text(&step.command.join(" "))
            )));
        }
    }

    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Files / configs this program may modify:",
        Style::default().add_modifier(Modifier::BOLD),
    )));
    if pending.touches.is_empty() {
        lines.push(Line::from(Span::styled(
            "  Not declared by this recipe — review the command above before continuing.",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        for path in &pending.touches {
            lines.push(Line::from(format!("  • {}", sanitize_remote_text(path))));
        }
    }

    if let Some(output) = &pending.dry_run_output {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Dry-run output:",
            Style::default().add_modifier(Modifier::BOLD),
        )));
        for line in sanitize_terminal_multiline(output).lines() {
            lines.push(Line::from(format!("  {line}")));
        }
    }

    lines.push(Line::from(""));
    let undo_msg = match (pending.action, pending.is_instant) {
        (RecipeAction::Install, true) => {
            "Instant mode is ON: confirming runs the external installer immediately. Pressing `u` (undo) restores skm.toml and runs the recipe's uninstall command, which may not revert every manual edit."
        }
        (RecipeAction::Install, false) => {
            "Staged mode: confirming updates skm.toml without running the external command yet (press `s` to apply). Pressing `u` before applying unstages it cleanly."
        }
        (RecipeAction::Uninstall, true) => {
            "Instant mode is ON: confirming runs the external uninstall command immediately. Pressing `u` (undo) restores skm.toml and automatically re-runs the recipe's install command."
        }
        (RecipeAction::Uninstall, false) => {
            "Staged mode: confirming stages the uninstall in skm.toml without running it yet (press `s` to apply). Pressing `u` before applying cancels the staged removal."
        }
    };
    lines.push(Line::from(Span::styled(
        undo_msg,
        Style::default().fg(Color::DarkGray),
    )));

    let paragraph = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
    let content_width = chunks[0].width.max(1);
    let visible_height = chunks[0].height as usize;
    let total_lines = paragraph.line_count(content_width);
    let max_scroll = total_lines
        .saturating_sub(visible_height)
        .min(u16::MAX as usize) as u16;
    pending.max_scroll.set(Some(max_scroll));
    pending.page_height.set(chunks[0].height.max(1));
    let scroll = pending.scroll.min(max_scroll);

    frame.render_widget(paragraph.scroll((scroll, 0)), chunks[0]);
    let action_label = match (pending.action, pending.is_instant) {
        (RecipeAction::Install, true) => "[y] Run & Enable",
        (RecipeAction::Install, false) => "[y] Stage Enable",
        (RecipeAction::Uninstall, true) => "[y] Run Uninstall",
        (RecipeAction::Uninstall, false) => "[y] Stage Uninstall",
    };
    let hint = if max_scroll > 0 {
        format!("[↑/↓] Scroll    {action_label}    [n / Enter / Esc] Cancel")
    } else {
        format!("{action_label}    [n / Enter / Esc] Cancel")
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            hint,
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ))),
        chunks[1],
    );
}

#[cfg(test)]
mod tests {
    use super::{
        MIN_TERMINAL_HEIGHT, MIN_TERMINAL_WIDTH, STACKED_PREVIEW_MIN_BODY_HEIGHT, Tab,
        agent_state_narrow, display_width, format_footer_hints, format_readable_source,
        is_too_small, preview_hidden_hint, shorten_right_label, split_with_preview,
        too_small_quit_hint, truncate_end_ellipsis,
    };
    use ratatui::layout::Rect;

    #[test]
    fn readable_source_turns_shorthands_into_working_links() {
        assert_eq!(
            format_readable_source("github:acme/skills"),
            "https://github.com/acme/skills"
        );
        assert_eq!(
            format_readable_source("github:acme/skills@v1.2"),
            "https://github.com/acme/skills/tree/v1.2"
        );
        assert_eq!(
            format_readable_source("github:acme/skills.git@main"),
            "https://github.com/acme/skills/tree/main"
        );
        assert_eq!(
            format_readable_source("acme/skills"),
            "https://github.com/acme/skills"
        );
        assert_eq!(
            format_readable_source("gitlab:grp/proj@dev"),
            "https://gitlab.com/grp/proj/-/tree/dev"
        );
        assert_eq!(
            format_readable_source("https://github.com/acme/skills/tree/main/pdf"),
            "https://github.com/acme/skills/tree/main/pdf"
        );
    }

    #[test]
    fn readable_source_leaves_other_git_urls_alone() {
        for raw in [
            "git@github.com:acme/skills.git",
            "https://example.com/acme/skills.git",
        ] {
            assert_eq!(format_readable_source(raw), raw);
        }
    }

    #[test]
    fn footer_hints_fit_width_and_keep_help_indicator() {
        for width in [20, 35, 50, 68, 120] {
            for tab in [
                Tab::Matrix,
                Tab::Agents,
                Tab::Doctor,
                Tab::Mcp,
                Tab::Hooks,
                Tab::Recipes,
            ] {
                let hints = format_footer_hints(tab, false, true, width);
                assert!(
                    display_width(&hints) <= width,
                    "hints exceeded {width} on {tab:?}: {hints:?}"
                );
                assert!(
                    hints.contains("? help"),
                    "hints missing '? help' at width {width} on {tab:?}: {hints:?}"
                );
            }
        }
    }

    #[test]
    fn shorten_right_label_prefers_ellipsis_basename_for_paths() {
        assert_eq!(shorten_right_label("global", 12), "global");
        assert_eq!(
            shorten_right_label("/home/user/projects/my-app", 16),
            "…/my-app"
        );
        let tiny = truncate_end_ellipsis("alpha-beta-gamma", 6);
        assert!(display_width(&tiny) <= 6);
        assert!(tiny.ends_with('…'));
    }

    #[test]
    fn shorten_right_label_plainly_truncates_non_paths() {
        assert_eq!(
            shorten_right_label("1234 conflict(s)", 15),
            "1234 conflict(…"
        );
        assert!(!shorten_right_label("1234 conflict(s)", 10).starts_with("…/"));
    }

    #[test]
    fn too_small_threshold_and_quit_hint() {
        assert!(is_too_small(Rect::new(
            0,
            0,
            MIN_TERMINAL_WIDTH - 1,
            MIN_TERMINAL_HEIGHT
        )));
        assert!(is_too_small(Rect::new(
            0,
            0,
            MIN_TERMINAL_WIDTH,
            MIN_TERMINAL_HEIGHT - 1
        )));
        assert!(!is_too_small(Rect::new(
            0,
            0,
            MIN_TERMINAL_WIDTH,
            MIN_TERMINAL_HEIGHT
        )));
        assert!(too_small_quit_hint(false).contains("q"));
        let pending = too_small_quit_hint(true);
        assert!(pending.contains("Ctrl+C"));
        assert!(!pending.contains("Press q"));
    }

    #[test]
    fn suppressed_preview_leaves_a_hint_row() {
        let short = Rect::new(0, 0, 80, STACKED_PREVIEW_MIN_BODY_HEIGHT - 1);
        let split = split_with_preview(short, true);
        assert!(split.preview.is_none());
        let hint = split.hidden_hint.expect("hint row when preview cannot fit");
        assert_eq!(hint.height, 1);
        assert_eq!(split.grid.height, short.height - 1);

        let off = split_with_preview(short, false);
        assert!(off.preview.is_none() && off.hidden_hint.is_none());
        assert_eq!(off.grid, short);

        let tall = Rect::new(0, 0, 80, STACKED_PREVIEW_MIN_BODY_HEIGHT);
        let split = split_with_preview(tall, true);
        assert!(split.preview.is_some() && split.hidden_hint.is_none());

        for width in [20usize, 40, 58, 98] {
            assert!(display_width(&preview_hidden_hint(width)) <= width);
        }
    }

    #[test]
    fn narrow_agent_status_labels_fit_their_column() {
        use skm_core::agents::AgentState;
        for state in [
            AgentState::Active,
            AgentState::ConfigOnly,
            AgentState::ProjectVisible,
            AgentState::NotFound,
            AgentState::Pinned,
            AgentState::Ignored,
        ] {
            assert!(display_width(agent_state_narrow(state)) <= 13, "{state:?}");
        }
    }
}
