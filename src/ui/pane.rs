//! A pane: a title line, and the program's own screen under it.

use super::sidebar::{clip_start, state_style, waits};
use super::{Info, clip, spans_width, theme};
use crate::client::RemotePane;
use crate::frame::{self as screen, Rgbish, Run, Underline};
use crate::model::{self as fmt, Status};
use chrono::{DateTime, FixedOffset, Utc};
use ratatui::Frame;
use ratatui::buffer::{Buffer, CellDiffOption};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// What is around a pane on the screen, as far as its title has to say something of it.
#[derive(Debug, Clone, Copy)]
pub struct Place {
    /// Whether there are others beside it.
    pub tiled: bool,
    /// Whether the list of all panes is on the screen.
    pub beside_list: bool,
    /// How many panes there are, and how many of the others need somebody.
    pub panes: usize,
    pub waiting: usize,
}

/// Whose cursor a pane is drawn with: none, the program's while the view is live, or the one that selects,
/// which the daemon puts in the picture, live or not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorOf {
    None,
    Program,
    Keys,
}

/// Draws the pane and returns where the cursor goes, when it is shown.
#[allow(clippy::too_many_arguments)]
pub fn render(
    f: &mut Frame,
    rect: Rect,
    pane: &RemotePane,
    info: &Info,
    place: Place,
    cursor_of: CursorOf,
    now: DateTime<Utc>,
    zone: FixedOffset,
) -> Option<(u16, u16)> {
    let inside = super::inside(rect);
    // None until the first one has come: the pane is drawn empty for that moment.
    let picture = pane.picture.as_ref();
    let offset = picture.map_or(0, |p| p.offset);
    let others = picture.is_some_and(|p| p.others_size && !has_size(&p.frame, inside));

    let marked = info.focused && place.tiled;
    let bar = Span::styled(if marked { "▌" } else { " " }, Style::new().fg(theme::t().accent));
    let mut line = Line::from(bar);
    let title = Title::of(info, place, offset, others, now, zone);
    line.spans
        .extend(title.fitted(usize::from(rect.width).saturating_sub(2)));
    let row = Rect {
        height: rect.height.min(1),
        ..rect
    };
    f.render_widget(line, row);

    let cursor = picture.and_then(|p| draw_frame(f.buffer_mut(), inside, &p.frame));
    cursor.filter(|_| match cursor_of {
        CursorOf::None => false,
        CursorOf::Program => offset == 0 && !info.exited,
        CursorOf::Keys => true,
    })
}

/// A part of a title line, and how long it stays when there is no room for all: the lowest goes first.
struct Part {
    spans: Vec<Span<'static>>,
    stays: u8,
}

/// What a title line says, on its left and on its right.
#[derive(Default)]
struct Title {
    left: Vec<Part>,
    right: Vec<Part>,
    /// What the note of being scrolled back says where its long form has no room.
    short_note: Option<Span<'static>>,
}

/// How long the state stays, and the note that a pane is scrolled back: the only sign on the pane that what it
/// shows is old. The note turns short before the state goes, and the name is cut for it.
const STATE: u8 = 90;
const NOTE: u8 = 95;
/// Cells of a name that the note leaves at least, or all of a shorter one.
const NAME_MIN: usize = 4;

/// Between two parts.
const DOT: &str = " · ";
/// Between the left and the right, at least.
const APART: usize = 3;

impl Title {
    fn of(info: &Info, place: Place, offset: u32, others_size: bool, now: DateTime<Utc>, zone: FixedOffset) -> Title {
        let t = theme::t();
        let mut title = Title::default();
        let muted = |text: String| vec![Span::styled(text, theme::muted())];

        let name_style = if info.focused && place.tiled {
            theme::loud(t.accent)
        } else {
            theme::bold()
        };
        let (mark, mark_style) = info.mark();
        title.left(
            100,
            vec![
                Span::styled(mark, mark_style),
                Span::raw(" "),
                Span::styled(info.digit(), theme::muted()),
                Span::styled(info.display_name().to_string(), name_style),
            ],
        );
        title.left(70, muted(info.label()));
        let session = info.session.as_ref();
        if let Some(model) = session.and_then(|s| s.model.as_deref()) {
            title.left(50, muted(fmt::model(Some(model))));
        }
        let mut state = info.state(now, zone);
        if let Some(Status::NeedsYou { since, .. }) = info.status().filter(|_| !info.exited)
            && let waited = (now - *since).num_seconds()
            && waited >= 60
        {
            state = format!("{state} for {}", fmt::age(waited));
        }
        title.left(STATE, vec![Span::styled(state, state_style(info))]);

        if offset > 0 {
            let up = format!("scrollback · {offset} lines up");
            title.right(NOTE, vec![Span::styled(up, Style::new().fg(t.accent))]);
            title.short_note = Some(Span::styled(format!("↑{offset}"), Style::new().fg(t.accent)));
        } else if info.exited && info.focused {
            title.right(80, exit_keys(info));
        }
        if !place.beside_list && place.waiting > 0 && !place.tiled {
            title.right(85, vec![Span::styled(waits(place.waiting), theme::loud(t.warn))]);
        }
        if let Some((used, style)) = info.context() {
            title.right(
                60,
                vec![Span::styled(used, style), Span::styled(" context", theme::muted())],
            );
        }
        if let Some(s) = session {
            title.right(55, muted(fmt::cost(s.cost_usd)));
            title.right(20, muted(format!("{} tokens", fmt::tokens(s.tokens.total()))));
        }
        if others_size {
            // It explains what is seen, and the rest asks for something to be done.
            title.right(40, muted("size set by another client".into()));
        }
        title.right(30, muted(folder(&info.cwd)));
        if !place.beside_list && !place.tiled && place.panes > 1 {
            title.right(75, muted(format!("{}/{}", info.number, place.panes)));
        }
        title
    }

    fn left(&mut self, stays: u8, spans: Vec<Span<'static>>) {
        self.left.push(Part { spans, stays });
    }

    fn right(&mut self, stays: u8, spans: Vec<Span<'static>>) {
        self.right.push(Part { spans, stays });
    }

    /// The parts that fit in `width` cells together, the right ones at its end. The name is all that is ever cut.
    fn fitted(mut self, width: usize) -> Vec<Span<'static>> {
        while self.width() > width {
            let parts = self.left.iter().chain(&self.right);
            let lowest = parts.map(|part| part.stays).min().filter(|&stays| stays < 100);
            if lowest.is_none_or(|stays| stays >= STATE)
                && let Some(short) = self.short_note.take()
            {
                let notes = self.right.iter_mut().filter(|part| part.stays == NOTE);
                notes.for_each(|part| part.spans = vec![short.clone()]);
                continue;
            }
            let Some(lowest) = lowest else { break };
            if lowest == NOTE {
                let name = self.left.first().and_then(|part| part.spans.last());
                let name = name.map_or(0, Span::width);
                if name.saturating_sub(self.width() - width) >= name.min(NAME_MIN) {
                    break;
                }
            }
            self.left.retain(|part| part.stays != lowest);
            self.right.retain(|part| part.stays != lowest);
        }
        let over = self.width().saturating_sub(width);
        let mut spans = joined(self.left);
        if over > 0
            && let Some(name) = spans.last_mut()
        {
            name.content = clip(&name.content, name.width().saturating_sub(over)).into();
        }
        let right = joined(self.right);
        let blank = width.saturating_sub(spans_width(&spans) + spans_width(&right));
        spans.push(Span::raw(" ".repeat(blank)));
        spans.extend(right);
        spans
    }

    fn width(&self) -> usize {
        let side = |parts: &[Part]| {
            let texts: usize = parts.iter().map(|part| spans_width(&part.spans)).sum();
            texts + super::cells(DOT) * parts.len().saturating_sub(1)
        };
        let right = side(&self.right);
        side(&self.left) + right + if right > 0 { APART } else { 0 }
    }
}

fn joined(parts: Vec<Part>) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for part in parts {
        if !spans.is_empty() {
            spans.push(Span::styled(DOT, theme::faint()));
        }
        spans.extend(part.spans);
    }
    spans
}

/// Whether `frame` is of the size a program gets that is shown in `area`.
fn has_size(frame: &screen::Frame, area: Rect) -> bool {
    // No program has a smaller screen than 2 by 2.
    (frame.rows, frame.cols) == (area.height.max(2), area.width.max(2))
}

/// The end of `path`, from a folder on, where it is a long one.
fn folder(path: &str) -> String {
    const MAX: usize = 28;
    let short = clip_start(path, MAX);
    match short
        .strip_prefix('…')
        .and_then(|tail| tail.find('/').map(|at| &tail[at..]))
    {
        Some(tail) => format!("…{tail}"),
        None => short,
    }
}

/// The chords that deal with a program that has ended. A shell or a command has no session to resume.
fn exit_keys(info: &Info) -> Vec<Span<'static>> {
    let [restart, resume, close] = &info.ends;
    let resume = resume.as_ref().filter(|_| !info.resumes_nothing());
    let keys = [
        (restart.as_ref(), "restart"),
        (resume, "resume"),
        (close.as_ref(), "close"),
    ];
    let hint = |(key, what): (Option<&String>, &str)| {
        Some(vec![
            Span::raw(key?.clone()),
            Span::styled(format!(" {what}"), theme::muted()),
        ])
    };
    let hints: Vec<_> = keys.into_iter().filter_map(hint).collect();
    hints.join(&Span::raw("  "))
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
    use crate::pty::Kind;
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

    fn info() -> Info {
        let now = chrono::Utc::now();
        let mut session = Session::new(Agent::Claude, "abc", Path::new("/work"), now, Status::Idle);
        session.model = Some("claude-opus-4-6".into());
        session.context_tokens = 44_000;
        session.tokens.input = 44_000;
        session.cost_usd = Some(0.05);
        Info {
            number: 1,
            kind: Kind::Claude,
            project: "work".into(),
            name: None,
            window_title: String::new(),
            cwd: "~/work".into(),
            focused: true,
            exited: false,
            exit_code: None,
            pid: Some(1),
            session: Some(session),
            ctx_level: 0,
            busy: None,
            command: None,
            ends: ["Alt+R", "Alt+⇧R", "Alt+W"].map(|key| Some(key.into())),
            marked: false,
            reported: None,
            failed: false,
            finished: false,
        }
    }

    const ALONE: Place = Place {
        tiled: false,
        beside_list: true,
        panes: 1,
        waiting: 0,
    };

    /// The title of `info` in `width` cells, scrolled `offset` rows back.
    fn title(info: &Info, place: Place, offset: u32, others_size: bool, width: usize) -> String {
        let zone = FixedOffset::east_opt(0).unwrap();
        let title = Title::of(info, place, offset, others_size, chrono::Utc::now(), zone);
        let line = Line::from(title.fitted(width));
        assert!(line.width() <= width, "{width}: {line}");
        line.to_string()
    }

    #[test]
    fn a_title_says_less_the_narrower_it_is() {
        let says = |width| {
            let title = title(&info(), ALONE, 0, false, width);
            title.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        assert_eq!(
            says(100),
            "○ 1 work · claude · opus-4-6 · idle 22% context · $0.05 · 44k tokens · ~/work"
        );
        assert_eq!(
            says(67),
            "○ 1 work · claude · opus-4-6 · idle 22% context · $0.05 · ~/work"
        );
        assert_eq!(says(57), "○ 1 work · claude · opus-4-6 · idle 22% context · $0.05");
        assert_eq!(says(47), "○ 1 work · claude · idle 22% context · $0.05");
        assert_eq!(says(30), "○ 1 work · claude · idle");
        assert_eq!(says(15), "○ 1 work · idle");
        assert_eq!(says(8), "○ 1 work");
        assert_eq!(says(7), "○ 1 wo…");
        says(5);
    }

    #[test]
    fn a_scrolled_back_tile_says_so_however_narrow_it_is() {
        let named = Info {
            name: Some("abcdefghijkl".into()),
            ..info()
        };
        let tile = Place {
            tiled: true,
            panes: 4,
            ..ALONE
        };
        // A tile 34 wide leaves 32 cells to its title.
        let text = title(&named, tile, 7, false, 32);
        assert!(text.contains("abcdefghijkl") && text.ends_with("↑7"), "{text}");
        let text = title(&named, tile, 5000, false, 17);
        assert!(
            text.contains("abc") && text.contains('…') && text.ends_with("↑5000"),
            "{text}"
        );
        for width in 5..17 {
            title(&named, tile, 5000, false, width);
        }
    }

    #[test]
    fn a_title_has_the_number_that_goes_to_its_pane() {
        let at = |number| {
            let info = Info { number, ..info() };
            title(&info, ALONE, 0, false, 15)
        };
        assert!(at(9).starts_with("○ 9 work"), "{}", at(9));
        assert!(at(10).starts_with("○ work"), "no key goes there: {}", at(10));
    }

    #[test]
    fn a_program_that_ended_has_its_code_and_the_keys_that_deal_with_it() {
        let mut gone = Info {
            exited: true,
            exit_code: Some(3),
            ..info()
        };
        let keys = "Alt+R restart  Alt+⇧R resume  Alt+W close";
        let text = title(&gone, ALONE, 0, false, 90);
        assert!(
            text.starts_with("× 1 work · claude") && text.contains("exited (3)"),
            "{text}"
        );
        assert!(text.contains(keys), "{text}");
        gone.kind = Kind::Shell;
        assert!(title(&gone, ALONE, 0, false, 90).contains("Alt+R restart  Alt+W close"));
        // The chords go to the focused one.
        gone.focused = false;
        assert!(!title(&gone, ALONE, 0, false, 90).contains("Alt+"));
    }

    #[test]
    fn without_the_list_a_title_says_who_else_there_is() {
        let hidden = Place {
            beside_list: false,
            panes: 4,
            waiting: 1,
            ..ALONE
        };
        let text = title(&info(), hidden, 0, false, 50);
        assert!(text.contains("! 1 needs you") && text.ends_with("1/4"), "{text}");
        assert!(!title(&info(), ALONE, 0, false, 200).contains("1/1"));
        let grid = Place { tiled: true, ..hidden };
        assert!(
            !title(&info(), grid, 0, false, 200).contains("1/4"),
            "they are to be seen"
        );
    }

    #[test]
    fn a_title_says_for_how_long_it_has_been_needed() {
        let mut waits = info();
        let mut since = |minutes| {
            let since = chrono::Utc::now() - chrono::TimeDelta::minutes(minutes);
            let what = "permission: Bash".into();
            waits.session.as_mut().unwrap().status = Status::NeedsYou { what, since };
            title(&waits, ALONE, 0, false, 60)
        };
        assert!(since(3).contains("needs you for 3m"));
        assert!(since(0).contains("needs you   "), "no seconds that would have to go on");
    }

    #[test]
    fn a_long_folder_is_cut_at_a_folder() {
        assert_eq!(folder("~/web"), "~/web");
        assert_eq!(
            folder("~/Documents/Projects/StallDeckApp/gui"),
            "…/Projects/StallDeckApp/gui"
        );
        let long = "x".repeat(40);
        assert_eq!(folder(&long).chars().count(), 28);
    }

    /// A pane of `width` by 6 with a picture of `rows` by `cols`, at a size that another client gave.
    fn drawn((rows, cols): (u16, u16), width: u16, offset: u32) -> String {
        let mut remote = Remote::new();
        remote.apply(DaemonMsg::Panes(vec![PaneMeta {
            id: 1,
            kind: WireKind::Claude,
            cwd: "/work".into(),
            name: None,
            title: String::new(),
            pid: Some(1),
            exited: false,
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
        let mut terminal = Terminal::new(TestBackend::new(width, 6)).unwrap();
        let rect = Rect::new(0, 0, width, 6);
        let pane = remote.pane(1).expect("the pane");
        let (now, zone) = (chrono::Utc::now(), FixedOffset::east_opt(0).unwrap());
        terminal
            .draw(|f| {
                render(f, rect, pane, &info(), ALONE, CursorOf::None, now, zone);
            })
            .unwrap();
        let buf = terminal.backend().buffer();
        (0..width).map(|x| buf[(x, 0)].symbol()).collect()
    }

    #[test]
    fn only_a_size_other_than_this_clients_own_is_noted() {
        // The inside of a pane of 90 by 6 is 5 rows by 88 columns.
        let noted = |size| drawn(size, 90, 0).contains("size set by another client");
        assert!(!noted((5, 88)), "its own size, whoever gave it");
        assert!(noted((6, 88)), "another number of rows");
        assert!(noted((5, 89)), "another number of columns");
        // No program has a screen under 2 by 2, so that is what a smaller inside gets.
        assert!(has_size(&full_of_x(2, 10), Rect::new(0, 0, 10, 1)));
        assert!(has_size(&full_of_x(10, 2), Rect::new(0, 0, 1, 10)));
    }

    #[test]
    fn the_note_of_another_clients_size_goes_before_what_has_to_be_seen() {
        let wide = drawn((40, 200), 130, 7);
        assert!(
            wide.contains("scrollback · 7 lines up") && wide.contains("size set by another client"),
            "{wide}"
        );
        let narrow = drawn((40, 200), 60, 7);
        assert!(
            narrow.contains("scrollback · 7 lines up") && !narrow.contains("size"),
            "{narrow}"
        );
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
    fn rgb_and_default_colors() {
        assert_eq!(color(Rgbish::Default), Color::Reset);
        assert_eq!(color(Rgbish::Indexed(7)), Color::Indexed(7));
        assert_eq!(color(Rgbish::Rgb(1, 2, 3)), Color::Rgb(1, 2, 3));
    }
}
