use crate::app::{
    plan_groups, App, CellGlyph, DiscoverFocus, ModalState, Tab,
};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph, Row, Table, Wrap};
use skm_core::engine::plan::SyncOp;
use skm_core::engine::{ConflictResolution, DiagnosticSeverity};
use skm_core::ledger::LedgerScope;

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn spinner(app: &App) -> &'static str {
    let idx = ((app.tick / 4) as usize) % SPINNER_FRAMES.len();
    SPINNER_FRAMES[idx]
}

pub fn render(frame: &mut Frame, app: &App) {
    let area = frame.area();
    if area.width < 20 || area.height < 6 {
        let msg = Paragraph::new("Terminal too small for skm dashboard").wrap(Wrap { trim: true });
        frame.render_widget(msg, area);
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
    }
    render_footer(frame, app, chunks[3]);

    if let Some(modal) = app.modal {
        render_modal(frame, app, modal, area);
    }
}

fn render_top_bar(frame: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::horizontal([
        Constraint::Length(34),
        Constraint::Min(16),
        Constraint::Length(38),
    ])
    .split(area);

    let scope_text = match app.scope {
        LedgerScope::Global => "[G] Global".to_string(),
        LedgerScope::Project => {
            let name = app
                .workspace_root
                .as_ref()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("workspace");
            format!("[P] Project: {name}")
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
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(scope_text, scope_style))),
        chunks[0],
    );

    let active = app
        .all_agents
        .iter()
        .filter(|a| a.state.included_in_sync())
        .count();
    let dormant = app.all_agents.len().saturating_sub(active);
    let mut middle = vec![Span::styled(
        format!("{active} active · {dormant} dormant"),
        Style::default().fg(Color::Gray),
    )];
    if app.refreshing {
        middle.push(Span::raw("  "));
        middle.push(Span::styled(
            format!("{} refreshing", spinner(app)),
            Style::default().fg(Color::Yellow),
        ));
    }
    if app.applying {
        middle.push(Span::raw("  "));
        middle.push(Span::styled(
            format!("{} applying", spinner(app)),
            Style::default().fg(Color::Yellow),
        ));
    }
    if app.checking_updates {
        middle.push(Span::raw("  "));
        middle.push(Span::styled(
            format!("{} checking updates", spinner(app)),
            Style::default().fg(Color::Yellow),
        ));
    }
    if app.fixing_doctor {
        middle.push(Span::raw("  "));
        middle.push(Span::styled(
            format!("{} repairing", spinner(app)),
            Style::default().fg(Color::Yellow),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(middle)), chunks[1]);

    let badge_text = app.staged_badge_text();
    let (adds, updates, removes, conflicts) = app.staged_counts();
    let badge_style = if app.applying || app.refreshing {
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
    } else if app.plan_error.is_some() || conflicts > 0 {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else if adds + updates + removes + conflicts == 0 {
        Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(badge_text, badge_style)))
            .alignment(Alignment::Right),
        chunks[2],
    );
}

fn render_tabs(frame: &mut Frame, app: &App, area: Rect) {
    let mut spans = Vec::new();
    for (idx, tab) in Tab::ALL.iter().enumerate() {
        let (num, label) = match tab {
            Tab::Matrix => ("1", "Matrix"),
            Tab::Discover => ("2", "Discover"),
            Tab::Agents => ("3", "Agents"),
            Tab::Doctor => ("4", "Doctor"),
        };
        let active = app.tab == *tab;
        let style = if active {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        if idx > 0 {
            spans.push(Span::raw("  "));
        }
        spans.push(Span::styled(format!(" {num}: {label} "), style));
    }
    spans.push(Span::raw("  "));
    spans.push(Span::styled(
        "5: MCP  6: Hooks",
        Style::default().fg(Color::DarkGray),
    ));
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

// ---------------------------------------------------------------------------
// Matrix tab
// ---------------------------------------------------------------------------

fn render_matrix_tab(frame: &mut Frame, app: &App, area: Rect) {
    if app.preview_visible {
        if area.width >= 110 {
            let chunks = Layout::horizontal([
                Constraint::Percentage(33),
                Constraint::Percentage(45),
                Constraint::Percentage(22),
            ])
            .split(area);
            render_skill_list(frame, app, chunks[0]);
            render_matrix_grid(frame, app, chunks[1]);
            render_preview(frame, app, chunks[2]);
        } else {
            // Narrow terminals: bottom drawer keeps the matrix readable
            let rows =
                Layout::vertical([Constraint::Percentage(68), Constraint::Percentage(32)])
                    .split(area);
            let top = Layout::horizontal([
                Constraint::Percentage(38),
                Constraint::Percentage(62),
            ])
            .split(rows[0]);
            render_skill_list(frame, app, top[0]);
            render_matrix_grid(frame, app, top[1]);
            render_preview(frame, app, rows[1]);
        }
    } else {
        let chunks =
            Layout::horizontal([Constraint::Percentage(35), Constraint::Percentage(65)]).split(area);
        render_skill_list(frame, app, chunks[0]);
        render_matrix_grid(frame, app, chunks[1]);
    }
}

fn render_skill_list(frame: &mut Frame, app: &App, area: Rect) {
    let rows = app.filtered_skill_rows();
    let total = app.matrix_skill_rows().len();
    let title = format!(" Skills ({}/{}) ", rows.len(), total);
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 {
        return;
    }
    let chunks = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).split(inner);

    let filter_line = if app.filter_editing {
        Line::from(vec![
            Span::styled("Filter: ", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
            Span::raw(app.filter.clone()),
            Span::styled("▌", Style::default().fg(Color::Yellow)),
        ])
    } else if !app.filter.is_empty() {
        Line::from(vec![
            Span::styled("Filter: ", Style::default().fg(Color::Yellow)),
            Span::raw(app.filter.clone()),
            Span::styled("  (Esc clears)", Style::default().fg(Color::DarkGray)),
        ])
    } else {
        Line::from(Span::styled(
            "Press / to filter",
            Style::default().fg(Color::DarkGray),
        ))
    };
    frame.render_widget(Paragraph::new(filter_line), chunks[0]);

    if rows.is_empty() {
        let msg = if total == 0 {
            "No skills configured.\nAdd one from Discover (2)."
        } else {
            "No skills match the filter."
        };
        frame.render_widget(
            Paragraph::new(msg).style(Style::default().fg(Color::DarkGray)),
            chunks[1],
        );
        return;
    }

    let items: Vec<ListItem> = rows
        .iter()
        .map(|row| {
            let mut spans = vec![Span::raw(" ")];
            spans.push(Span::styled(
                row.skill_id.clone(),
                Style::default().add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::raw(" "));
            spans.push(Span::styled(
                format!("[{}]", row.badge),
                badge_style(&row.badge),
            ));
            if row.update_available {
                spans.push(Span::styled(
                    " ↑",
                    Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
                ));
            }
            if row.is_removed {
                spans.push(Span::styled(" ×", Style::default().fg(Color::Red)));
            }
            if let Some(rev) = row.locked_commit.as_deref() {
                let short: String = rev.chars().take(7).collect();
                spans.push(Span::raw(" "));
                spans.push(Span::styled(short, Style::default().fg(Color::DarkGray)));
            }
            ListItem::new(Line::from(spans))
        })
        .collect();
    let selected = if rows.is_empty() {
        None
    } else {
        Some(app.selected_skill.min(rows.len() - 1))
    };
    let list = List::new(items)
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    let mut state = ListState::default().with_selected(selected);
    frame.render_stateful_widget(list, chunks[1], &mut state);
}

fn badge_style(badge: &str) -> Style {
    match badge {
        "local" => Style::default().fg(Color::Green),
        "preset" => Style::default().fg(Color::Yellow),
        "reg" => Style::default().fg(Color::Magenta),
        _ => Style::default().fg(Color::Cyan),
    }
}

fn render_matrix_grid(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::bordered().title(" Skills × Agents ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.height == 0 {
        return;
    }
    let chunks = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);
    let visible = app.visible_agents();
    if visible.is_empty() {
        frame.render_widget(
            Paragraph::new(
                "No visible agents detected.\nPin an agent in Agents (3) or run inside a project.",
            )
            .style(Style::default().fg(Color::DarkGray)),
            chunks[0],
        );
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
                    Line::from(Span::styled(
                        "[repo]",
                        Style::default().fg(Color::DarkGray),
                    )),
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

    let rows_data = app.filtered_skill_rows();
    let max_rows = (chunks[0].height as usize).saturating_sub(header_height as usize);
    let start = if rows_data.len() > max_rows && max_rows > 0 {
        let sel = app.selected_skill.min(rows_data.len() - 1);
        sel.saturating_sub(max_rows.saturating_sub(1))
    } else {
        0
    };
    let end = (start + max_rows.max(1)).min(rows_data.len());
    let mut table_rows = Vec::new();
    for (idx, row) in rows_data.iter().enumerate().skip(start).take(end.saturating_sub(start)) {
        let mut cells = vec![ratatui::widgets::Cell::from(Span::styled(
            row.skill_id.clone(),
            Style::default().add_modifier(if row.is_removed {
                Modifier::CROSSED_OUT
            } else {
                Modifier::empty()
            }),
        ))];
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
                Line::from(Span::styled(glyph.symbol().to_string(), style)).centered(),
            ));
        }
        let mut table_row = Row::new(cells);
        if idx == app.selected_skill {
            table_row = table_row.style(Style::default().bg(Color::DarkGray));
        }
        table_rows.push(table_row);
    }

    let mut widths = vec![Constraint::Min(10)];
    for width in label_widths {
        widths.push(Constraint::Length(width.max(2)));
    }
    let table = Table::new(table_rows, widths)
        .header(header)
        .column_spacing(1);
    frame.render_widget(table, chunks[0]);

    let legend = Line::from(vec![Span::styled(
        "● linked  ◐ copy  ⫘ shared  ◇ staged  × remove  ⚠ conflict  ○ off",
        Style::default().fg(Color::DarkGray),
    )]);
    frame.render_widget(Paragraph::new(legend), chunks[1]);
}

fn glyph_style(glyph: CellGlyph) -> Style {
    match glyph {
        CellGlyph::Linked => Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
        CellGlyph::Copied => Style::default().fg(Color::Cyan),
        CellGlyph::InheritedShared => Style::default().fg(Color::Yellow),
        CellGlyph::StagedAdd => Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        CellGlyph::StagedRemove => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        CellGlyph::Conflict => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        CellGlyph::Off => Style::default().fg(Color::DarkGray),
    }
}

fn render_preview(frame: &mut Frame, app: &App, area: Rect) {
    let block = Block::bordered().title(" Preview (p) ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let Some(row) = app.selected_skill_row() else {
        frame.render_widget(
            Paragraph::new("No skill selected.").style(Style::default().fg(Color::DarkGray)),
            inner,
        );
        return;
    };
    let mut lines: Vec<Line> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(
            row.skill_id.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(format!("[{}]", row.badge), badge_style(&row.badge)),
        if row.is_removed {
            Span::styled(" (staged removal)", Style::default().fg(Color::Red))
        } else {
            Span::raw("")
        },
    ]));

    let detail = app.details.get(&row.skill_id);
    if let Some(preset) = &row.from_preset {
        lines.push(Line::from(format!("origin: preset:{preset}")));
    }
    if let Some(d) = detail {
        if let Some(origin) = &d.source_hint {
            lines.push(Line::from(Span::styled(
                format!("source: {origin}"),
                Style::default().fg(Color::Gray),
            )));
        }
        if let Some(store) = &d.store_path {
            lines.push(Line::from(Span::styled(
                format!("store: {}", store.display()),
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
        if d.is_local_override {
            lines.push(Line::from(Span::styled(
                "local override from skm.local.toml",
                Style::default().fg(Color::Magenta),
            )));
        }
    }
    match &row.locked_commit {
        Some(commit) => lines.push(Line::from(vec![
            Span::styled("lock: ", Style::default().fg(Color::Gray)),
            Span::raw(commit.clone()),
        ])),
        None => lines.push(Line::from(Span::styled(
            "lock: (unlocked)",
            Style::default().fg(Color::Yellow),
        ))),
    }

    if let Some(agent_id) = app.selected_agent_id()
        && let Some((reason, target)) = app.cell_conflict(&row.skill_id, &agent_id)
    {
        let resolution = app.resolution_for(&target);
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
            format!("target: {}", target.display()),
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
            if let Some(err) = &d.parse_error {
                lines.push(Line::from(Span::styled(
                    format!("frontmatter error: {err}"),
                    Style::default().fg(Color::Red),
                )));
            } else if let Some(name) = &d.frontmatter_name {
                lines.push(Line::from(vec![
                    Span::styled("name: ", Style::default().fg(Color::Gray)),
                    Span::styled(name.clone(), Style::default().add_modifier(Modifier::BOLD)),
                ]));
                if let Some(desc) = &d.frontmatter_description {
                    lines.push(Line::from(vec![
                        Span::styled("description: ", Style::default().fg(Color::Gray)),
                        Span::raw(desc.clone()),
                    ]));
                }
                lines.push(Line::from(""));
                if let Some(body) = &d.body {
                    for line in body.lines() {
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
                }
            } else if d.skill_md_raw.is_none() {
                lines.push(Line::from(Span::styled(
                    "(SKILL.md not materialized yet — apply sync to fetch)",
                    Style::default().fg(Color::DarkGray),
                )));
            }
        }
    }

    let paragraph = Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false });
    frame.render_widget(paragraph, inner);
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

    let search_focused = app.discover.focus == DiscoverFocus::Search;
    let search_block = Block::bordered()
        .title(" Search registries ")
        .border_style(focus_border(search_focused));
    let query_line = Line::from(vec![
        Span::styled("Query: ", Style::default().fg(Color::Gray)),
        Span::raw(app.discover.query.clone()),
        if search_focused {
            Span::styled("▌", Style::default().fg(Color::Yellow))
        } else {
            Span::raw("")
        },
    ]);
    frame.render_widget(Paragraph::new(query_line).block(search_block), chunks[0]);

    let mut results_title = format!(" Results ({}) ", app.discover.results.len());
    if app.discover.search_loading {
        results_title = format!(" Results — {} searching… ", spinner(app));
    }
    if app.discover.add_loading {
        results_title = format!(" Results — {} adding… ", spinner(app));
    }
    let results_block = Block::bordered().title(results_title);
    let results_inner = results_block.inner(chunks[1]);
    frame.render_widget(results_block, chunks[1]);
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
        frame.render_widget(
            Paragraph::new(
                "Type a query and press Enter (or wait for live results).\nUse Ctrl+u to add a Git URL or local path directly.",
            )
            .style(Style::default().fg(Color::DarkGray)),
            results_inner,
        );
    } else {
        let items: Vec<ListItem> = app
            .discover
            .results
            .iter()
            .map(|hit| {
                let e = &hit.entry;
                let mut spans = vec![
                    Span::styled(
                        format!("{} ", hit.provider_id),
                        Style::default().fg(Color::Magenta),
                    ),
                    Span::styled(e.id.clone(), Style::default().add_modifier(Modifier::BOLD)),
                ];
                if !e.name.is_empty() && e.name != e.id {
                    spans.push(Span::styled(
                        format!(" — {}", e.name),
                        Style::default().fg(Color::Cyan),
                    ));
                }
                if let Some(desc) = &e.description {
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
            Some(app.discover.selected_result.min(app.discover.results.len() - 1))
        };
        let list = List::new(items).highlight_style(Style::default().add_modifier(Modifier::REVERSED));
        let mut state = ListState::default().with_selected(selected);
        frame.render_stateful_widget(list, results_inner, &mut state);
    }

    let source_focused = app.discover.focus == DiscoverFocus::Source;
    let source_block = Block::bordered()
        .title(" Direct Git URL / Local Path (Ctrl+u) ")
        .border_style(focus_border(source_focused));
    let mut source_spans = vec![
        Span::styled("Source: ", Style::default().fg(Color::Gray)),
        Span::raw(app.discover.source_input.clone()),
        if source_focused {
            Span::styled("▌", Style::default().fg(Color::Yellow))
        } else {
            Span::raw("")
        },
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

fn render_agents_tab(frame: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::vertical([Constraint::Percentage(58), Constraint::Percentage(42)]).split(area);
    let agents = app.agent_rows();
    let title = format!(
        " Agents — {} of {} shown (a: toggle undetected) ",
        agents.len(),
        app.all_agents.len()
    );
    let block = Block::bordered().title(title);
    let inner = block.inner(chunks[0]);
    frame.render_widget(block, chunks[0]);

    let header = Row::new(vec!["ID", "NAME", "STATE", "PROBE"])
        .style(Style::default().add_modifier(Modifier::BOLD));
    let max_rows = (inner.height as usize).saturating_sub(1);
    let start = if agents.len() > max_rows && max_rows > 0 {
        let sel = app.agents_selected.min(agents.len() - 1);
        sel.saturating_sub(max_rows.saturating_sub(1))
    } else {
        0
    };
    let end = (start + max_rows.max(1)).min(agents.len());
    let rows: Vec<Row> = agents
        .iter()
        .enumerate()
        .skip(start)
        .take(end.saturating_sub(start))
        .map(|(idx, agent)| {
            let state_text = match agent.state {
                skm_core::agents::AgentState::Active => "Active",
                skm_core::agents::AgentState::ConfigOnly => "ConfigOnly",
                skm_core::agents::AgentState::ProjectVisible => "ProjectVisible",
                skm_core::agents::AgentState::NotFound => "NotFound",
                skm_core::agents::AgentState::Pinned => "Pinned",
                skm_core::agents::AgentState::Ignored => "Ignored",
            };
            let state_style = match agent.state {
                skm_core::agents::AgentState::Active => Style::default().fg(Color::Green),
                skm_core::agents::AgentState::Pinned => Style::default().fg(Color::Yellow),
                skm_core::agents::AgentState::Ignored => Style::default().fg(Color::Red),
                _ => Style::default().fg(Color::DarkGray),
            };
            let mut row = Row::new(vec![
                ratatui::widgets::Cell::from(agent.id().to_string()),
                ratatui::widgets::Cell::from(agent.descriptor.name.clone()),
                ratatui::widgets::Cell::from(Span::styled(state_text, state_style)),
                ratatui::widgets::Cell::from(
                    agent
                        .matched_probe
                        .clone()
                        .unwrap_or_else(|| "-".to_string()),
                ),
            ]);
            if idx == app.agents_selected {
                row = row.style(Style::default().bg(Color::DarkGray));
            }
            row
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Length(10),
            Constraint::Length(22),
            Constraint::Length(15),
            Constraint::Min(20),
        ],
    )
    .header(header)
    .column_spacing(1);
    frame.render_widget(table, inner);

    let detail_block = Block::bordered().title(" Agent Details ");
    let detail_inner = detail_block.inner(chunks[1]);
    frame.render_widget(detail_block, chunks[1]);
    if let Some(agent) = agents.get(app.agents_selected) {
        let state_label = match agent.state {
            skm_core::agents::AgentState::Active => "Active",
            skm_core::agents::AgentState::ConfigOnly => "ConfigOnly",
            skm_core::agents::AgentState::ProjectVisible => "ProjectVisible",
            skm_core::agents::AgentState::NotFound => "NotFound",
            skm_core::agents::AgentState::Pinned => "Pinned",
            skm_core::agents::AgentState::Ignored => "Ignored",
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
                Span::styled(state_label, Style::default().fg(Color::Yellow)),
                if agent.is_custom {
                    Span::styled("  custom TOML", Style::default().fg(Color::Magenta))
                } else {
                    Span::raw("")
                },
            ]),
            Line::from(vec![
                Span::styled("matched probe: ", Style::default().fg(Color::Gray)),
                Span::raw(
                    agent
                        .matched_probe
                        .clone()
                        .unwrap_or_else(|| "-".to_string()),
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
                Span::styled("shared project: ", Style::default().fg(Color::Gray)),
                Span::raw(
                    agent
                        .resolved_shared_project_skills_dir
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "—".to_string()),
                ),
            ]),
            Line::from(Span::styled(
                format!(
                    "descriptor: {}",
                    app.paths.user_agents_dir().join(format!("{}.toml", agent.id())).display()
                ),
                Style::default().fg(Color::DarkGray),
            )),
            Line::from(Span::styled(
                "p: pin/unpin · i: ignore/unignore · o: open TOML · a: toggle undetected",
                Style::default().fg(Color::DarkGray),
            )),
        ];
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
    let block = Block::bordered().title(" Doctor (f: repair · r: re-run) ");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if let Some(err) = &app.doctor_error {
        frame.render_widget(
            Paragraph::new(format!("Doctor failed: {err}"))
                .style(Style::default().fg(Color::Red))
                .wrap(Wrap { trim: true }),
            inner,
        );
        return;
    }
    let Some(report) = &app.doctor else {
        frame.render_widget(
            Paragraph::new(format!("{} Loading doctor diagnostics…", spinner(app)))
                .style(Style::default().fg(Color::Yellow)),
            inner,
        );
        return;
    };
    if report.diagnostics.is_empty() {
        frame.render_widget(
            Paragraph::new("All checks passed — no issues found.")
                .style(Style::default().fg(Color::Green).add_modifier(Modifier::BOLD)),
            inner,
        );
        return;
    }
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
                    format!("{}: ", d.code),
                    Style::default().add_modifier(Modifier::BOLD),
                ),
                Span::raw(d.message.clone()),
            ];
            if let Some(path) = &d.path {
                spans.push(Span::styled(
                    format!(" ({})", path.display()),
                    Style::default().fg(Color::DarkGray),
                ));
            }
            if d.fixed {
                spans.push(Span::styled(
                    " [FIXED]",
                    Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
                ));
            }
            let mut line = Line::from(spans);
            if idx == app.doctor_selected {
                line = line.style(Style::default().bg(Color::DarkGray));
            }
            line
        })
        .collect();
    let selected_line = app.doctor_selected.min(report.diagnostics.len().saturating_sub(1));
    let visible = inner.height as usize;
    let scroll = if selected_line >= visible && visible > 0 {
        (selected_line + 1 - visible) as u16
    } else {
        0
    };
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        inner,
    );
}

// ---------------------------------------------------------------------------
// Footer + modals
// ---------------------------------------------------------------------------

fn render_footer(frame: &mut Frame, app: &App, area: Rect) {
    let chunks = Layout::horizontal([Constraint::Min(20), Constraint::Length(34)]).split(area);
    let left = if let Some(toast) = &app.toast {
        Line::from(Span::styled(
            toast.message.clone(),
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
            format!("Error: {err}"),
            Style::default().fg(Color::Red),
        ))
    } else {
        let hints = match app.tab {
            Tab::Matrix => {
                "j/k skill · h/l agent · Space toggle · a all · d remove · s diff · u undo · U updates · ? help · q quit"
            }
            Tab::Discover => {
                "Type query · ↑/↓ select · Enter search/add · Ctrl+u direct source · Tab switch tab"
            }
            Tab::Agents => {
                "j/k select · p pin/unpin · i ignore · o open TOML · a toggle undetected · r refresh · q quit"
            }
            Tab::Doctor => "j/k select · f repair · r re-run · q quit",
        };
        Line::from(Span::styled(hints, Style::default().fg(Color::DarkGray)))
    };
    frame.render_widget(Paragraph::new(left).wrap(Wrap { trim: true }), chunks[0]);

    let right_text = match app.status.as_ref() {
        Some(status) if status.conflicts > 0 => format!("{} conflict(s)", status.conflicts),
        _ => app
            .workspace_root
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "global".to_string()),
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            right_text,
            Style::default().fg(Color::DarkGray),
        )))
        .alignment(Alignment::Right),
        chunks[1],
    );
}

fn render_modal(frame: &mut Frame, app: &App, modal: ModalState, area: Rect) {
    match modal {
        ModalState::Help => render_help_modal(frame, area),
        ModalState::QuitConfirm => render_quit_modal(frame, app, area),
        ModalState::DiffApply => render_diff_modal(frame, app, area),
        ModalState::SourcePicker => render_source_picker(frame, app, area),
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

fn render_help_modal(frame: &mut Frame, area: Rect) {
    let rect = centered_rect(72, 78, area);
    frame.render_widget(Clear, rect);
    let block = Block::bordered().title(" Help — keybindings (Esc/Enter/? to close) ");
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let lines = vec![
        Line::from("h/j/k/l or arrows    Navigate skills list and agent matrix cells"),
        Line::from("Space                Toggle focused skill for focused agent"),
        Line::from("a                    Toggle all agents for focused skill"),
        Line::from("d                    Stage removal of focused skill"),
        Line::from("u / U                Undo last staged toggle / check upstream updates"),
        Line::from("s                    Open Diff & Apply modal for staged SyncPlan"),
        Line::from("Enter                Inspect focused skill in preview drawer"),
        Line::from("p                    Toggle preview drawer"),
        Line::from("/ / Esc              Fuzzy filter active skill list / clear filter"),
        Line::from("g                    Toggle Global vs Project scope"),
        Line::from("1-4 / Tab            Switch tabs: Matrix, Discover, Agents, Doctor"),
        Line::from("r                    Re-scan filesystem & recompute SyncPlan"),
        Line::from("?                    Toggle this help overlay"),
        Line::from("q                    Quit (prompts if unapplied staged changes exist)"),
        Line::from(""),
        Line::from(Span::styled(
            "Diff & Apply modal: j/k move · a Adopt · r Replace · s Skip · Enter apply · Esc cancel",
            Style::default().fg(Color::Yellow),
        )),
        Line::from(Span::styled(
            "Discover tab: Ctrl+u toggles direct Git URL/local path input; Enter adds focused result; `preset:<url>` adds a preset bundle",
            Style::default().fg(Color::Yellow),
        )),
        Line::from(Span::styled(
            "Agents tab: p pin · i ignore · o open TOML · a show/hide undetected",
            Style::default().fg(Color::Yellow),
        )),
        Line::from(Span::styled(
            "Doctor tab: f repair safe diagnostics · j/k move",
            Style::default().fg(Color::Yellow),
        )),
        Line::from(""),
        Line::from(Span::styled(
            "Cell glyphs: ● linked  ◐ copied  ⫘ shared-root inherited  ◇ staged add  × staged remove  ⚠ conflict  ○ off",
            Style::default().fg(Color::Cyan),
        )),
    ];
    frame.render_widget(Paragraph::new(Text::from(lines)).wrap(Wrap { trim: false }), inner);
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
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        )),
    ];
    frame.render_widget(Paragraph::new(Text::from(lines)).wrap(Wrap { trim: true }), inner);
}

fn render_diff_modal(frame: &mut Frame, app: &App, area: Rect) {
    let rect = centered_rect(84, 78, area);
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
    let chunks =
        Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).split(inner);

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
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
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
                        let resolution = app.resolution_for(target);
                        spans.push(Span::styled(
                            format!(
                                "  ! conflict {artifact_id} [{}] -> {} ({reason:?}) ",
                                agent_ids.join(","),
                                target.display()
                            ),
                            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                        ));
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
    let visible_height = chunks[0].height as usize;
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
        chunks[0],
    );
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "j/k move · a Adopt · r Replace · s Skip · Enter apply · Esc cancel",
            Style::default().fg(Color::Yellow),
        ))),
        chunks[1],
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
            let mark = if picker.chosen.contains(&idx) { "[x]" } else { "[ ]" };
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
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "j/k move · Space toggle · Enter add selected · Esc cancel",
            Style::default().fg(Color::Yellow),
        ))),
        chunks[1],
    );
}
