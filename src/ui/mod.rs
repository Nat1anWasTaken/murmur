//! Drawing. Every clickable element registers its rect in `app.hits`.

pub mod dialogs;
pub mod main_view;
pub mod settings;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::app::{Action, App, Hits};
use crate::transcript::is_cjk;

pub const ACCENT: Color = Color::Cyan;
pub const DIM: Color = Color::DarkGray;
pub const REC: Color = Color::Red;
pub const OK: Color = Color::Green;
pub const WARN: Color = Color::Yellow;
pub const CHIP: Color = Color::Indexed(236);
pub const CHIP_HOVER: Color = Color::Indexed(239);
pub const FOCUS: Color = Color::Indexed(237);

pub const SPEAKER_COLORS: [Color; 8] =
    [Color::Cyan, Color::Magenta, Color::Yellow, Color::Green, Color::LightBlue, Color::LightRed, Color::LightCyan, Color::LightMagenta];

pub fn speaker_color(i: usize) -> Color {
    SPEAKER_COLORS[i % SPEAKER_COLORS.len()]
}

/// One rendered transcript line. Header lines carry the speaker key so a
/// click on the label can rename that speaker.
#[derive(Debug, Clone)]
pub struct TLine {
    pub spans: Vec<Span<'static>>,
    pub speaker: Option<String>,
    pub label_width: u16,
}

pub fn draw(f: &mut Frame, app: &mut App) {
    app.hits = Hits::default();
    let area = f.area();
    if area.width < 20 || area.height < 6 {
        f.render_widget(Paragraph::new("Window too small"), area);
        return;
    }
    if app.settings.is_some() {
        settings::draw(f, app, area);
    } else {
        main_view::draw(f, app, area);
    }
    draw_toasts(f, app, area);
    if app.modal.is_some() {
        app.hits.modal_start = Some(app.hits.list.len());
        dialogs::draw(f, app, area);
    }
}

pub fn width(s: &str) -> u16 {
    UnicodeWidthStr::width(s) as u16
}

pub fn is_hover(app: &App, r: Rect) -> bool {
    // Hover only counts for the topmost layer.
    let in_modal_layer = app.hits.modal_start.is_some();
    (app.modal.is_none() || in_modal_layer) && app.mouse.is_some_and(|(x, y)| r.contains((x, y).into()))
}

#[derive(Clone, Copy)]
pub enum Btn {
    Normal,
    Primary(Color),
    Selected,
}

/// Draw a clickable button `[key label]` at (x, y). Returns its width.
#[allow(clippy::too_many_arguments)]
pub fn button(f: &mut Frame, app: &mut App, x: u16, y: u16, key: &str, label: &str, action: Action, kind: Btn) -> u16 {
    let text_w = if key.is_empty() {
        width(label) + 2
    } else if label.is_empty() {
        width(key) + 2
    } else {
        width(key) + width(label) + 3
    };
    let r = Rect::new(x, y, text_w, 1);
    let r = r.intersection(f.area());
    if r.width == 0 {
        return 0;
    }
    let hover = is_hover(app, r);
    let (bg, fg) = match kind {
        Btn::Primary(c) => (if hover { c } else { CHIP }, if hover { Color::Black } else { c }),
        Btn::Selected => (ACCENT, Color::Black),
        Btn::Normal => (if hover { CHIP_HOVER } else { CHIP }, Color::White),
    };
    let key_style = match kind {
        Btn::Selected => Style::new().bg(bg).fg(Color::Black).add_modifier(Modifier::BOLD),
        Btn::Primary(_) if hover => Style::new().bg(bg).fg(Color::Black).add_modifier(Modifier::BOLD),
        _ => Style::new().bg(bg).fg(ACCENT).add_modifier(Modifier::BOLD),
    };
    let base = Style::new().bg(bg).fg(fg);
    let mut spans = vec![Span::styled(" ", base)];
    if !key.is_empty() {
        spans.push(Span::styled(key.to_string(), key_style));
        if !label.is_empty() {
            spans.push(Span::styled(" ", base));
        }
    }
    if !label.is_empty() {
        spans.push(Span::styled(label.to_string(), base));
    }
    spans.push(Span::styled(" ", base));
    f.buffer_mut().set_line(r.x, r.y, &Line::from(spans), r.width);
    app.hits.add(r, action);
    r.width
}

/// Center a w×h rect in `area`.
pub fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect::new(area.x + (area.width - w) / 2, area.y + (area.height - h) / 2, w, h)
}

pub fn panel(title: &str, color: Color) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(color))
        .title(Span::styled(format!(" {title} "), Style::new().fg(color).add_modifier(Modifier::BOLD)))
}

/// Word-wrap styled text. CJK characters can break anywhere; words longer
/// than the width are split.
pub fn wrap(parts: &[(&str, Style)], width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(4);
    // (text, style, space_before)
    let mut tokens: Vec<(String, Style, bool)> = vec![];
    for (text, style) in parts {
        let mut cur = String::new();
        let mut space = !tokens.is_empty();
        for c in text.chars() {
            if c.is_whitespace() {
                if !cur.is_empty() {
                    tokens.push((std::mem::take(&mut cur), *style, space));
                }
                space = true;
            } else if is_cjk(c) {
                if !cur.is_empty() {
                    tokens.push((std::mem::take(&mut cur), *style, space));
                    space = false;
                }
                tokens.push((c.to_string(), *style, space));
                space = false;
            } else {
                cur.push(c);
            }
        }
        if !cur.is_empty() {
            tokens.push((cur, *style, space));
        }
    }
    let mut lines: Vec<Vec<Span<'static>>> = vec![];
    let mut line: Vec<(String, Style)> = vec![];
    let mut w = 0usize;
    let push = |line: &mut Vec<(String, Style)>, s: &str, st: Style| match line.last_mut() {
        Some((t, ls)) if *ls == st => t.push_str(s),
        _ => line.push((s.to_string(), st)),
    };
    let flush = |line: &mut Vec<(String, Style)>, lines: &mut Vec<Vec<Span<'static>>>| {
        lines.push(line.drain(..).map(|(t, s)| Span::styled(t, s)).collect());
    };
    for (tok, style, space) in tokens {
        let tw = UnicodeWidthStr::width(tok.as_str());
        let sep = usize::from(space && w > 0);
        if w + sep + tw <= width {
            if sep == 1 {
                // The space takes the style of the following word so dim interim text stays dim.
                push(&mut line, " ", style);
            }
            push(&mut line, &tok, style);
            w += sep + tw;
            continue;
        }
        if w > 0 {
            flush(&mut line, &mut lines);
            w = 0;
        }
        if tw <= width {
            push(&mut line, &tok, style);
            w = tw;
            continue;
        }
        for c in tok.chars() {
            let cw = c.width().unwrap_or(0);
            if w + cw > width {
                flush(&mut line, &mut lines);
                w = 0;
            }
            push(&mut line, &c.to_string(), style);
            w += cw;
        }
    }
    if !line.is_empty() {
        flush(&mut line, &mut lines);
    }
    lines
}

pub fn text_input(f: &mut Frame, input: &crate::input::TextInput, x: u16, y: u16, w: u16) {
    // Keep the cursor visible by scrolling the text horizontally.
    let chars: Vec<char> = input.value.chars().collect();
    let before: String = chars[..input.cursor].iter().collect();
    let bw = width(&before);
    let skip_w = bw.saturating_sub(w.saturating_sub(2));
    let mut cw = 0;
    let mut start = 0;
    while start < chars.len() && cw < skip_w {
        cw += unicode_width::UnicodeWidthChar::width(chars[start]).unwrap_or(0) as u16;
        start += 1;
    }
    let style = Style::new().fg(Color::White).bg(Color::Indexed(238));
    let cursor_style = Style::new().fg(Color::Black).bg(Color::White);
    let mut spans = vec![];
    let visible_before: String = chars[start..input.cursor].iter().collect();
    spans.push(Span::styled(visible_before, style));
    let at = chars.get(input.cursor).map(|c| c.to_string()).unwrap_or_else(|| " ".into());
    spans.push(Span::styled(at, cursor_style));
    let after: String = chars.get(input.cursor + 1..).map(|s| s.iter().collect()).unwrap_or_default();
    spans.push(Span::styled(after, style));
    let used: u16 = spans.iter().map(|s| s.width() as u16).sum();
    if used < w {
        spans.push(Span::styled(" ".repeat((w - used) as usize), style));
    }
    f.buffer_mut().set_line(x, y, &Line::from(spans), w);
}

fn draw_toasts(f: &mut Frame, app: &mut App, area: Rect) {
    let max_w = area.width.saturating_sub(4).min(64) as usize;
    let mut bottom = area.bottom().saturating_sub(2);
    for t in app.toasts.iter().rev() {
        let (icon, color) = if t.error { ("✗ ", REC) } else { ("✓ ", OK) };
        let text = format!("{icon}{}", t.text);
        let lines = wrap(&[(&text, Style::new().fg(Color::White))], max_w.saturating_sub(4));
        let lines: Vec<Line> = lines.into_iter().take(4).map(Line::from).collect();
        let w = lines.iter().map(|l| l.width()).max().unwrap_or(0) as u16 + 4;
        let h = lines.len() as u16 + 2;
        if bottom < area.y + h + 1 {
            break;
        }
        let r = Rect::new(area.right().saturating_sub(w + 1), bottom - h, w, h);
        f.render_widget(Clear, r);
        let block = Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(color));
        f.render_widget(Paragraph::new(lines).block(block).style(Style::new().bg(Color::Indexed(235))), r);
        bottom -= h;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(lines: &[Vec<Span>]) -> Vec<String> {
        lines.iter().map(|l| l.iter().map(|s| s.content.as_ref()).collect()).collect()
    }

    #[test]
    fn wraps_words() {
        let l = wrap(&[("the quick brown fox jumps", Style::new())], 10);
        assert_eq!(text(&l), vec!["the quick", "brown fox", "jumps"]);
    }

    #[test]
    fn wraps_cjk_and_long_words() {
        let l = wrap(&[("你好世界你好", Style::new())], 6);
        assert_eq!(text(&l), vec!["你好世", "界你好"]);
        let l = wrap(&[("abcdefghij", Style::new())], 4);
        assert_eq!(text(&l), vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn keeps_styles_apart() {
        let dim = Style::new().fg(DIM);
        let l = wrap(&[("Hello there", Style::new()), ("and more", dim)], 40);
        assert_eq!(text(&l), vec!["Hello there and more"]);
        assert_eq!(l[0].len(), 2);
        assert_eq!(l[0][1].style, dim);
    }
}
