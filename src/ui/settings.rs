use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use super::{ACCENT, Btn, DIM, FOCUS, OK, REC, WARN, button, is_hover, panel, width, wrap};
use crate::app::{Action, App, Item, Nav, Scope};
use crate::features::Status;
use crate::providers::key_from;
use crate::providers::schema::{Field, Kind, display_value, get_bool, get_str, get_values};

const TABS_W: u16 = 22;
const LABEL_W: u16 = 24;

pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let block = panel("Settings", ACCENT);
    let inner = block.inner(area);
    f.render_widget(block, area);
    // Close button in the top border.
    let close_x = area.right().saturating_sub(13);
    button(f, app, close_x, area.y, "Esc", "Close", Action::CloseSettings, Btn::Normal);

    let body = Rect::new(inner.x, inner.y, inner.width, inner.height.saturating_sub(1));
    let hint = Rect::new(inner.x, inner.bottom().saturating_sub(1), inner.width, 1);
    let tabs = Rect::new(body.x, body.y, TABS_W.min(body.width), body.height);
    let right = Rect::new(body.x + TABS_W + 1, body.y, body.width.saturating_sub(TABS_W + 2), body.height);

    draw_tabs(f, app, tabs);
    for y in body.y..body.bottom() {
        f.buffer_mut().set_string(body.x + TABS_W, y, "│", Style::new().fg(Color::Indexed(238)));
    }
    draw_form(f, app, right);
    draw_hint(f, app, hint);
}

/// One line of the sidebar.
enum Row {
    Blank,
    Group(&'static str),
    Page { scope: Scope, index: usize, nested: bool },
}

/// The sidebar: General, then providers and features in their own groups.
/// It scrolls to keep the selected page in view when the list is long.
fn draw_tabs(f: &mut Frame, app: &mut App, r: Rect) {
    let tab = app.settings.as_ref().map(|s| s.tab).unwrap_or(0);
    let active = app.cfg.provider_id();
    let mut rows = vec![];
    for entry in app.nav() {
        match entry {
            Nav::Group(name) => rows.extend([Row::Blank, Row::Group(name)]),
            Nav::Page { scope, index, nested } => rows.push(Row::Page { scope, index, nested }),
        }
    }
    let legend_h = 3u16;
    let top = r.y + 1;
    let fits = rows.len() as u16 + legend_h < r.height;
    let avail = r.height.saturating_sub(1 + if fits { legend_h } else { 2 }) as usize;
    let selected = rows.iter().position(|row| matches!(row, Row::Page { index, .. } if *index == tab)).unwrap_or(0);
    // Keep the selection with a line of context below it, and its group
    // title above it when scrolled to the top of a group.
    let offset = if rows.len() <= avail { 0 } else { (selected + 2).saturating_sub(avail).min(rows.len() - avail) };
    let mut y = top;
    for (i, row) in rows.iter().enumerate().skip(offset).take(avail) {
        let more_above = i == offset && offset > 0;
        let more_below = i + 1 == offset + avail && i + 1 < rows.len();
        if more_above || more_below {
            let arrow = if more_above { "  ↑ more" } else { "  ↓ more" };
            f.buffer_mut().set_string(r.x, y, arrow, Style::new().fg(DIM));
            y += 1;
            continue;
        }
        let (scope, index, nested) = match row {
            Row::Blank => {
                y += 1;
                continue;
            }
            Row::Group(name) => {
                let style = Style::new().fg(DIM).add_modifier(Modifier::BOLD);
                f.buffer_mut().set_string(r.x + 2, y, name.to_uppercase(), style);
                y += 1;
                continue;
            }
            Row::Page { scope, index, nested } => (scope, *index, *nested),
        };
        let row = Rect::new(r.x, y, r.width, 1);
        let selected = index == tab;
        let hover = is_hover(app, row);
        let bg = if selected {
            FOCUS
        } else if hover {
            Color::Indexed(235)
        } else {
            Color::Reset
        };
        let (name, marker) = match scope {
            Scope::General => ("General", None),
            Scope::Provider(id) => {
                let p = app.provider_by_id(id).unwrap();
                let m = if p.id() == active {
                    Some((" ● ", OK))
                } else if !app.has_key(p.as_ref()) {
                    Some((" · ", DIM))
                } else {
                    None
                };
                (p.name(), m)
            }
            Scope::Feature(id) => {
                let ft = app.feature_by_id(id).unwrap();
                let m = match ft.status() {
                    Status::On(_) => Some((" ● ", OK)),
                    Status::Failed(_) => Some((" ! ", REC)),
                    Status::Off => None,
                };
                (ft.name(), m)
            }
        };
        let indent = if nested { "  " } else { "" };
        let mut spans = vec![
            Span::styled(if selected { "▌ " } else { "  " }, Style::new().fg(ACCENT).bg(bg)),
            Span::styled(
                format!("{indent}{name:<13}"),
                Style::new().bg(bg).fg(if selected { Color::White } else { Color::Gray }).add_modifier(if selected {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
            ),
        ];
        if let Some((m, color)) = marker {
            spans.push(Span::styled(m, Style::new().fg(color).bg(bg)));
        }
        let used: u16 = spans.iter().map(|s| s.width() as u16).sum();
        spans.push(Span::styled(" ".repeat(r.width.saturating_sub(used) as usize), Style::new().bg(bg)));
        f.buffer_mut().set_line(r.x, y, &Line::from(spans), r.width);
        app.hits.add(row, Action::Tab(index));
        y += 1;
    }
    if fits {
        let legend_y = r.bottom().saturating_sub(2);
        f.buffer_mut().set_line(
            r.x + 2,
            legend_y,
            &Line::from(vec![Span::styled("● ", Style::new().fg(OK)), Span::styled("in use / on", Style::new().fg(DIM))]),
            r.width,
        );
        f.buffer_mut().set_line(
            r.x + 2,
            legend_y + 1,
            &Line::from(vec![Span::styled("· ", Style::new().fg(DIM)), Span::styled("no API key", Style::new().fg(DIM))]),
            r.width,
        );
    }
}

fn masked(key: &str, reveal: bool) -> String {
    if reveal {
        return key.to_string();
    }
    let n = key.chars().count();
    let tail: String = key.chars().skip(n.saturating_sub(4)).collect();
    format!("{}{}", "•".repeat(n.saturating_sub(4).min(16)), tail)
}

fn value_spans(app: &App, f: &Field, scope: &Scope, reveal: bool) -> Vec<Span<'static>> {
    let t = app.scope_table(scope);
    match &f.kind {
        Kind::Secret { env } => {
            let v = get_str(&t, f.key);
            if v.trim().is_empty() {
                let env_set = key_from(&toml::Table::new(), env).is_some();
                if env_set {
                    vec![Span::styled("using ", Style::new().fg(DIM)), Span::styled(format!("${env}"), Style::new().fg(OK))]
                } else {
                    vec![
                        Span::styled("not set", Style::new().fg(WARN)),
                        Span::styled(format!("  · paste a key, or set ${env}"), Style::new().fg(DIM)),
                    ]
                }
            } else {
                vec![Span::styled(masked(v.trim(), reveal), Style::new().fg(Color::White))]
            }
        }
        Kind::Text { placeholder, .. } | Kind::Tags { placeholder } => {
            let v = display_value(f, &t);
            if v.is_empty() {
                vec![Span::styled(placeholder.to_string(), Style::new().fg(DIM))]
            } else {
                vec![Span::styled(v, Style::new().fg(Color::White))]
            }
        }
        Kind::Bool { .. } => {
            if get_bool(&t, f.key) {
                vec![Span::styled("● On", Style::new().fg(OK))]
            } else {
                vec![Span::styled("○ Off", Style::new().fg(DIM))]
            }
        }
        Kind::Int { .. } | Kind::Float { .. } => vec![
            Span::styled("‹ ", Style::new().fg(DIM)),
            Span::styled(display_value(f, &t), Style::new().fg(Color::White)),
            Span::styled(" ›", Style::new().fg(DIM)),
        ],
        Kind::MultiSelect { .. } => {
            let opts = app.options_for(f);
            let labels: Vec<String> =
                get_values(&t, f.key).iter().map(|v| opts.iter().find(|c| c.value == *v).map_or_else(|| v.clone(), |c| c.label.clone())).collect();
            let mut s = if labels.is_empty() {
                vec![Span::styled(opts.first().map_or("Default".into(), |c| c.label.clone()), Style::new().fg(DIM))]
            } else {
                vec![Span::styled(labels.join(" + "), Style::new().fg(Color::White))]
            };
            s.push(Span::styled("  ▾", Style::new().fg(ACCENT)));
            s
        }
        Kind::Select { .. } => {
            let v = get_str(&t, f.key);
            let opts = app.options_for(f);
            let label = opts.iter().find(|c| c.value == v).map(|c| c.label.clone());
            let mut s = match label {
                Some(l) => vec![Span::styled(l, Style::new().fg(Color::White))],
                None if v.is_empty() => vec![Span::styled("Default", Style::new().fg(DIM))],
                None => vec![Span::styled(v.clone(), Style::new().fg(Color::White)), Span::styled("  (custom)", Style::new().fg(DIM))],
            };
            let show_code = opts.iter().any(|c| c.value == v && !c.label.to_lowercase().contains(&v.to_lowercase()));
            if !v.is_empty() && show_code && f.key != "provider" {
                s.push(Span::styled(format!("  {v}"), Style::new().fg(DIM)));
            }
            s.push(Span::styled("  ▾", Style::new().fg(ACCENT)));
            s
        }
    }
}

fn draw_form(f: &mut Frame, app: &mut App, r: Rect) {
    let Some(st) = &app.settings else { return };
    let (tab, focus, reveal) = (st.tab, st.focus, st.reveal);
    let editing = st.editing.clone();
    let status = st.status.clone();
    let scope = app.tab_scope(tab);
    let items = app.items(tab);
    let x = r.x + 1;
    let mut y = r.y + 1;

    // Title
    let (title, sub) = match &scope {
        Scope::General => ("General".to_string(), "Provider, microphone and saving".to_string()),
        Scope::Provider(id) => {
            let p = app.provider_by_id(id).unwrap();
            let s = app.provider_settings(id);
            let diar = match p.diarization(&s) {
                crate::providers::Diarization::Unsupported => " · no speaker labels",
                _ => " · speaker labels supported",
            };
            (p.name().to_string(), format!("{}{diar}", p.mode().describe()))
        }
        Scope::Feature(id) => {
            let ft = app.feature_by_id(id).unwrap();
            (ft.name().to_string(), ft.description().to_string())
        }
    };
    let feature_status = match &scope {
        Scope::Feature(id) => app.feature_by_id(id).map(|ft| ft.status()),
        _ => None,
    };
    let mut tl = vec![Span::styled(title, Style::new().fg(Color::White).add_modifier(Modifier::BOLD))];
    if let Scope::Provider(id) = &scope
        && *id == app.cfg.provider_id()
    {
        tl.push(Span::styled("  ● in use", Style::new().fg(OK)));
    }
    if let Some(Status::On(_)) = &feature_status {
        tl.push(Span::styled("  ● on", Style::new().fg(OK)));
    }
    let w = r.width.saturating_sub(2);
    f.buffer_mut().set_line(x, y, &Line::from(tl), w);
    f.buffer_mut().set_line(x, y + 1, &Line::from(Span::styled(sub, Style::new().fg(DIM))), w);
    y += 3;
    match &feature_status {
        Some(Status::On(m)) => {
            f.buffer_mut().set_line(x, y - 1, &Line::from(Span::styled(m.clone(), Style::new().fg(OK))), w);
            y += 1;
        }
        Some(Status::Failed(m)) => {
            f.buffer_mut().set_line(x, y - 1, &Line::from(Span::styled(m.clone(), Style::new().fg(REC))), w);
            y += 1;
        }
        _ => {}
    }

    let help_h = 3u16;
    let fields: Vec<(usize, Field)> =
        items.iter().enumerate().filter_map(|(i, it)| if let Item::Field(f) = it { Some((i, f.clone())) } else { None }).collect();
    let has_buttons = items.iter().any(|i| matches!(i, Item::Button(_)));
    let rows_avail = r.bottom().saturating_sub(y + help_h + 3 + if has_buttons { 2 } else { 0 }) as usize;
    // Scroll the field list to keep the focused row visible.
    let mut offset = app.settings.as_ref().map(|s| s.offset).unwrap_or(0);
    if focus < fields.len() {
        if focus < offset {
            offset = focus;
        } else if rows_avail > 0 && focus >= offset + rows_avail {
            offset = focus + 1 - rows_avail;
        }
    }
    offset = offset.min(fields.len().saturating_sub(rows_avail.max(1)));
    if let Some(st) = &mut app.settings {
        st.offset = offset;
    }
    let value_x = x + LABEL_W;
    app.settings_value_x = value_x;
    let value_w = r.right().saturating_sub(value_x + 1);
    for (row, (i, field)) in fields.iter().enumerate().skip(offset).take(rows_avail) {
        let _ = row;
        let row_rect = Rect::new(r.x, y, r.width, 1);
        let is_focus = *i == focus;
        let hover = is_hover(app, row_rect);
        let bg = if is_focus {
            FOCUS
        } else if hover {
            Color::Indexed(235)
        } else {
            Color::Reset
        };
        f.buffer_mut().set_style(row_rect, Style::new().bg(bg));
        let marker = if is_focus { "▸ " } else { "  " };
        let label = Line::from(vec![
            Span::styled(marker, Style::new().fg(ACCENT).bg(bg)),
            Span::styled(field.label.to_string(), Style::new().fg(if is_focus { Color::White } else { Color::Gray }).bg(bg)),
        ]);
        f.buffer_mut().set_line(x - 1, y, &label, LABEL_W);
        app.hits.add(row_rect, Action::Item(*i));
        match (&editing, is_focus) {
            (Some(input), true) => super::text_input(f, input, value_x, y, value_w.min(60)),
            _ => {
                let spans = value_spans(app, field, &scope, reveal);
                let mut line = Line::from(spans);
                line = line.patch_style(Style::new().bg(bg));
                f.buffer_mut().set_line(value_x, y, &line, value_w);
                if matches!(field.kind, Kind::Int { .. } | Kind::Float { .. }) {
                    let vw = line.width() as u16;
                    app.hits.add(Rect::new(value_x, y, 2, 1), Action::Adjust(*i, -1));
                    app.hits.add(Rect::new(value_x + vw.saturating_sub(2), y, 2, 1), Action::Adjust(*i, 1));
                }
            }
        }
        y += 1;
    }
    if offset + rows_avail < fields.len() {
        f.buffer_mut().set_string(value_x, y, "↓ more", Style::new().fg(DIM));
    }

    // Buttons
    if has_buttons {
        y += 1;
        let by = y;
        let mut bx = x + 1;
        for (i, it) in items.iter().enumerate() {
            let Item::Button(b) = it else { continue };
            let kind = if i == focus { Btn::Selected } else { Btn::Normal };
            bx += button(f, app, bx, by, b.key, b.label, Action::Item(i), kind) + 2;
        }
        let _ = bx;
        y += 1;
    }
    if let Some((msg, err)) = &status {
        y += 1;
        let style = Style::new().fg(if *err { REC } else { OK });
        let help_top = r.bottom().saturating_sub(help_h);
        let room = help_top.saturating_sub(y).min(3) as usize;
        let lines: Vec<Line> = wrap(&[(msg, style)], r.width.saturating_sub(4) as usize).into_iter().take(room).map(Line::from).collect();
        let h = lines.len() as u16;
        f.render_widget(Paragraph::new(lines), Rect::new(x + 1, y, r.width.saturating_sub(3), h));
    }

    // Help for the focused row.
    let help = match items.get(focus) {
        Some(Item::Field(f)) => {
            let mut h = f.help.to_string();
            let how = match f.kind {
                Kind::Bool { .. } => "Enter or click toggles.",
                Kind::Select { custom: true, .. } => "Enter opens the list; type to filter or enter your own value.",
                Kind::Select { .. } => "Enter opens the list; ←/→ cycles.",
                Kind::MultiSelect { .. } => "Enter opens the list; Space checks as many as you like.",
                Kind::Int { .. } | Kind::Float { .. } => "←/→ adjusts, Enter types a value.",
                Kind::Secret { .. } => "Enter to edit or paste; v shows or hides keys.",
                Kind::Tags { .. } => "Enter to edit; separate entries with commas.",
                Kind::Text { .. } => "Enter to edit.",
            };
            h.push_str("  ");
            h.push_str(how);
            h
        }
        Some(Item::Button(b)) => b.help.to_string(),
        None => String::new(),
    };
    let hy = r.bottom().saturating_sub(help_h);
    f.buffer_mut().set_string(r.x, hy, "─".repeat(r.width as usize), Style::new().fg(Color::Indexed(238)));
    let lines: Vec<Line> =
        wrap(&[(&help, Style::new().fg(Color::Gray))], r.width.saturating_sub(2) as usize).into_iter().take(2).map(Line::from).collect();
    f.render_widget(Paragraph::new(lines), Rect::new(x, hy + 1, r.width.saturating_sub(2), 2));
}

fn draw_hint(f: &mut Frame, app: &App, r: Rect) {
    let editing = app.settings.as_ref().is_some_and(|s| s.editing.is_some());
    let tab = app.settings.as_ref().map(|s| s.tab).unwrap_or(0);
    let mut pairs: Vec<(String, String)> = if editing {
        [("Enter", "save"), ("Esc", "cancel"), ("Tab", "save & next"), ("Ctrl+U", "clear")].map(|(k, d)| (k.into(), d.into())).to_vec()
    } else {
        [("↑↓", "move"), ("Enter", "edit"), ("←→", "change"), ("Tab", "next page")].map(|(k, d)| (k.into(), d.into())).to_vec()
    };
    if !editing {
        let scope = app.tab_scope(tab);
        for it in app.items(tab) {
            if let Item::Button(b) = it
                && !b.key.is_empty()
            {
                pairs.push((b.key.into(), b.label.to_lowercase()));
            }
        }
        if matches!(scope, Scope::Provider(_)) {
            pairs.push(("v".into(), "show keys".into()));
        }
        pairs.push(("Esc".into(), "back".into()));
    }
    let mut spans = vec![Span::raw(" ")];
    for (k, d) in &pairs {
        spans.push(Span::styled(k.to_string(), Style::new().fg(ACCENT)));
        spans.push(Span::styled(format!(" {d}   "), Style::new().fg(DIM)));
    }
    let path = crate::config::tilde(&crate::config::path());
    let note = if app.demo { "demo mode · settings aren't saved".to_string() } else { path };
    let used: u16 = spans.iter().map(|s| s.width() as u16).sum();
    f.buffer_mut().set_line(r.x, r.y, &Line::from(spans), r.width);
    let nw = width(&note);
    if used + nw + 2 < r.width {
        f.buffer_mut().set_string(r.right() - nw - 1, r.y, &note, Style::new().fg(DIM));
    }
}
