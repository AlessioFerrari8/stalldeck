//! The terminal emulator of one pane, on `alacritty_terminal`.
//!
//! This is the only module that names `alacritty_terminal` types: the rest of stalldeck sees
//! plain bytes, strings and numbers, so the emulator can change again without touching it.

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::COUNT as COLOUR_COUNT;
use alacritty_terminal::term::{Config, Osc52, Term, TermMode};
use alacritty_terminal::vte::ansi::{Processor, Rgb};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

/// Smallest screen the emulator accepts. `alacritty_terminal` needs two columns, so that a
/// wide character always fits, and one line; a pane squeezed to nothing keeps this size
/// rather than reaching a grid that cannot hold the cursor.
const MIN_ROWS: u16 = 1;
const MIN_COLS: u16 = 2;

const DEFAULT_FG: Rgb = Rgb {
    r: 0xe6,
    g: 0xe6,
    b: 0xe6,
};
const DEFAULT_BG: Rgb = Rgb { r: 0, g: 0, b: 0 };

/// `NamedColor::Background` as a colour index.
const BACKGROUND: usize = 257;

/// xterm's default for palette entry `i`: 16 named colours, a 6×6×6 cube, 24 greys.
fn xterm_colour(i: u8) -> Rgb {
    const NAMED: [(u8, u8, u8); 16] = [
        (0x00, 0x00, 0x00),
        (0xcd, 0x00, 0x00),
        (0x00, 0xcd, 0x00),
        (0xcd, 0xcd, 0x00),
        (0x00, 0x00, 0xee),
        (0xcd, 0x00, 0xcd),
        (0x00, 0xcd, 0xcd),
        (0xe5, 0xe5, 0xe5),
        (0x7f, 0x7f, 0x7f),
        (0xff, 0x00, 0x00),
        (0x00, 0xff, 0x00),
        (0xff, 0xff, 0x00),
        (0x5c, 0x5c, 0xff),
        (0xff, 0x00, 0xff),
        (0x00, 0xff, 0xff),
        (0xff, 0xff, 0xff),
    ];
    let (r, g, b) = match i {
        0..=15 => NAMED[i as usize],
        16..=231 => {
            let step = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
            let v = i - 16;
            (step(v / 36), step(v / 6 % 6), step(v % 6))
        }
        _ => {
            let grey = 8 + 10 * (i - 232);
            (grey, grey, grey)
        }
    };
    Rgb { r, g, b }
}

/// Collects what the terminal asks of its host while bytes are parsed. `Term` calls it from
/// inside `Processor::advance`, where the emulator is borrowed, so events are queued and read
/// once parsing returns.
struct Listener(Sender<Event>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let _ = self.0.send(event);
    }
}

/// The screen size in the shape `alacritty_terminal` takes it.
struct Size {
    rows: usize,
    cols: usize,
}

impl Size {
    fn new(rows: u16, cols: u16) -> Size {
        Size {
            rows: rows.max(MIN_ROWS) as usize,
            cols: cols.max(MIN_COLS) as usize,
        }
    }
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

/// Terminal modes a host needs to encode input for the program.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modes {
    pub application_cursor: bool,
    pub bracketed_paste: bool,
    /// Any mouse reporting (click, drag or motion) is on.
    pub mouse: bool,
    /// The kitty keyboard flags in effect (bit 1 disambiguate … bit 16 associated text).
    pub kitty_flags: u8,
}

/// A screen and its parser. What the program asks of the host while it is fed (replies,
/// title, bell) is kept here until the host takes it.
pub struct Emulator {
    term: Term<Listener>,
    proc: Processor,
    events: Receiver<Event>,
    replies: Vec<Vec<u8>>,
    title: String,
    bell: bool,
    /// Foreground and background reported to `OSC 10/11` queries.
    query_colours: (Rgb, Rgb),
}

impl Emulator {
    /// A blank screen of `rows` × `cols` that keeps `history` lines of scrollback.
    pub fn new(rows: u16, cols: u16, history: usize) -> Emulator {
        let (tx, events) = channel();
        let config = Config {
            scrolling_history: history,
            // Off until keys.rs can encode the protocol; the query then gets no reply and
            // programs fall back to legacy keys.
            kitty_keyboard: false,
            osc52: Osc52::OnlyCopy,
            ..Config::default()
        };
        Emulator {
            term: Term::new(config, &Size::new(rows, cols), Listener(tx)),
            proc: Processor::new(),
            events,
            replies: Vec::new(),
            title: String::new(),
            bell: false,
            query_colours: (DEFAULT_FG, DEFAULT_BG),
        }
    }

    /// Parses output of the program; replies, title and bell are queued for the host.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.proc.advance(&mut self.term, bytes);
        self.drain_events();
    }

    /// When the synchronized update in progress must be shown even if the program never ends
    /// it. `Processor` checks its timeout only when more bytes arrive, so a program that opens
    /// an update and goes quiet would leave the text hidden: the host waits until this instant
    /// and then calls [`Emulator::flush_sync`].
    pub fn sync_deadline(&self) -> Option<Instant> {
        self.proc.sync_timeout().sync_timeout()
    }

    /// Applies the bytes held by an unfinished synchronized update.
    pub fn flush_sync(&mut self) {
        self.proc.stop_sync(&mut self.term);
        self.drain_events();
    }

    fn drain_events(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Title(title) => {
                    self.title = title.chars().filter(|c| !c.is_control()).collect();
                }
                Event::ResetTitle => self.title.clear(),
                Event::Bell => self.bell = true,
                Event::PtyWrite(text) => self.replies.push(text.into_bytes()),
                Event::ColorRequest(index, reply) => {
                    let rgb = self.query_colour(index);
                    self.replies.push(reply(rgb).into_bytes());
                }
                Event::TextAreaSizeRequest(reply) => {
                    let grid = self.term.grid();
                    // stalldeck draws in cells and does not know their pixels: 0 tells the
                    // program so, as xterm does without a window.
                    let size = WindowSize {
                        num_lines: grid.screen_lines() as u16,
                        num_cols: grid.columns() as u16,
                        cell_width: 0,
                        cell_height: 0,
                    };
                    self.replies.push(reply(size).into_bytes());
                }
                // Not acted on yet: the clipboard (phase 3), and what only matters to a
                // windowed terminal or to alacritty's own event loop, which stalldeck does not
                // use.
                Event::ClipboardStore(..)
                | Event::ClipboardLoad(..)
                | Event::CursorBlinkingChange
                | Event::MouseCursorDirty
                | Event::Wakeup
                | Event::Exit
                | Event::ChildExit(_) => {}
            }
        }
    }

    /// The foreground and background to report when a program asks, so it can pick colours
    /// that read on the screen it is drawn on. Until the host knows better, a dark default.
    pub fn set_query_colours(&mut self, fg: (u8, u8, u8), bg: (u8, u8, u8)) {
        let rgb = |(r, g, b)| Rgb { r, g, b };
        self.query_colours = (rgb(fg), rgb(bg));
    }

    /// The colour behind `index` as `Term` numbers them: the 256 palette entries, then the
    /// foreground, background and cursor. A colour the program redefined is reported as such.
    fn query_colour(&self, index: usize) -> Rgb {
        if index < COLOUR_COUNT
            && let Some(rgb) = self.term.colors()[index]
        {
            return rgb;
        }
        match index {
            0..=255 => xterm_colour(index as u8),
            BACKGROUND => self.query_colours.1,
            _ => self.query_colours.0,
        }
    }

    /// Bytes to write back to the program, in the order its queries came.
    pub fn take_replies(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.replies)
    }

    /// Whether the bell rang since the last call.
    pub fn take_bell(&mut self) -> bool {
        std::mem::take(&mut self.bell)
    }

    /// The window title the program set, without control characters.
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Re-wraps the normal screen to the new width. Sizes below one line and two columns are
    /// raised to that.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.term.resize(Size::new(rows, cols));
    }

    /// Lines of scrollback above the screen.
    pub fn history(&self) -> usize {
        self.term.grid().history_size()
    }

    pub fn modes(&self) -> Modes {
        let mode = *self.term.mode();
        Modes {
            application_cursor: mode.contains(TermMode::APP_CURSOR),
            bracketed_paste: mode.contains(TermMode::BRACKETED_PASTE),
            mouse: mode.intersects(TermMode::MOUSE_MODE),
            kitty_flags: ((mode & TermMode::KITTY_KEYBOARD_PROTOCOL).bits()
                >> TermMode::DISAMBIGUATE_ESC_CODES.bits().trailing_zeros()) as u8,
        }
    }

    /// The text of screen line `row`, without trailing blanks. For tests and diagnostics; the
    /// UI draws frames.
    pub fn line_text(&self, row: usize) -> String {
        let grid = self.term.grid();
        if row >= grid.screen_lines() {
            return String::new();
        }
        let line = &grid[Line(row as i32)];
        (0..grid.columns())
            .map(|x| &line[Column(x)])
            .filter(|cell| {
                !cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            })
            .map(|cell| cell.c)
            .collect::<String>()
            .trim_end()
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_reaches_the_grid() {
        let mut emu = Emulator::new(5, 20, 100);
        emu.feed(b"hello");
        assert_eq!(emu.line_text(0), "hello");
    }

    #[test]
    fn title_is_kept_without_control_chars() {
        let mut emu = Emulator::new(5, 20, 100);
        emu.feed(b"\x1b]2;a\x07b\x07");
        assert_eq!(emu.title(), "a");
        emu.feed(b"\x1b]2;x\x01y\x07");
        assert_eq!(emu.title(), "xy");
    }

    #[test]
    fn bell_is_counted() {
        let mut emu = Emulator::new(5, 20, 100);
        emu.feed(b"\x07");
        assert!(emu.take_bell());
        assert!(!emu.take_bell());
    }

    fn replies(emu: &mut Emulator, bytes: &[u8]) -> Vec<String> {
        emu.feed(bytes);
        emu.take_replies()
            .into_iter()
            .map(|r| String::from_utf8(r).unwrap())
            .collect()
    }

    #[test]
    fn queries_are_answered() {
        let mut emu = Emulator::new(5, 20, 100);
        assert_eq!(replies(&mut emu, b"ab\x1b[6n"), ["\x1b[1;3R"]);
        assert_eq!(replies(&mut emu, b"\x1b[c"), ["\x1b[?6c"]);
        assert_eq!(replies(&mut emu, b"\x1b[>c"), ["\x1b[>0;2600;1c"]);
        assert_eq!(replies(&mut emu, b"\x1b[5n"), ["\x1b[0n"]);
        assert!(emu.take_replies().is_empty());
    }

    #[test]
    fn colour_queries_are_answered() {
        let mut emu = Emulator::new(5, 20, 100);
        emu.set_query_colours((0xe0, 0xe1, 0xe2), (0x10, 0x20, 0x30));
        assert_eq!(replies(&mut emu, b"\x1b]11;?\x07"), ["\x1b]11;rgb:1010/2020/3030\x07"]);
        assert_eq!(replies(&mut emu, b"\x1b]10;?\x07"), ["\x1b]10;rgb:e0e0/e1e1/e2e2\x07"]);
        // The xterm palette, unless the program redefined the colour.
        assert_eq!(
            replies(&mut emu, b"\x1b]4;196;?\x07"),
            ["\x1b]4;196;rgb:ffff/0000/0000\x07"]
        );
        assert!(replies(&mut emu, b"\x1b]4;300;?\x07").is_empty());
        emu.feed(b"\x1b]4;196;rgb:01/02/03\x07");
        assert_eq!(
            replies(&mut emu, b"\x1b]4;196;?\x07"),
            ["\x1b]4;196;rgb:0101/0202/0303\x07"]
        );
    }

    #[test]
    fn size_queries_are_answered() {
        let mut emu = Emulator::new(5, 20, 100);
        assert_eq!(replies(&mut emu, b"\x1b[18t"), ["\x1b[8;5;20t"]);
        assert_eq!(replies(&mut emu, b"\x1b[14t"), ["\x1b[4;0;0t"]);
    }

    #[test]
    fn replies_keep_their_order() {
        let mut emu = Emulator::new(5, 20, 100);
        assert_eq!(
            replies(&mut emu, b"\x1b]11;?\x07\x1b[6n\x1b[14t\x1b[5n"),
            ["\x1b]11;rgb:0000/0000/0000\x07", "\x1b[1;1R", "\x1b[4;0;0t", "\x1b[0n"]
        );
    }

    #[test]
    fn an_unfinished_sync_update_is_flushed() {
        let mut emu = Emulator::new(5, 20, 100);
        emu.feed(b"\x1b[?2026hhidden");
        assert_eq!(emu.line_text(0), "");
        assert!(emu.sync_deadline().is_some());
        emu.flush_sync();
        assert_eq!(emu.line_text(0), "hidden");
        assert!(emu.sync_deadline().is_none());
    }

    #[test]
    fn a_finished_sync_update_needs_no_flush() {
        let mut emu = Emulator::new(5, 20, 100);
        emu.feed(b"\x1b[?2026hx\x1b[?2026l");
        assert_eq!(emu.line_text(0), "x");
        assert!(emu.sync_deadline().is_none());
    }

    #[test]
    fn a_flushed_sync_update_keeps_its_replies() {
        let mut emu = Emulator::new(5, 20, 100);
        emu.feed(b"\x1b[?2026hab\x1b[6n");
        assert!(emu.take_replies().is_empty());
        emu.flush_sync();
        assert_eq!(emu.take_replies(), [b"\x1b[1;3R".to_vec()]);
    }

    #[test]
    fn tiny_and_zero_sizes_are_raised_to_the_minimum() {
        let size = |emu: &Emulator| (emu.term.screen_lines(), emu.term.columns());
        let mut emu = Emulator::new(0, 0, 100);
        assert_eq!(size(&emu), (1, 2));
        emu.feed("漢x\r\nline two\r\n".as_bytes());
        emu.resize(5, 40);
        emu.feed(&[b'A'; 70]);
        for (rows, cols, want) in [
            (0, 0, (1, 2)),
            (1, 1, (1, 2)),
            (0, 40, (1, 40)),
            (5, 0, (5, 2)),
            (1, 2, (1, 2)),
        ] {
            emu.resize(rows, cols);
            assert_eq!(size(&emu), want, "after resize({rows}, {cols})");
            emu.feed("漢y\r\n".as_bytes());
        }
        emu.resize(5, 40);
        emu.feed(b"back");
        assert_eq!(size(&emu), (5, 40));
    }

    #[test]
    fn modes_follow_the_program() {
        let mut emu = Emulator::new(5, 20, 100);
        assert_eq!(emu.modes(), Modes::default());
        emu.feed(b"\x1b[?1h\x1b[?2004h\x1b[?1000h");
        let modes = emu.modes();
        assert!(modes.application_cursor && modes.bracketed_paste && modes.mouse);
        emu.feed(b"\x1b[?1l\x1b[?2004l\x1b[?1000l");
        assert_eq!(emu.modes(), Modes::default());
    }
}
