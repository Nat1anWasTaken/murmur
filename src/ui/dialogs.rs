use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

use super::{ACCENT, Btn, DIM, FOCUS, REC, button, centered, is_hover, panel, width, wrap};
use crate::app::{Action, App, Modal};

pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    match &app.modal {
        Some(Modal::Help) => help(f, app, area),
        Some(Modal::Confirm(_)) => confirm(f, app, area),
        Some(Modal::Input(_)) => input(f, app, area),
        Some(Modal::Picker(_)) => picker(f, app, area),
        None => {}
    }
}

fn frame(f: &mut Frame, app: &mut App, r: Rect, title: &str, color: Color) -> Rect {
    f.render_widget(Clear, r);
    let block = panel(title, color);
    let inner = block.inner(r);
    f.render_widget(block.style(Style::new().bg(Color::Indexed(234))), r);
    app.hits.modal_area = Some(r);
    app.hits.add(r, Action::Nothing);
    inner
}

fn help(f: &mut Frame, app: &mut App, area: Rect) {
    let rows: &[(&str, &str)] = &[
        ("Space / Enter", "Start or stop transcribing"),
        ("c", "Copy transcript to the clipboard"),
        ("s", "Save transcript to a file"),
        ("x", "Clear transcript"),
        ("r", "Rename a speaker (or click a speaker label)"),
        ("p", "Switch provider"),
        ("d", "Choose input device"),
        ("l", "Speaker labels on/off"),
        ("t", "Timestamps on/off"),
        (",", "Settings: API keys, models, languages"),
        ("↑↓ j k / wheel", "Scroll"),
        ("PgUp PgDn g", "Page up/down, top"),
        ("End / G", "Jump to live text"),
        ("q / Ctrl+C", "Quit (asks to save unsaved text)"),
    ];
    let w = 62u16;
    let h = rows.len() as u16 + 6;
    let r = centered(area, w, h);
    let inner = frame(f, app, r, "Keys", ACCENT);
    let mut lines: Vec<Line> = vec![Line::from("")];
    for (k, d) in rows {
        lines.push(Line::from(vec![
            Span::styled(format!("  {k:<16}"), Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)),
            Span::styled(d.to_string(), Style::new().fg(Color::White)),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled("  Everything is clickable too. Press any key to close.", Style::new().fg(DIM))));
    f.render_widget(Paragraph::new(lines), inner);
}

fn confirm(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(Modal::Confirm(c)) = &app.modal else { return };
    let (title, body, buttons, selected) = (c.title.clone(), c.body.clone(), c.buttons.clone(), c.selected);
    let w = 56u16.min(area.width.saturating_sub(4));
    let body_lines = wrap(&[(&body, Style::new().fg(Color::White))], w.saturating_sub(6) as usize);
    let h = body_lines.len() as u16 + 6;
    let r = centered(area, w, h);
    let inner = frame(f, app, r, &title, ACCENT);
    let lines: Vec<Line> = body_lines.into_iter().map(Line::from).collect();
    f.render_widget(Paragraph::new(lines), Rect::new(inner.x + 2, inner.y + 1, inner.width.saturating_sub(4), inner.height));
    let by = inner.bottom().saturating_sub(2);
    let total: u16 = buttons.iter().map(|(k, b)| width(k) + width(b) + 4).sum::<u16>();
    let mut bx = inner.right().saturating_sub(total + 1);
    for (i, (key, b)) in buttons.iter().enumerate() {
        let kind = if i == selected { Btn::Selected } else { Btn::Normal };
        bx += button(f, app, bx, by, key, b, Action::ModalButton(i), kind) + 1;
    }
}

fn input(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(Modal::Input(m)) = &app.modal else { return };
    let (title, hint, input, error) = (m.title.clone(), m.hint.clone(), m.input.clone(), m.error.clone());
    let w = 72u16.min(area.width.saturating_sub(4));
    let r = centered(area, w, 9);
    let inner = frame(f, app, r, &title, ACCENT);
    let x = inner.x + 2;
    let iw = inner.width.saturating_sub(4);
    super::text_input(f, &input, x, inner.y + 1, iw);
    app.hits.add(Rect::new(x, inner.y + 1, iw, 1), Action::Nothing);
    let (msg, color) = match &error {
        Some(e) => (e.clone(), REC),
        None => (hint, DIM),
    };
    f.buffer_mut().set_line(x, inner.y + 3, &Line::from(Span::styled(msg, Style::new().fg(color))), iw);
    let by = inner.bottom().saturating_sub(1);
    let ok_w = width("Enter") + width("OK") + 3;
    let cancel_w = width("Esc") + width("Cancel") + 3;
    let bx = inner.right().saturating_sub(ok_w + cancel_w + 3);
    let used = button(f, app, bx, by, "Enter", "OK", Action::ModalButton(0), Btn::Selected);
    button(f, app, bx + used + 1, by, "Esc", "Cancel", Action::ModalButton(1), Btn::Normal);
}

fn picker(f: &mut Frame, app: &mut App, area: Rect) {
    let Some(Modal::Picker(p)) = &app.modal else { return };
    let visible = p.visible();
    let (title, filter, loading, current, refreshable) = (p.title.clone(), p.filter.clone(), p.loading, p.current.clone(), p.refreshable);
    let (multi, checked) = (p.multi, p.checked.clone());
    let mut selected = p.selected.min(visible.len().saturating_sub(1));
    let w = 66u16.min(area.width.saturating_sub(4));
    let list_h = (visible.len() as u16).clamp(3, area.height.saturating_sub(10).max(3));
    let h = list_h + 6;
    let r = centered(area, w, h);
    let inner = frame(f, app, r, &title, ACCENT);
    let x = inner.x + 1;
    let iw = inner.width.saturating_sub(2);

    // Filter row
    f.buffer_mut().set_string(x, inner.y, "Filter ", Style::new().fg(DIM));
    super::text_input(f, &filter, x + 7, inner.y, iw.saturating_sub(7));

    // List
    let top = inner.y + 2;
    let mut offset = match &app.modal {
        Some(Modal::Picker(p)) => p.offset,
        _ => 0,
    };
    let lh = list_h as usize;
    if selected < offset {
        offset = selected;
    } else if selected >= offset + lh {
        offset = selected + 1 - lh;
    }
    if loading && visible.is_empty() {
        f.buffer_mut().set_string(x + 1, top, "Loading…", Style::new().fg(DIM));
    } else if visible.is_empty() {
        f.buffer_mut().set_string(x + 1, top, "No matches", Style::new().fg(DIM));
    }
    for (row, (i, c)) in visible.iter().enumerate().skip(offset).take(lh).enumerate() {
        let y = top + row as u16;
        let rr = Rect::new(x, y, iw, 1);
        let hover = is_hover(app, rr);
        if hover && app.mouse_moved_recently() {
            selected = i;
        }
        let is_sel = i == selected;
        let bg = if is_sel { FOCUS } else { Color::Indexed(234) };
        let mark = match (multi, checked.contains(&c.value)) {
            (true, true) => "[✓] ",
            (true, false) => "[ ] ",
            (false, _) if c.value == current => "✓ ",
            (false, _) => "  ",
        };
        let mut spans = vec![
            Span::styled(if is_sel { "▸" } else { " " }, Style::new().fg(ACCENT).bg(bg)),
            Span::styled(mark, Style::new().fg(super::OK).bg(bg)),
            Span::styled(c.label.clone(), Style::new().fg(if is_sel { Color::White } else { Color::Gray }).bg(bg)),
        ];
        if !c.value.is_empty() && !c.label.to_lowercase().contains(&c.value.to_lowercase()) {
            spans.push(Span::styled(format!("  {}", c.value), Style::new().fg(DIM).bg(bg)));
        }
        let used: u16 = spans.iter().map(|s| s.width() as u16).sum();
        if used < iw {
            spans.push(Span::styled(" ".repeat((iw - used) as usize), Style::new().bg(bg)));
        }
        f.buffer_mut().set_line(x, y, &Line::from(spans), iw);
        app.hits.add(rr, Action::PickerItem(i));
    }
    if visible.len() > offset + lh {
        f.buffer_mut().set_string(inner.right().saturating_sub(10), top + list_h, "↓ more", Style::new().fg(DIM));
    }

    // Footer
    let fy = inner.bottom().saturating_sub(1);
    let keys: &[(&str, &str)] = if multi {
        &[("↑↓", " choose  "), ("Space", " check  "), ("Esc", " cancel")]
    } else {
        &[("↑↓", " choose  "), ("Enter", " select  "), ("Esc", " cancel")]
    };
    let hint = Line::from(
        keys.iter().flat_map(|(k, what)| [Span::styled(*k, Style::new().fg(ACCENT)), Span::styled(*what, Style::new().fg(DIM))]).collect::<Vec<_>>(),
    );
    f.buffer_mut().set_line(x, fy, &hint, iw);
    if multi {
        let bw = width("Apply") + width("Enter") + 3;
        button(f, app, inner.right().saturating_sub(bw + 1), fy, "Enter", "Apply", Action::PickerApply, Btn::Selected);
    }
    if refreshable {
        let label = if loading { "Loading…" } else { "Refresh" };
        let bw = width(label) + width("Ctrl+R") + 3;
        button(f, app, inner.right().saturating_sub(bw + 1), fy, "Ctrl+R", label, Action::PickerRefresh, Btn::Normal);
    }
    if let Some(Modal::Picker(p)) = &mut app.modal {
        p.offset = offset;
        p.selected = selected;
    }
}
