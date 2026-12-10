//! A pane: the agent's own screen inside a titled border.

use super::{Info, rounded, theme};
use crate::pty::{Kind, Pane};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use stalltop::model::Status;
use stalltop::providers::clip;

/// Draws the pane and returns where the cursor goes, when it is shown.
pub fn render(
    f: &mut Frame,
    rect: Rect,
    pane: &mut Pane,
    info: &Info,
    show_cursor: bool,
    tick: u64,
) -> Option<(u16, u16)> {
    let t = theme::t();
    let accent = theme::accent(info.kind);
    let border = if info.needs_you() {
        if theme::pulse_on(tick) { t.warn } else { t.surface_hi }
    } else if info.focused {
        accent
    } else {
        t.surface_hi
    };

    // A name given by the user wins over the title the program set.
    let name = match &info.name {
        Some(n) => n.clone(),
        None if !info.window_title.is_empty() => info.window_title.clone(),
        None => info.project.clone(),
    };
    let name = clip(&name, (rect.width as usize).saturating_sub(24).max(8));
    let head = if info.focused {
        theme::label(accent)
    } else {
        theme::muted().add_modifier(Modifier::BOLD)
    };
    let mut block = rounded(border).title(Line::from(vec![
        Span::styled(format!(" {} {} ", info.number, info.kind.label()), head),
        Span::styled(format!(" {name} "), theme::muted()),
    ]));
    match info.status() {
        Some(Status::NeedsYou { .. }) => {
            let mark = if theme::pulse_on(tick) { "▲" } else { "△" };
            block = block.title_top(
                Line::from(Span::styled(format!(" {mark} NEEDS YOU "), theme::label(t.warn))).right_aligned(),
            );
        }
        Some(Status::RateLimited { .. }) => {
            block = block.title_top(Line::from(Span::styled(" ◼ LIMITED ", theme::label(t.bad))).right_aligned());
        }
        Some(st) => {
            let (mark, style) = theme::status_mark(st, tick);
            block =
                block.title_top(Line::from(Span::styled(format!(" {mark} {} ", st.label()), style)).right_aligned());
        }
        None => {}
    }
    let note = if pane.scroll > 0 {
        let note = format!(" scrollback · {} lines up ", pane.scroll);
        Some(Line::from(Span::styled(note, Style::new().fg(theme::t().warn))))
    } else if pane.exited() {
        Some(exit_note(pane.exit_code(), info.kind == Kind::Shell))
    } else {
        None
    };
    // A context past the warning line shows on the left of the bottom border; the note on the
    // right wins when both do not fit.
    let note_w = note.as_ref().map_or(0, Line::width);
    if let Some(badge) = context_badge(info.context_fraction())
        && badge.width() + note_w + 3 <= rect.width as usize
    {
        block = block.title_bottom(badge);
    }
    if let Some(note) = note {
        block = block.title_bottom(note.right_aligned());
    }
    let inner = super::inner(rect);
    f.render_widget(block, rect);

    let cursor = pane
        .with_screen(|screen| draw_screen(f.buffer_mut(), inner, screen))
        .flatten();
    if show_cursor && pane.scroll == 0 && !pane.exited() {
        cursor
    } else {
        None
    }
}

/// ` ctx 92% ` as a label in the gauge's colour, once the context reaches the warning line.
fn context_badge(frac: Option<f64>) -> Option<Line<'static>> {
    let frac = frac.filter(|&f| f >= crate::context::WARN_AT)?;
    Some(Line::from(Span::styled(
        format!(" ctx {:.0}% ", frac * 100.0),
        theme::label(theme::fill(frac)),
    )))
}

/// ` exited (code N) · r restart · R resume · x close `: what happened, then the keys (after
/// the prefix) that deal with it. A shell has nothing to resume.
fn exit_note(code: Option<u32>, shell: bool) -> Line<'static> {
    let t = theme::t();
    let code = code.map(|c| format!(" (code {c})")).unwrap_or_default();
    let mut spans = vec![Span::styled(format!(" exited{code}"), Style::new().fg(t.bad).bold())];
    let keys: &[(&str, &str)] = if shell {
        &[("r", "restart"), ("x", "close")]
    } else {
        &[("r", "restart"), ("R", "resume"), ("x", "close")]
    };
    for (k, what) in keys {
        spans.push(Span::styled(" · ", theme::faint()));
        spans.push(Span::styled(*k, Style::new().fg(t.ink).bold()));
        spans.push(Span::styled(format!(" {what}"), theme::muted()));
    }
    spans.push(Span::raw(" "));
    Line::from(spans)
}

/// Copies the emulated screen into the buffer. Returns the cursor cell, if visible.
fn draw_screen(buf: &mut Buffer, area: Rect, screen: &vt100::Screen) -> Option<(u16, u16)> {
    let (rows, cols) = screen.size();
    for r in 0..area.height.min(rows.get()) {
        for c in 0..area.width.min(cols.get()) {
            let Some(cell) = screen.cell(r, c) else { continue };
            if cell.is_wide_continuation() {
                continue;
            }
            let dst = &mut buf[(area.x + c, area.y + r)];
            let text = cell.contents();
            dst.set_symbol(if text.is_empty() { " " } else { text });
            dst.set_style(cell_style(cell));
        }
    }
    let (row, col) = screen.cursor_position();
    (!screen.hide_cursor() && row < area.height && col < area.width).then_some((area.x + col, area.y + row))
}

fn cell_style(cell: &vt100::Cell) -> Style {
    let mut style = Style::new().fg(color(cell.fgcolor())).bg(color(cell.bgcolor()));
    for (on, m) in [
        (cell.bold(), Modifier::BOLD),
        (cell.dim(), Modifier::DIM),
        (cell.italic(), Modifier::ITALIC),
        (cell.underline(), Modifier::UNDERLINED),
        (cell.inverse(), Modifier::REVERSED),
    ] {
        if on {
            style = style.add_modifier(m);
        }
    }
    style
}

fn color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_cells_keep_text_and_style() {
        let mut parser = vt100::Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(10).unwrap(),
            0,
        );
        parser.process(b"\x1b[1;31mhi\x1b[0m \xe4\xb8\xad!");
        let area = Rect::new(2, 1, 10, 3);
        let mut buf = Buffer::empty(Rect::new(0, 0, 14, 5));
        let cursor = draw_screen(&mut buf, area, parser.screen());
        assert_eq!(buf[(2, 1)].symbol(), "h");
        assert_eq!(buf[(2, 1)].fg, Color::Indexed(1));
        assert!(buf[(2, 1)].modifier.contains(Modifier::BOLD));
        assert_eq!(buf[(5, 1)].symbol(), "中");
        assert_eq!(buf[(7, 1)].symbol(), "!");
        assert_eq!(cursor, Some((2 + 6, 1)));
    }

    #[test]
    fn the_exit_note_names_the_keys() {
        let text = |l: Line| l.spans.iter().map(|s| s.content.to_string()).collect::<String>();
        assert_eq!(
            text(exit_note(Some(3), false)),
            " exited (code 3) · r restart · R resume · x close "
        );
        assert_eq!(text(exit_note(None, true)), " exited · r restart · x close ");
    }

    #[test]
    fn the_context_badge_appears_from_85_percent() {
        let text = |l: Line| l.spans.iter().map(|s| s.content.to_string()).collect::<String>();
        assert!(context_badge(Some(0.84)).is_none());
        assert!(context_badge(None).is_none());
        assert_eq!(context_badge(Some(0.92)).map(text).as_deref(), Some(" ctx 92% "));
    }

    #[test]
    fn rgb_and_default_colors() {
        assert_eq!(color(vt100::Color::Default), Color::Reset);
        assert_eq!(color(vt100::Color::Rgb(1, 2, 3)), Color::Rgb(1, 2, 3));
    }
}
