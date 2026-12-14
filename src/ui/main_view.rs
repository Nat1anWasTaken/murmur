use ratatui::Frame;
use ratatui::layout::{Alignment, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState};

use super::{ACCENT, Btn, CHIP, CHIP_HOVER, DIM, OK, REC, TLine, WARN, button, is_hover, panel, speaker_color, width, wrap};
use crate::app::{Action, App, Rec, RenderCache, fmt_num};
use crate::providers::Diarization;
use crate::transcript::clock;

pub fn draw(f: &mut Frame, app: &mut App, area: Rect) {
    let header = Rect::new(area.x, area.y, area.width, 1);
    let footer = Rect::new(area.x, area.bottom() - 1, area.width, 1);
    let body = Rect::new(area.x, area.y + 1, area.width, area.height.saturating_sub(2));
    draw_header(f, app, header);
    draw_transcript(f, app, body);
    draw_footer(f, app, footer);
}

#[allow(clippy::too_many_arguments)]
fn chip(f: &mut Frame, app: &mut App, x: u16, y: u16, max_x: u16, text: &str, fg: Color, bg: Color, action: Option<Action>) -> u16 {
    if x >= max_x {
        return 0;
    }
    let w = (width(text) + 2).min(max_x - x);
    let r = Rect::new(x, y, w, 1);
    let hover = action.is_some() && is_hover(app, r);
    let bg = if hover && bg == CHIP { CHIP_HOVER } else { bg };
    let line = Line::from(Span::styled(format!(" {text} "), Style::new().fg(fg).bg(bg)));
    f.buffer_mut().set_line(x, y, &line, w);
    if let Some(a) = action {
        app.hits.add(r, a);
    }
    w
}

fn draw_header(f: &mut Frame, app: &mut App, r: Rect) {
    let y = r.y;
    let meter_w: u16 = if r.width >= 70 { 14 } else { 0 };
    let max_x = r.right().saturating_sub(meter_w + 1);
    let mut x = r.x;
    let title = Line::from(Span::styled(" murmur ", Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)));
    f.buffer_mut().set_line(x, y, &title, 8);
    x += 9;

    let blink = (app.tick / 8).is_multiple_of(2);
    let (status, fg, bg) = match app.rec {
        Rec::Idle => ("○ Ready".to_string(), Color::White, CHIP),
        Rec::Connecting => ("◌ Connecting…".to_string(), Color::Black, WARN),
        Rec::Recording => (format!("{} REC {}", if blink { "●" } else { " " }, clock(app.elapsed().as_secs_f64())), Color::White, REC),
        Rec::Stopping => ("◌ Finishing…".to_string(), Color::Black, WARN),
    };
    x += chip(f, app, x, y, max_x, &status, fg, bg, Some(Action::ToggleRecord)) + 1;

    let p = app.provider();
    let s = app.provider_settings(p.id());
    let prov = format!("{} · {} ▾", p.name(), p.summary(&s));
    x += chip(f, app, x, y, max_x, &prov, ACCENT, CHIP, Some(Action::PickProvider)) + 1;

    let (spk, spk_fg) = match app.diarization() {
        Diarization::On => ("Speakers on", OK),
        Diarization::Off => ("Speakers off", DIM),
        Diarization::Unsupported => ("No speaker labels", DIM),
    };
    let spk_w = width(spk) + 3;
    let dev = format!("Mic: {} ▾", app.device_label());
    let dev_room = max_x.saturating_sub(x + spk_w);
    if dev_room > 12 {
        let dev = truncate(&dev, dev_room.saturating_sub(3) as usize);
        x += chip(f, app, x, y, max_x, &dev, Color::White, CHIP, Some(Action::PickDevice)) + 1;
    }
    chip(f, app, x, y, max_x, spk, spk_fg, CHIP, Some(Action::ToggleDiarization));

    if meter_w > 0 {
        let level = app.level.get();
        let db = 20.0 * level.max(1e-6).log10();
        let cells = 12usize;
        let filled = (((db + 60.0) / 60.0).clamp(0.0, 1.0) * cells as f32).round() as usize;
        let active = matches!(app.rec, Rec::Recording | Rec::Connecting);
        let mut spans = vec![];
        for i in 0..cells {
            let c = if i < filled && active {
                if i >= 10 {
                    REC
                } else if i >= 8 {
                    WARN
                } else {
                    OK
                }
            } else {
                Color::Indexed(238)
            };
            spans.push(Span::styled(if i < filled && active { "▮" } else { "▯" }, Style::new().fg(c)));
        }
        let mx = r.right() - meter_w;
        f.buffer_mut().set_line(mx + 1, y, &Line::from(spans), cells as u16);
    }
}

pub fn truncate(s: &str, max: usize) -> String {
    if width(s) as usize <= max {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if w + cw + 1 > max {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

fn build_lines(app: &App, width: usize) -> Vec<TLine> {
    let t = &app.transcript;
    let ts = app.cfg.show_timestamps();
    let any_speaker = !t.speakers().is_empty();
    let mut out: Vec<TLine> = vec![];
    let text_style = Style::new().fg(Color::White);
    let interim_style = Style::new().fg(Color::Gray).add_modifier(Modifier::ITALIC);
    for (i, b) in t.blocks().iter().enumerate() {
        if i > 0 {
            out.push(TLine { spans: vec![], speaker: None, label_width: 0 });
        }
        let mut header: Vec<Span<'static>> = vec![];
        let mut label_width = 0;
        match &b.speaker {
            Some(k) => {
                let label = format!(" {} ", t.speaker_name(k));
                label_width = super::width(&label);
                let c = speaker_color(t.speaker_index(k));
                header.push(Span::styled(label, Style::new().bg(c).fg(Color::Black).add_modifier(Modifier::BOLD)));
            }
            None if any_speaker => {
                header.push(Span::styled(" … ", Style::new().bg(Color::Indexed(238)).fg(Color::White)));
            }
            None => {}
        }
        if ts {
            if !header.is_empty() {
                header.push(Span::raw("  "));
            }
            header.push(Span::styled(clock(b.start), Style::new().fg(DIM)));
        }
        if !header.is_empty() {
            out.push(TLine { spans: header, speaker: b.speaker.clone(), label_width });
        }
        let parts = [(b.text.as_str(), text_style), (b.interim.as_str(), interim_style)];
        for l in wrap(&parts, width) {
            out.push(TLine { spans: l, speaker: None, label_width: 0 });
        }
    }
    out
}

fn draw_transcript(f: &mut Frame, app: &mut App, r: Rect) {
    let recording = matches!(app.rec, Rec::Recording | Rec::Connecting);
    let border = if recording { REC } else { DIM };
    let words = app.transcript.word_count();
    let mut block = panel("Transcript", if recording { REC } else { Color::Gray }).border_style(Style::new().fg(border));
    if words > 0 {
        let dur = clock(app.transcript.duration());
        block = block.title(Line::from(Span::styled(format!(" {} words · {dur} ", fmt_num(words)), Style::new().fg(DIM))).right_aligned());
    }
    let inner = block.inner(r);
    f.render_widget(block, r);
    if inner.height == 0 || inner.width < 4 {
        return;
    }

    if app.transcript.is_empty() && app.transcript.interim.is_empty() {
        draw_empty(f, app, inner);
        return;
    }

    let text_w = inner.width.saturating_sub(3);
    let key = (app.transcript.version, text_w, app.cfg.show_timestamps());
    if app.cache.as_ref().map(|c| c.key) != Some(key) {
        let lines = build_lines(app, text_w as usize);
        app.cache = Some(RenderCache { key, lines });
    }
    let h = inner.height as usize;
    app.view_height = h;
    let total = app.total_lines();
    let max = total.saturating_sub(h);
    if app.follow || app.scroll >= max {
        app.scroll = max;
        app.follow = true;
    }
    let start = app.scroll;
    let visible: Vec<TLine> = app.cache.as_ref().unwrap().lines[start..(start + h).min(total)].to_vec();
    for (i, l) in visible.iter().enumerate() {
        let y = inner.y + i as u16;
        f.buffer_mut().set_line(inner.x + 1, y, &Line::from(l.spans.clone()), text_w);
        if let Some(k) = &l.speaker {
            app.hits.add(Rect::new(inner.x + 1, y, l.label_width, 1), Action::RenameSpeaker(k.clone()));
        }
    }
    if total > h {
        let mut state = ScrollbarState::new(max + 1).position(start).viewport_content_length(h);
        let sb = Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .thumb_style(Style::new().fg(Color::Gray))
            .track_style(Style::new().fg(Color::Indexed(237)));
        f.render_stateful_widget(sb, Rect::new(r.x, r.y + 1, r.width, r.height.saturating_sub(2)), &mut state);
    }
    if !app.follow {
        let label = "↓ Live";
        let w = width(label) + width("End") + 3;
        let x = r.right().saturating_sub(w + 2);
        button(f, app, x, r.bottom() - 1, "End", label, Action::JumpLive, Btn::Primary(ACCENT));
    }
}

fn draw_empty(f: &mut Frame, app: &mut App, inner: Rect) {
    let p = app.provider();
    let has_key = app.has_key(p.as_ref());
    let mut lines: Vec<Line> = vec![];
    let recording = matches!(app.rec, Rec::Recording | Rec::Connecting);
    if recording {
        let msg = if app.rec == Rec::Connecting { format!("Connecting to {}…", p.name()) } else { "Listening. Start speaking.".into() };
        lines.push(Line::from(Span::styled(msg, Style::new().fg(Color::White).add_modifier(Modifier::BOLD))));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("Text appears here as it's recognized.", Style::new().fg(DIM))));
    } else {
        lines.push(Line::from(Span::styled("Real-time transcription", Style::new().fg(Color::White).add_modifier(Modifier::BOLD))));
        lines.push(Line::from(""));
        lines.push(Line::from(""));
        lines.push(Line::from(""));
        let s = app.provider_settings(p.id());
        lines.push(Line::from(Span::styled(format!("{} · {}", p.name(), p.summary(&s)), Style::new().fg(DIM))));
        lines.push(Line::from(Span::styled(format!("Mic: {}", app.device_label()), Style::new().fg(DIM))));
    }
    let h = lines.len() as u16 + 3;
    let top = inner.y + inner.height.saturating_sub(h) / 2;
    let area = Rect::new(inner.x, top, inner.width, h.min(inner.height));
    f.render_widget(Paragraph::new(lines).alignment(Alignment::Center), area);
    if !recording {
        let label = "● Start recording";
        let w = width(label) + width("Space") + 3;
        let x = inner.x + inner.width.saturating_sub(w) / 2;
        if top + 2 < inner.bottom() {
            button(f, app, x, top + 2, "Space", label, Action::ToggleRecord, Btn::Primary(OK));
        }
        if !has_key {
            let msg = format!("No {} API key yet", p.name());
            let w = width(&msg) + width("Add key") + width(",") + 5;
            let x = inner.x + inner.width.saturating_sub(w) / 2;
            let y = top + 7;
            if y < inner.bottom() {
                f.buffer_mut().set_line(x, y, &Line::from(Span::styled(msg.clone(), Style::new().fg(WARN))), width(&msg));
                button(f, app, x + width(&msg) + 1, y, ",", "Add key", Action::OpenSettings, Btn::Primary(WARN));
            }
        }
    }
}

fn draw_footer(f: &mut Frame, app: &mut App, r: Rect) {
    let y = r.y;
    let mut x = r.x + 1;
    let (rec_label, rec_kind) = match app.rec {
        Rec::Idle => ("● Start", Btn::Primary(OK)),
        Rec::Connecting | Rec::Recording => ("■ Stop", Btn::Primary(REC)),
        Rec::Stopping => ("Finishing…", Btn::Normal),
    };
    x += button(f, app, x, y, "Space", rec_label, Action::ToggleRecord, rec_kind) + 1;
    let items: [(&str, &str, Action); 6] = [
        ("c", "Copy", Action::Copy),
        ("s", "Save", Action::Save),
        ("x", "Clear", Action::Clear),
        (",", "Settings", Action::OpenSettings),
        ("?", "Help", Action::Help),
        ("q", "Quit", Action::Quit),
    ];
    // Drop the labels when they don't fit, keeping the keys.
    // Measured against the widest record button so the layout doesn't jump on start/stop.
    let full: u16 = items.iter().map(|(k, l, _)| width(k) + width(l) + 4).sum::<u16>();
    let narrow = r.x + 1 + width("Space Finishing…") + 3 + full >= r.right();
    for (k, l, a) in items {
        if x + 6 >= r.right() {
            break;
        }
        x += button(f, app, x, y, k, if narrow { "" } else { l }, a, Btn::Normal) + 1;
    }
    let state = if app.transcript.is_empty() {
        None
    } else if app.transcript.dirty {
        Some(("● unsaved", WARN))
    } else if app.saved_path.is_some() {
        Some(("✓ saved", OK))
    } else {
        None
    };
    if let Some((s, c)) = state {
        let w = width(s);
        if x + w + 2 < r.right() {
            f.buffer_mut().set_line(r.right() - w - 1, y, &Line::from(Span::styled(s, Style::new().fg(c))), w);
        }
    }
}
