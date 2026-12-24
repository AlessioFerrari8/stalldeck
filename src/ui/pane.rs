//! A pane: the agent's own screen inside a titled border.

use super::{Info, rounded, theme};
use crate::client::RemotePane;
use crate::frame::{self as screen, Rgbish, Run, Underline};
use crate::model::{Status, clip};
use crate::pty::Kind;
use ratatui::Frame;
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Draws the pane and returns where the cursor goes, when it is shown.
pub fn render(
    f: &mut Frame,
    rect: Rect,
    pane: &RemotePane,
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
    let inner = super::inner(rect);
    // None until the first one has come: the pane is drawn empty for that moment.
    let picture = pane.picture.as_ref();
    let offset = picture.map_or(0, |p| p.offset);
    let note = if offset > 0 {
        let note = format!(" scrollback · {offset} lines up ");
        Some(Line::from(Span::styled(note, Style::new().fg(theme::t().warn))))
    } else if info.exited {
        Some(exit_note(info.exit_code, info.kind == Kind::Shell))
    } else {
        None
    };
    // A context past the warning line shows on the left of the bottom border; the note on the
    // right wins when both do not fit.
    let note_w = note.as_ref().map_or(0, Line::width);
    let badge = context_badge(info.context_fraction()).filter(|b| b.width() + note_w + 3 <= rect.width as usize);
    // Another client's size is said where there is room left for it, next to the note, and never cut:
    // it explains what is seen, the rest asks for something to be done.
    let others = picture.is_some_and(|p| p.others_size && !has_size(&p.frame, inner));
    let others = others.then(|| Line::from(Span::styled(" size set by another client ", theme::faint())));
    let taken: usize = [&badge, &note].into_iter().flatten().map(|l| l.width() + 1).sum();
    let others = others.filter(|l| taken + l.width() + 2 <= rect.width as usize);
    if let Some(badge) = badge {
        block = block.title_bottom(badge);
    }
    for right in [others, note].into_iter().flatten() {
        block = block.title_bottom(right.right_aligned());
    }
    f.render_widget(block, rect);

    let cursor = picture.and_then(|p| draw_frame(f.buffer_mut(), inner, &p.frame));
    cursor.filter(|_| show_cursor && offset == 0 && !info.exited)
}

/// Whether `frame` is of the size a program gets that is shown in `area`.
fn has_size(frame: &screen::Frame, area: Rect) -> bool {
    // No program has a smaller screen than 2 by 2.
    (frame.rows, frame.cols) == (area.height.max(2), area.width.max(2))
}

/// ` ctx 92% ` as a label in the gauge's colour, once the context reaches the warning line.
fn context_badge(frac: Option<f64>) -> Option<Line<'static>> {
    let frac = frac.filter(|&f| f >= crate::context::WARN_AT)?;
    Some(Line::from(Span::styled(
        format!(" ctx {:.0}% ", frac * 100.0),
        theme::label(theme::fill(frac)),
    )))
}

/// ` exited (code N) · Alt+R restart · Alt+⇧R resume · Alt+W close `: what happened, then the
/// chords that deal with it. A shell has nothing to resume.
fn exit_note(code: Option<u32>, shell: bool) -> Line<'static> {
    let t = theme::t();
    let code = code.map(|c| format!(" (code {c})")).unwrap_or_default();
    let mut spans = vec![Span::styled(format!(" exited{code}"), Style::new().fg(t.bad).bold())];
    let keys: &[(&str, &str)] = if shell {
        &[("Alt+R", "restart"), ("Alt+W", "close")]
    } else {
        &[("Alt+R", "restart"), ("Alt+⇧R", "resume"), ("Alt+W", "close")]
    };
    for (k, what) in keys {
        spans.push(Span::styled(" · ", theme::faint()));
        spans.push(Span::styled(*k, Style::new().fg(t.ink).bold()));
        spans.push(Span::styled(format!(" {what}"), theme::muted()));
    }
    spans.push(Span::raw(" "));
    Line::from(spans)
}

/// Copies a screen into the buffer, cut to `area`. Returns the cursor cell, if visible.
fn draw_frame(buf: &mut Buffer, area: Rect, frame: &screen::Frame) -> Option<(u16, u16)> {
    for (y, row) in frame.lines.iter().take(area.height as usize).enumerate() {
        let y = area.y + y as u16;
        for (x, symbol, run) in row.cells() {
            if x >= area.width {
                break;
            }
            let fits = !run.wide || x + 1 < area.width;
            let dst = &mut buf[(area.x + x, y)];
            dst.set_symbol(if symbol.is_empty() || !fits { " " } else { symbol });
            dst.set_style(run_style(run));
            if run.wide && fits {
                // Covered by the wide character. Marked as skipped, not just blank: ratatui
                // sizes some emoji as one cell, and would write the blank one column too far.
                let covered = &mut buf[(area.x + x + 1, y)];
                covered.reset();
                covered.set_diff_option(CellDiffOption::Skip);
            }
        }
    }
    let (row, col) = frame.cursor?;
    (row < area.height && col < area.width).then_some((area.x + col, area.y + row))
}

fn run_style(run: &Run) -> Style {
    let a = run.attrs;
    let mut style = Style::new().fg(color(run.fg)).bg(color(run.bg));
    for (on, m) in [
        (a.bold, Modifier::BOLD),
        (a.dim, Modifier::DIM),
        (a.italic, Modifier::ITALIC),
        // ratatui has a single underline: curly, dotted and the rest draw as a plain one.
        (a.underline != Underline::None, Modifier::UNDERLINED),
        (a.strikeout, Modifier::CROSSED_OUT),
        (a.inverse, Modifier::REVERSED),
        (a.hidden, Modifier::HIDDEN),
    ] {
        if on {
            style = style.add_modifier(m);
        }
    }
    style
}

fn color(c: Rgbish) -> Color {
    match c {
        Rgbish::Default => Color::Reset,
        Rgbish::Indexed(i) => Color::Indexed(i),
        Rgbish::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Remote;
    use crate::frame::{Attrs, Row, Run, Underline};
    use crate::model::{Agent, Session};
    use crate::proto::{DaemonMsg, FrameMsg, PaneMeta, WireKind};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::path::Path;

    fn run(text: &str, fg: Rgbish, attrs: Attrs, width: u16, wide: bool) -> Run {
        Run {
            text: text.into(),
            fg,
            bg: Rgbish::Default,
            attrs,
            width,
            wide,
        }
    }

    #[test]
    fn screen_cells_keep_text_and_style() {
        // `\e[1;31mhi\e[0m 中!` on a 3×10 screen, cursor after the `!`.
        let bold = Attrs {
            bold: true,
            ..Attrs::default()
        };
        let plain = Attrs::default();
        let blank = || Row {
            runs: vec![run(&" ".repeat(10), Rgbish::Default, plain, 10, false)],
        };
        let frame = screen::Frame {
            rows: 3,
            cols: 10,
            lines: vec![
                Row {
                    runs: vec![
                        run("hi", Rgbish::Indexed(1), bold, 2, false),
                        run(" ", Rgbish::Default, plain, 1, false),
                        run("中", Rgbish::Default, plain, 2, true),
                        run("!    ", Rgbish::Default, plain, 5, false),
                    ],
                },
                blank(),
                blank(),
            ],
            cursor: Some((0, 6)),
        };
        let area = Rect::new(2, 1, 10, 3);
        let mut buf = Buffer::empty(Rect::new(0, 0, 14, 5));
        let cursor = draw_frame(&mut buf, area, &frame);
        assert_eq!(buf[(2, 1)].symbol(), "h");
        assert_eq!(buf[(2, 1)].fg, Color::Indexed(1));
        assert!(buf[(2, 1)].modifier.contains(Modifier::BOLD));
        assert_eq!(buf[(5, 1)].symbol(), "中");
        assert_eq!(buf[(7, 1)].symbol(), "!");
        assert_eq!(cursor, Some((2 + 6, 1)));
    }

    #[test]
    fn a_frame_larger_than_the_area_is_cut() {
        // A wide character on the area's last column would spill onto the border.
        let plain = Attrs::default();
        let frame = screen::Frame {
            rows: 2,
            cols: 4,
            lines: vec![
                Row {
                    runs: vec![
                        run("ab", Rgbish::Default, plain, 2, false),
                        run("中", Rgbish::Default, plain, 2, true),
                    ],
                },
                Row {
                    runs: vec![run("cdef", Rgbish::Default, plain, 4, false)],
                },
            ],
            cursor: Some((1, 3)),
        };
        let mut buf = Buffer::empty(Rect::new(0, 0, 5, 2));
        buf[(3, 0)].set_symbol("|");
        let cursor = draw_frame(&mut buf, Rect::new(0, 0, 3, 1), &frame);
        assert_eq!(buf[(2, 0)].symbol(), " ");
        assert_eq!(buf[(3, 0)].symbol(), "|", "nothing drawn past the area");
        assert_eq!(buf[(0, 1)].symbol(), " ", "the second row is below the area");
        assert_eq!(cursor, None);
    }

    /// A screen of `rows` by `cols` full of `x`.
    fn full_of_x(rows: u16, cols: u16) -> screen::Frame {
        let text = "x".repeat(usize::from(cols));
        let row = Row {
            runs: vec![run(&text, Rgbish::Default, Attrs::default(), cols, false)],
        };
        screen::Frame {
            rows,
            cols,
            lines: vec![row; usize::from(rows)],
            cursor: Some((rows - 1, cols - 1)),
        }
    }

    #[test]
    fn a_bigger_frame_is_clipped_and_a_smaller_one_padded() {
        // The rectangle sits inside a larger buffer, so that a write outside it would show.
        let written = |rect: Rect, rows, cols| {
            let mut buf = Buffer::empty(Rect::new(0, 0, rect.right() + 2, rect.bottom() + 2));
            let cursor = draw_frame(&mut buf, rect, &full_of_x(rows, cols));
            let area = buf.area;
            let cells = (0..area.height).flat_map(|y| (0..area.width).map(move |x| (x, y)));
            let written: Vec<(u16, u16)> = cells.filter(|&at| buf[at].symbol() == "x").collect();
            (written, cursor)
        };
        let filled = |rect: Rect| -> Vec<(u16, u16)> {
            (rect.y..rect.bottom())
                .flat_map(|y| (rect.x..rect.right()).map(move |x| (x, y)))
                .collect()
        };
        let small = Rect::new(2, 1, 80, 24);
        let (cells, cursor) = written(small, 40, 120);
        assert_eq!((cells, cursor), (filled(small), None), "clipped to the rectangle");
        let big = Rect::new(2, 1, 120, 40);
        let (cells, cursor) = written(big, 24, 80);
        assert_eq!(cells, filled(small), "the rest of the rectangle stays empty");
        assert_eq!(cursor, Some((81, 24)));
    }

    /// The bottom border of a pane `width` wide, scrolled `offset` rows back, whose size is another client's.
    fn border(width: u16, offset: u32, exited: bool, context: u64) -> String {
        bottom(&drawn((40, 200), width, offset, exited, context))
    }

    fn bottom(buf: &Buffer) -> String {
        let y = buf.area.bottom() - 1;
        (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect()
    }

    /// A pane of `width` by 6 with a picture of `rows` by `cols`, at a size that another client gave.
    fn drawn((rows, cols): (u16, u16), width: u16, offset: u32, exited: bool, context: u64) -> Buffer {
        let mut remote = Remote::new();
        remote.apply(DaemonMsg::Panes(vec![PaneMeta {
            id: 1,
            kind: WireKind::Claude,
            cwd: "/work".into(),
            name: None,
            title: String::new(),
            pid: Some(1),
            exited,
            exit_code: None,
            rows: 40,
            cols: 200,
            history: 100,
            last_session: None,
            spawned_at: chrono::Utc::now(),
            workspace: None,
            busy: None,
        }]));
        let screen = full_of_x(rows, cols);
        remote.apply(DaemonMsg::Frame(FrameMsg {
            pane: 1,
            seq: 1,
            rows,
            cols,
            others_size: true,
            full: true,
            lines: (0..).zip(screen.lines).collect(),
            cursor: None,
            history: 100,
            offset,
        }));
        let mut session = Session::new(
            Agent::Claude,
            "abc",
            Path::new("/work"),
            chrono::Utc::now(),
            Status::Idle,
        );
        session.model = Some("claude-opus-5-5".into());
        session.context_tokens = context;
        let info = Info {
            number: 1,
            kind: Kind::Claude,
            project: "work".into(),
            name: None,
            window_title: String::new(),
            cwd: "/work".into(),
            focused: true,
            exited,
            exit_code: None,
            pid: Some(1),
            session: Some(session),
            ctx_level: 0,
            busy: None,
        };
        let mut terminal = Terminal::new(TestBackend::new(width, 6)).unwrap();
        let rect = Rect::new(0, 0, width, 6);
        let pane = remote.pane(1).expect("the pane");
        terminal
            .draw(|f| {
                render(f, rect, pane, &info, false, 0);
            })
            .unwrap();
        terminal.backend().buffer().clone()
    }

    #[test]
    fn only_a_size_other_than_this_clients_own_is_noted() {
        // The inside of a pane of 60 by 6 is 4 rows by 58 columns.
        let noted = |size| bottom(&drawn(size, 60, 0, false, 0)).contains("size set by another client");
        assert!(!noted((4, 58)), "its own size, whoever gave it");
        assert!(noted((5, 58)), "another number of rows");
        assert!(noted((4, 59)), "another number of columns");
        // No program has a screen under 2 by 2, so that is what a smaller inside gets.
        assert!(has_size(&full_of_x(2, 10), Rect::new(0, 0, 10, 1)));
        assert!(has_size(&full_of_x(10, 2), Rect::new(0, 0, 1, 10)));
    }

    #[test]
    fn the_note_of_another_clients_size_is_the_first_to_go_where_the_border_is_short() {
        let note = " size set by another client ";
        // Alone it needs its own width and the two corners.
        assert!(border(30, 0, false, 0).contains(note));
        assert!(!border(29, 0, false, 0).contains("size"), "not cut off in the middle");
        let cell = &drawn((40, 200), 30, 0, false, 0)[(2, 5)];
        assert_eq!(cell.symbol(), "s");
        assert_eq!((Some(cell.fg), cell.modifier), (theme::faint().fg, Modifier::empty()));

        let wide = border(100, 7, false, 0);
        let (at, scrolled) = (wide.find(note), wide.find(" scrollback · 7 lines up "));
        assert!(at < scrolled && at.is_some(), "{wide}");
        let narrow = border(50, 7, false, 0);
        assert!(
            narrow.contains("scrollback · 7 lines up") && !narrow.contains("size"),
            "{narrow}"
        );

        let exited = border(60, 0, true, 0);
        assert!(
            exited.contains("Alt+⇧R resume · Alt+W close") && !exited.contains("size"),
            "{exited}"
        );

        let badge = border(42, 0, false, 190_000);
        assert!(badge.contains("ctx 95%") && badge.contains(note), "{badge}");
        let badge = border(36, 0, false, 190_000);
        assert!(badge.contains("ctx 95%") && !badge.contains("size"), "{badge}");
    }

    #[test]
    fn the_cell_under_a_wide_character_is_never_written() {
        // ratatui sizes `⚠\u{fe0f}` as one cell, the emulator and the outer terminal as two.
        // If the covered cell were written, it would land one column too far and eat `c`.
        let plain = Attrs::default();
        let frame = |runs: Vec<Run>| screen::Frame {
            rows: 1,
            cols: 8,
            lines: vec![Row { runs }],
            cursor: None,
        };
        let area = Rect::new(0, 0, 8, 1);
        let mut before = Buffer::empty(area);
        let text = run("abcdefgh", Rgbish::Default, plain, 8, false);
        draw_frame(&mut before, area, &frame(vec![text]));
        let mut after = Buffer::empty(area);
        let emoji = run("\u{26a0}\u{fe0f}", Rgbish::Default, plain, 2, true);
        let rest = run("cdefgh", Rgbish::Default, plain, 6, false);
        draw_frame(&mut after, area, &frame(vec![emoji, rest]));
        let written: Vec<u16> = before.diff(&after).iter().map(|(x, _, _)| *x).collect();
        assert_eq!(written, vec![0], "only the emoji changes on screen: {written:?}");
    }

    #[test]
    fn every_attr_becomes_a_modifier() {
        let attrs = Attrs {
            bold: true,
            dim: true,
            italic: true,
            underline: Underline::Curly,
            strikeout: true,
            inverse: true,
            hidden: true,
        };
        let style = run_style(&run("x", Rgbish::Rgb(1, 2, 3), attrs, 1, false));
        assert_eq!(style.fg, Some(Color::Rgb(1, 2, 3)));
        assert_eq!(style.bg, Some(Color::Reset));
        assert_eq!(
            style.add_modifier,
            Modifier::BOLD
                | Modifier::DIM
                | Modifier::ITALIC
                | Modifier::UNDERLINED
                | Modifier::CROSSED_OUT
                | Modifier::REVERSED
                | Modifier::HIDDEN
        );
        assert_eq!(
            run_style(&run("x", Rgbish::Default, Attrs::default(), 1, false)).add_modifier,
            Modifier::empty()
        );
    }

    #[test]
    fn the_exit_note_names_the_keys() {
        let text = |l: Line| l.spans.iter().map(|s| s.content.to_string()).collect::<String>();
        assert_eq!(
            text(exit_note(Some(3), false)),
            " exited (code 3) · Alt+R restart · Alt+⇧R resume · Alt+W close "
        );
        assert_eq!(text(exit_note(None, true)), " exited · Alt+R restart · Alt+W close ");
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
        assert_eq!(color(Rgbish::Default), Color::Reset);
        assert_eq!(color(Rgbish::Indexed(7)), Color::Indexed(7));
        assert_eq!(color(Rgbish::Rgb(1, 2, 3)), Color::Rgb(1, 2, 3));
    }
}
