//! The terminal emulator of one pane, on `alacritty_terminal`.
//!
//! This is the only module that names `alacritty_terminal` types: the rest of stalldeck sees
//! plain bytes, strings and numbers, so the emulator can change again without touching it.

use crate::frame::{Attrs, Frame, Rgbish, RowBuilder, Underline};
use crate::marks::Spot;
use crate::notices::{Note, Notices};
use crate::osc::{Found, Scanner};
use crate::reported::{self, Records, Told};
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Direction, Line, Point};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::color::{COUNT as COLOUR_COUNT, Colors};
use alacritty_terminal::term::search::{RegexIter, RegexSearch};
use alacritty_terminal::term::{ClipboardType, Config, Osc52, Term, TermMode};
use alacritty_terminal::vte::ansi::cursor_icon::CursorIcon;
use alacritty_terminal::vte::ansi::{
    Attr, CharsetIndex, ClearMode, Color, CursorShape, CursorStyle, Handler, Hyperlink, KeyboardModes,
    KeyboardModesApplyBehavior, LineClearMode, Mode, ModifyOtherKeys, NamedColor, PrivateMode, Processor, Rgb,
    ScpCharPath, ScpUpdateMode, StandardCharset, TabulationClearMode,
};
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Smallest screen the emulator accepts. `alacritty_terminal` needs two columns, so that a
/// wide character always fits, and one line; a pane squeezed to nothing keeps this size
/// rather than reaching a grid that cannot hold the cursor.
const MIN_ROWS: u16 = 1;
const MIN_COLS: u16 = 2;

/// Zero-width characters kept on one cell. Enough for stacked accents and an emoji's
/// selectors and joiners; vt100 kept about as many.
pub(crate) const MAX_MARKS: usize = 8;

/// Characters kept of a window title. The program chooses how many it sends, and its title goes
/// to every client in the list of panes: one longer than a message of the protocol may be would
/// leave them all without that list. The border shows far fewer.
pub const TITLE_MAX: usize = 256;

/// Entries kept of a screen's stack of kitty keyboard flags, more than programs inside one another
/// push. A push onto a full one drops the oldest.
const KEY_STACK_MAX: usize = 16;

/// The longest text that is searched for, in bytes, and the most matches of it that are kept.
pub const SEARCH_MAX: usize = 1024;
const MATCHES_MAX: usize = 10_000;
/// The most of a selection that is copied, in bytes.
pub const PICK_MAX: usize = 1 << 20;

const DEFAULT_FG: Rgb = Rgb {
    r: 0xe6,
    g: 0xe6,
    b: 0xe6,
};
const DEFAULT_BG: Rgb = Rgb { r: 0, g: 0, b: 0 };

/// `NamedColor::Foreground` and `NamedColor::Background` as colour indices.
const FOREGROUND: usize = 256;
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

/// The stacks of kitty keyboard flags, the normal screen's and then the alternate one's.
///
/// `Term` has stacks of its own, which decide what is in effect and what a query is told, but it
/// cannot be left to fill them: a push onto a full one takes from the title stack instead, and
/// panics when that is empty, and `CSI = flags u` changes only what is in effect, which a query is
/// never told and the next switch of screen loses. So the stacks are kept here, and the one of the
/// screen on display is written into the `Term` after each change, without the flag that asks for
/// repeats and releases: no client sends them (see [`crate::keys`]).
#[derive(Default)]
struct KeyStacks([Vec<KeyboardModes>; 2]);

/// The `Term` as the parser drives it, with the few changes stalldeck makes to what alacritty
/// does. Every other call goes to the `Term` unchanged.
struct Host<'a>(&'a mut Term<Listener>, &'a mut KeyStacks);

impl Host<'_> {
    /// Whether the cell a zero-width character would join already holds [`MAX_MARKS`] of
    /// them. Alacritty keeps every one, so a stream of combining marks (a zalgo file in a
    /// shell) would grow one cell, and every frame built from it, without end.
    fn marks_full(&self) -> bool {
        let grid = self.0.grid();
        let cursor = &grid.cursor;
        // The cell `Term::input` picks: the one before the cursor, or the first half of a wide
        // character.
        let mut x = cursor.point.column.0;
        if !cursor.input_needs_wrap {
            x = x.saturating_sub(1);
        }
        let row = &grid[cursor.point.line];
        if row[Column(x)].flags.contains(Flags::WIDE_CHAR_SPACER) {
            x = x.saturating_sub(1);
        }
        row[Column(x)].zerowidth().map_or(0, <[char]>::len) >= MAX_MARKS
    }

    /// Changes the keyboard stack of the screen on display, and makes the `Term`'s the same.
    fn change_keyboard(&mut self, change: impl FnOnce(&mut Vec<KeyboardModes>)) {
        let alt = self.0.mode().contains(TermMode::ALT_SCREEN);
        let stack = &mut self.1.0[usize::from(alt)];
        change(stack);
        stack.drain(..stack.len().saturating_sub(KEY_STACK_MAX));
        Handler::pop_keyboard_modes(&mut *self.0, u16::MAX);
        for &flags in stack.iter() {
            Handler::push_keyboard_mode(&mut *self.0, flags - KeyboardModes::REPORT_EVENT_TYPES);
        }
    }

    /// `U+FE0F` asks for the emoji form of the character before it, which is two cells wide
    /// for a base such as `⚠` or `❤`. Alacritty leaves that cell narrow; the agents' own width
    /// tables (Ink's `string-width`, ratatui's `unicode-width`) and the outer terminal count
    /// it as two, so everything the program writes after it on the row would land one column
    /// off. As vt100 did, the cell becomes wide and the cursor moves past its right half.
    fn widen_for_emoji(&mut self) {
        let columns = self.0.columns();
        let grid = self.0.grid_mut();
        let cursor = &grid.cursor;
        // With the cursor parked after the last column the emoji has no room: it stays narrow,
        // as it was written. Programs that count widths wrap before that column anyway.
        if cursor.input_needs_wrap || cursor.point.column.0 == 0 {
            return;
        }
        let (line, x) = (cursor.point.line, cursor.point.column.0);
        let base = &grid[line][Column(x - 1)];
        let narrow = !base
            .flags
            .intersects(Flags::WIDE_CHAR | Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER);
        let mut text = String::from(base.c);
        text.extend(base.zerowidth().unwrap_or(&[]));
        if !narrow || text.width() < 2 {
            return;
        }
        let (fg, bg) = (base.fg, base.bg);
        // The right half lands on a wide character: its other half is left blank.
        if grid[line][Column(x)].flags.contains(Flags::WIDE_CHAR) && x + 1 < columns {
            grid[line][Column(x + 1)] = Cell::default();
        }
        grid[line][Column(x - 1)].flags.insert(Flags::WIDE_CHAR);
        let spacer = &mut grid[line][Column(x)];
        *spacer = Cell::default();
        spacer.fg = fg;
        spacer.bg = bg;
        spacer.flags = Flags::WIDE_CHAR_SPACER;
        if x + 1 < columns {
            grid.cursor.point.column = Column(x + 1);
        } else {
            grid.cursor.input_needs_wrap = true;
        }
    }
}

/// Hands a call on to the `Term` unchanged. `alacritty_terminal` is pinned to one version, so
/// the list matches its `Handler` exactly; a method missing here would silently do nothing.
macro_rules! pass {
    ($($name:ident($($arg:ident: $ty:ty),*);)*) => {
        $(fn $name(&mut self, $($arg: $ty),*) {
            Handler::$name(&mut *self.0, $($arg),*)
        })*
    };
}

impl Handler for Host<'_> {
    fn input(&mut self, c: char) {
        if !c.is_ascii() && c.width() == Some(0) && self.marks_full() {
            return;
        }
        Handler::input(&mut *self.0, c);
        if c == '\u{fe0f}' {
            self.widen_for_emoji();
        }
    }

    /// Modes 47 and 1047 are the alternate screen without the cursor save of 1049, which is
    /// all alacritty knows. Terminfo programs use 1049, but a program that writes 47 itself
    /// would otherwise draw over the shell's screen and leave its text there.
    fn set_private_mode(&mut self, mode: PrivateMode) {
        match mode {
            PrivateMode::Unknown(47 | 1047) => {
                if !self.0.mode().contains(TermMode::ALT_SCREEN) {
                    self.0.swap_alt();
                }
            }
            mode => Handler::set_private_mode(&mut *self.0, mode),
        }
    }

    fn unset_private_mode(&mut self, mode: PrivateMode) {
        match mode {
            PrivateMode::Unknown(47 | 1047) => {
                if self.0.mode().contains(TermMode::ALT_SCREEN) {
                    self.0.swap_alt();
                }
            }
            mode => Handler::unset_private_mode(&mut *self.0, mode),
        }
    }

    fn push_keyboard_mode(&mut self, mode: KeyboardModes) {
        self.change_keyboard(|stack| stack.push(mode));
    }

    fn pop_keyboard_modes(&mut self, to_pop: u16) {
        self.change_keyboard(|stack| stack.truncate(stack.len().saturating_sub(to_pop.into())));
    }

    /// A set changes the entry on top, and makes one where there is none.
    fn set_keyboard_mode(&mut self, mode: KeyboardModes, apply: KeyboardModesApplyBehavior) {
        self.change_keyboard(|stack| {
            let top = stack.pop().unwrap_or(KeyboardModes::NO_MODE);
            stack.push(match apply {
                KeyboardModesApplyBehavior::Replace => mode,
                KeyboardModesApplyBehavior::Union => top.union(mode),
                KeyboardModesApplyBehavior::Difference => top.difference(mode),
            });
        });
    }

    fn reset_state(&mut self) {
        *self.1 = KeyStacks::default();
        Handler::reset_state(&mut *self.0);
    }

    pass! {
        set_title(a0: Option<String>);
        set_cursor_style(a0: Option<CursorStyle>);
        set_cursor_shape(a0: CursorShape);
        goto(a0: i32, a1: usize);
        goto_line(a0: i32);
        goto_col(a0: usize);
        insert_blank(a0: usize);
        move_up(a0: usize);
        move_down(a0: usize);
        identify_terminal(a0: Option<char>);
        device_status(a0: usize);
        move_forward(a0: usize);
        move_backward(a0: usize);
        move_down_and_cr(a0: usize);
        move_up_and_cr(a0: usize);
        put_tab(a0: u16);
        backspace();
        carriage_return();
        linefeed();
        bell();
        substitute();
        newline();
        set_horizontal_tabstop();
        scroll_up(a0: usize);
        scroll_down(a0: usize);
        insert_blank_lines(a0: usize);
        delete_lines(a0: usize);
        erase_chars(a0: usize);
        delete_chars(a0: usize);
        move_backward_tabs(a0: u16);
        move_forward_tabs(a0: u16);
        save_cursor_position();
        restore_cursor_position();
        clear_line(a0: LineClearMode);
        clear_screen(a0: ClearMode);
        clear_tabs(a0: TabulationClearMode);
        set_tabs(a0: u16);
        reverse_index();
        terminal_attribute(a0: Attr);
        set_mode(a0: Mode);
        unset_mode(a0: Mode);
        report_mode(a0: Mode);
        report_private_mode(a0: PrivateMode);
        set_scrolling_region(a0: usize, a1: Option<usize>);
        set_keypad_application_mode();
        unset_keypad_application_mode();
        set_active_charset(a0: CharsetIndex);
        configure_charset(a0: CharsetIndex, a1: StandardCharset);
        set_color(a0: usize, a1: Rgb);
        dynamic_color_sequence(a0: String, a1: usize, a2: &str);
        reset_color(a0: usize);
        clipboard_store(a0: u8, a1: &[u8]);
        clipboard_load(a0: u8, a1: &str);
        decaln();
        push_title();
        pop_title();
        text_area_size_pixels();
        text_area_size_chars();
        set_hyperlink(a0: Option<Hyperlink>);
        set_mouse_cursor_icon(a0: CursorIcon);
        report_keyboard_mode();
        set_modify_other_keys(a0: ModifyOtherKeys);
        report_modify_other_keys();
        set_scp(a0: ScpCharPath, a1: ScpUpdateMode);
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
    /// Mouse reports are wanted as numbers in text (mode 1006), or with characters for numbers (1005).
    pub mouse_sgr: bool,
    pub mouse_utf8: bool,
    /// The alternate screen is up and the wheel is to come as arrow keys (mode 1007, on unless turned off).
    pub alternate_scroll: bool,
    /// The kitty keyboard flags in effect (bit 1 disambiguate … bit 16 associated text).
    pub kitty_flags: u8,
    /// The alternate screen is up.
    pub alternate_screen: bool,
}

/// How much of what a program has said waits to be taken: changes of state, then notifications.
const TOLD_MAX: usize = 16;
const NOTES_MAX: usize = 8;
/// The most text a program can ask to have put on the clipboard at once, in bytes (spec §3.3).
pub const COPY_MAX: usize = 64 * 1024;

/// What a program has said through its output since it was last taken, beside what it draws (spec §3.4).
#[derive(Debug, Default, PartialEq)]
pub struct News {
    /// Each change of what it says it does, the oldest first; `None` once it says nothing.
    pub told: VecDeque<Option<Told>>,
    /// The notifications it asked for.
    pub notes: VecDeque<Note>,
    /// What it asked to have put on the clipboard: the first of the requests that have not been taken.
    pub copy: Option<String>,
    /// How many requests for the clipboard were too large or one too many.
    pub copies_dropped: u32,
}

impl News {
    pub fn is_empty(&self) -> bool {
        self.told.is_empty() && self.notes.is_empty() && self.copy.is_none() && self.copies_dropped == 0
    }

    /// Adds what came after. Of too many changes of state the oldest go, of too many notifications the newest.
    pub fn add(&mut self, later: News) {
        self.told.extend(later.told);
        while self.told.len() > TOLD_MAX {
            self.told.pop_front();
        }
        self.notes.extend(later.notes);
        self.notes.truncate(NOTES_MAX);
        self.copies_dropped = self.copies_dropped.saturating_add(later.copies_dropped);
        if let Some(text) = later.copy {
            self.copy_of(text);
        }
    }
}

impl News {
    /// Takes a request to set the clipboard to `text`. The first one is kept until it is taken.
    fn copy_of(&mut self, text: String) {
        if text.len() > COPY_MAX || self.copy.is_some() {
            self.copies_dropped = self.copies_dropped.saturating_add(1);
        } else if !text.is_empty() {
            self.copy = Some(text);
        }
    }
}

/// A screen and its parser. What the program asks of the host while it is fed (replies,
/// title, bell) is kept here until the host takes it.
pub struct Emulator {
    term: Term<Listener>,
    keyboard: KeyStacks,
    proc: Processor,
    events: Receiver<Event>,
    replies: Vec<Vec<u8>>,
    title: String,
    bell: bool,
    /// Foreground and background reported to `OSC 10/11` queries.
    query_colours: (Rgb, Rgb),
    /// Rows that went from the screen into the history so far; see [`Emulator::pushed`].
    pushed: u64,
    /// Lines of history kept at most.
    history_limit: usize,
    /// See [`Emulator::revision`].
    revision: u64,
    /// What the parser drops and stalldeck acts on, read beside it.
    scanner: Scanner,
    records: Records,
    notices: Notices,
    /// What the records last amounted to.
    told: Option<Told>,
    news: News,
}

impl Emulator {
    /// A blank screen of `rows` × `cols` that keeps `history` lines of scrollback.
    pub fn new(rows: u16, cols: u16, history: usize) -> Emulator {
        let (tx, events) = channel();
        let config = Config {
            scrolling_history: history,
            // `keys` honours every flag that `KeyStacks` lets through.
            kitty_keyboard: true,
            osc52: Osc52::OnlyCopy,
            ..Config::default()
        };
        Emulator {
            term: Term::new(config, &Size::new(rows, cols), Listener(tx)),
            keyboard: KeyStacks::default(),
            proc: Processor::new(),
            events,
            replies: Vec::new(),
            title: String::new(),
            bell: false,
            query_colours: (DEFAULT_FG, DEFAULT_BG),
            pushed: 0,
            history_limit: history,
            revision: 0,
            scanner: Scanner::default(),
            records: Records::default(),
            notices: Notices::default(),
            told: None,
            news: News::default(),
        }
    }

    /// Parses output of the program; replies, title, bell and news are queued for the host.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.count_pushed(|e| {
            let mut rest = bytes;
            while !rest.is_empty() {
                // The parser is given no more than up to what is found, so that the answer to it follows the
                // parser's own to what came before.
                let skipped = e.scanner.skipping();
                let (read, found) = e.scanner.step(rest);
                if !skipped {
                    e.advance(&rest[..read]);
                }
                rest = &rest[read..];
                if let Some(found) = found {
                    e.found(found);
                }
            }
        });
        self.drain_events();
    }

    fn advance(&mut self, bytes: &[u8]) {
        self.proc.advance(&mut Host(&mut self.term, &mut self.keyboard), bytes);
    }

    fn found(&mut self, found: Found) {
        match found {
            Found::Reset => self.records.clear(),
            // The parser keeps all of a string until it ends, which this one may never do: it is ended here.
            // `CAN` has the parser act on what it has, and the `!` sees to it that nothing comes of that: no
            // base64 ends so.
            Found::Overlong { clipboard } => {
                self.advance(b"!\x18");
                if clipboard {
                    self.news.add(News {
                        copies_dropped: 1,
                        ..News::default()
                    });
                }
            }
            Found::Resume { escape } => {
                if escape {
                    self.advance(b"\x1b");
                }
            }
            Found::Osc { code: 7501, body, bel } if reported::is_query(&body) => {
                self.drain_events();
                let end = if bel { "\x07" } else { "\x1b\\" };
                self.replies.push(format!("{}{end}", reported::ANSWER).into_bytes());
            }
            Found::Osc { code: 7501, body, .. } => self.records.report(&body),
            // Of the marks a shell puts around its prompt and commands, `A` is where a prompt begins and `C` where a
            // command does.
            Found::Osc { code: 133, body, .. } => match body.split(|&b| b == b';').next() {
                Some(b"A") => self.records.at_prompt(),
                Some(b"C") => self.records.forget_ended(),
                _ => {}
            },
            Found::Osc { code, body, .. } => {
                if let Some(note) = self.notices.take(code, &body) {
                    self.news.add(News {
                        notes: VecDeque::from([note]),
                        ..News::default()
                    });
                }
            }
        }
        self.tell();
    }

    /// Takes what was done or had failed out of what the program says: it has been seen.
    pub fn forget_ended(&mut self) {
        self.records.forget_ended();
        self.tell();
    }

    /// Makes news of what the records amount to, when that has changed.
    fn tell(&mut self) {
        let told = self.records.told();
        if told != self.told {
            self.told.clone_from(&told);
            self.news.add(News {
                told: VecDeque::from([told]),
                ..News::default()
            });
        }
    }

    /// Rows that have scrolled from the screen into the history since the emulator started.
    /// A view scrolled back by a fixed number of rows would slide as the program prints; a host
    /// adds the rows pushed since its last look to keep the same text in view, as vt100 did.
    /// Rows pushed through a full history count too, though the history size stays the same.
    /// Each parse counts at most the history size, which is as far as an offset can go.
    pub fn pushed(&self) -> u64 {
        self.pushed
    }

    /// Another number whenever the text may have changed: after each parse and each resize.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Runs `parse` and adds the rows it pushed into the history to [`Emulator::pushed`].
    ///
    /// While the history is not full, its growth is the count. Once it is, the grid's display
    /// offset, which stalldeck does not otherwise use (frames read history rows by index), does
    /// the counting: like any terminal's scrolled-back view, alacritty moves it up by every row
    /// pushed while it is not zero. It is parked at 1 for the parse and back at 0 after it.
    /// Alacritty also moves it for a scroll region that does not start at the top, which pushes
    /// nothing; with a full history such a scroll is counted as well, as alacritty's own view
    /// would move.
    fn count_pushed(&mut self, parse: impl FnOnce(&mut Emulator)) {
        self.revision += 1;
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        let grid = self.term.grid_mut();
        let before = grid.history_size();
        grid.scroll_display(Scroll::Bottom);
        grid.scroll_display(Scroll::Delta(1));
        let parked = grid.display_offset();
        parse(self);
        let switched = self.term.mode().contains(TermMode::ALT_SCREEN) != alt;
        let grid = self.term.grid_mut();
        let rows = if switched {
            // The grid read now is not the one parked; the other one is reset after the parse
            // that switches back.
            0
        } else if parked == 0 || grid.history_size() < self.history_limit {
            grid.history_size().saturating_sub(before)
        } else {
            grid.display_offset().saturating_sub(parked)
        };
        grid.scroll_display(Scroll::Bottom);
        self.pushed += rows as u64;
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
        self.count_pushed(|e| e.proc.stop_sync(&mut Host(&mut e.term, &mut e.keyboard)));
        self.drain_events();
    }

    fn drain_events(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Title(title) => {
                    self.title = title.chars().filter(|c| !c.is_control()).take(TITLE_MAX).collect();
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
                // Only the clipboard, not the selection that some terminals have besides (spec §3.3).
                Event::ClipboardStore(ClipboardType::Clipboard, text) => self.news.copy_of(text),
                // Never answered, and what only matters to a windowed terminal or to alacritty's own event
                // loop, which stalldeck does not use.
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
    /// that read on the screen it is drawn on. Without it, as in every pane, a dark default: no
    /// client tells the daemon what its terminal has (see [`crate::proto::TermCaps`]).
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

    /// What the program has said of itself since the last call.
    pub fn take_news(&mut self) -> News {
        std::mem::take(&mut self.news)
    }

    /// Bytes to write back to the program, in the order its queries came.
    pub fn take_replies(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.replies)
    }

    /// Whether the bell rang since the last call.
    pub fn take_bell(&mut self) -> bool {
        std::mem::take(&mut self.bell)
    }

    /// The window title the program set, without control characters and cut to [`TITLE_MAX`].
    pub fn title(&self) -> &str {
        &self.title
    }

    /// Re-wraps the normal screen to the new width. Sizes below one line and two columns are
    /// raised to that.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        self.revision += 1;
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
            mouse_sgr: mode.contains(TermMode::SGR_MOUSE),
            mouse_utf8: mode.contains(TermMode::UTF8_MOUSE),
            alternate_scroll: mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL),
            alternate_screen: mode.contains(TermMode::ALT_SCREEN),
            kitty_flags: ((mode & TermMode::KITTY_KEYBOARD_PROTOCOL).bits()
                >> TermMode::DISAMBIGUATE_ESC_CODES.bits().trailing_zeros()) as u8,
        }
    }

    /// The screen as it shows `offset` lines up into the history, which is clamped to the
    /// history there is. The grid read is the one on display, so a program on the alternate
    /// screen gets that screen, which has no history. The cursor is reported only on the live
    /// screen and when the program shows it.
    pub fn frame(&self, offset: usize) -> Frame {
        let grid = self.term.grid();
        let offset = offset.min(grid.history_size());
        let (rows, cols) = (grid.screen_lines(), grid.columns());
        let colours = self.term.colors();
        let lines = (0..rows)
            .map(|y| {
                let line = &grid[Line(y as i32 - offset as i32)];
                let mut row = RowBuilder::new();
                let mut x = 0;
                while x < cols {
                    let cell = &line[Column(x)];
                    let (fg, bg, attrs) = (
                        colour(colours, cell.fg),
                        colour(colours, cell.bg),
                        cell_attrs(cell.flags),
                    );
                    let marks = cell.zerowidth().unwrap_or(&[]);
                    let wide = cell.flags.contains(Flags::WIDE_CHAR)
                        && x + 1 < cols
                        && line[Column(x + 1)].flags.contains(Flags::WIDE_CHAR_SPACER);
                    if wide {
                        row.push(printable(cell), marks, true, fg, bg, attrs);
                        x += 2;
                    } else if cell
                        .flags
                        .intersects(Flags::WIDE_CHAR | Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                    {
                        // The blank left where a wide character did not fit, or half of one
                        // that lost its other half: one empty cell, so the columns still add up.
                        row.push(' ', &[], false, fg, bg, attrs);
                        x += 1;
                    } else {
                        row.push(printable(cell), marks, false, fg, bg, attrs);
                        x += 1;
                    }
                }
                row.finish(cols as u16)
            })
            .collect();
        let point = grid.cursor.point;
        let cursor = (offset == 0 && self.term.mode().contains(TermMode::SHOW_CURSOR))
            .then(|| (point.line.0.max(0) as u16, point.column.0.min(cols - 1) as u16));
        Frame {
            rows: rows as u16,
            cols: cols as u16,
            lines,
            cursor,
        }
    }

    /// The size of the screen on display, and whether it is the alternate one: what a mark in its text
    /// holds for.
    pub fn shape(&self) -> (usize, usize, bool) {
        let grid = self.term.grid();
        let alt = self.term.mode().contains(TermMode::ALT_SCREEN);
        (grid.screen_lines(), grid.columns(), alt)
    }

    /// Where `text` stands in the history and on the screen, the oldest first: its first and its last cell.
    /// It is looked for as it is written, also across a wrapped line, and without regard to case unless it
    /// has a capital. Of very many the newest are kept.
    pub fn find(&self, text: &str) -> Vec<(Spot, Spot)> {
        if text.is_empty() || text.len() > SEARCH_MAX {
            return Vec::new();
        }
        let mut literal = String::new();
        for c in text.chars() {
            if "\\.+*?()|[]{}^$#&-~".contains(c) {
                literal.push('\\');
            }
            literal.push(c);
        }
        let Ok(mut regex) = RegexSearch::new(&literal) else {
            return Vec::new();
        };
        let grid = self.term.grid();
        let first = Point::new(Line(-(grid.history_size() as i32)), Column(0));
        let last = Point::new(Line(grid.screen_lines() as i32 - 1), Column(grid.columns() - 1));
        let spot = |point: Point| Spot {
            line: self.pushed as i64 + i64::from(point.line.0),
            col: point.column.0 as u16,
        };
        let mut found = VecDeque::new();
        for one in RegexIter::new(first, last, Direction::Right, &self.term, &mut regex) {
            if found.len() == MATCHES_MAX {
                found.pop_front();
            }
            found.push_back((spot(*one.start()), spot(*one.end())));
        }
        found.into()
    }

    /// The numbers of the oldest line of the history and of the bottom line of the screen (see [`Spot`]).
    pub fn lines(&self) -> (i64, i64) {
        let pushed = self.pushed as i64;
        let grid = self.term.grid();
        (
            pushed - grid.history_size() as i64,
            pushed + grid.screen_lines() as i64 - 1,
        )
    }

    /// Where the program's cursor is, shown or not.
    pub fn cursor_spot(&self) -> Spot {
        let point = self.term.grid().cursor.point;
        Spot {
            line: self.pushed as i64 + i64::from(point.line.0),
            col: point.column.0 as u16,
        }
    }

    /// The character of a cell, and whether the cell is the second half of a wide one, which has the character
    /// of the first. A blank where there is no such cell.
    pub fn cell(&self, at: Spot) -> (char, bool) {
        let Some(point) = self.point(at) else {
            return (' ', false);
        };
        let grid = self.term.grid();
        let cell = &grid[point.line][point.column];
        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) && point.column.0 > 0 {
            return (grid[point.line][point.column - 1].c, true);
        }
        (cell.c, false)
    }

    /// Whether `line` goes on in the next one.
    pub fn wraps(&self, line: i64) -> bool {
        let last = Spot {
            line,
            col: self.term.grid().columns().saturating_sub(1) as u16,
        };
        let flags = |point: Point| self.term.grid()[point.line][point.column].flags;
        self.point(last)
            .is_some_and(|point| flags(point).contains(Flags::WRAPLINE))
    }

    /// The text from `from` to `to`, both included: a wrapped line is one line, blanks at the end of a line
    /// are left out, and no control character but tab and line feed is in it. Cut to [`PICK_MAX`] bytes, and
    /// without the lines at its start that have left a full history, both of which the second value tells.
    /// Empty when nothing of the range is there any more.
    pub fn text(&self, from: Spot, to: Spot) -> (String, bool) {
        // Every line printed drops the oldest, while a selection from there waits to be copied.
        let oldest = self.lines().0;
        let lost = from.line < oldest && to.line >= oldest;
        let from = if lost { Spot { line: oldest, col: 0 } } else { from };
        let (Some(from), Some(to)) = (self.point(from), self.point(to)) else {
            return (String::new(), false);
        };
        let mut text = self.term.bounds_to_string(from, self.text_end(to));
        text.retain(|c| !c.is_control() || c == '\n' || c == '\t');
        let long = text.len() > PICK_MAX;
        if long {
            text.truncate((0..=PICK_MAX).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0));
        }
        (text, lost || long)
    }

    /// Where the text of a range that ends at `to` ends. A wide character that did not fit at the end of a row
    /// leaves a blank there: a range that ends on it takes the character from the next row, or ends before the
    /// blank when it is there no more. alacritty 0.26 would instead add the first character of the row above,
    /// which the oldest line does not have.
    fn text_end(&self, to: Point) -> Point {
        let grid = self.term.grid();
        if !grid[to.line][to.column].flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
            return to;
        }
        let next: Point = Point::new(to.line + 1, Column(0));
        if next.line.0 < grid.screen_lines() as i32 && grid[next.line][next.column].flags.contains(Flags::WIDE_CHAR) {
            next
        } else {
            Point::new(to.line, to.column - 1)
        }
    }

    /// The cell of the grid that `at` names, when it is still there.
    fn point(&self, at: Spot) -> Option<Point> {
        let (first, last) = self.lines();
        let line = at.line.checked_sub(self.pushed as i64)?;
        let col = usize::from(at.col).min(self.term.grid().columns().saturating_sub(1));
        (first..=last)
            .contains(&at.line)
            .then(|| Point::new(Line(line as i32), Column(col)))
    }

    /// The text of the last `history_rows` rows of history and the screen, for a scan. Rows
    /// are joined where the program's line wrapped and split where it ended in a newline;
    /// wide-character spacers are skipped, control characters become spaces, and trailing
    /// blanks are trimmed.
    pub fn scan_text(&self, history_rows: usize) -> String {
        let grid = self.term.grid();
        let first = -(history_rows.min(grid.history_size()) as i32);
        let (rows, cols) = (grid.screen_lines() as i32, grid.columns());
        let mut text = String::new();
        for y in first..rows {
            let line = &grid[Line(y)];
            let mut row = String::new();
            for x in 0..cols {
                let cell = &line[Column(x)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                row.push(printable(cell));
                for mark in cell.zerowidth().unwrap_or(&[]) {
                    row.push(if mark.is_control() { ' ' } else { *mark });
                }
            }
            if cols > 0 && line[Column(cols - 1)].flags.contains(Flags::WRAPLINE) {
                text.push_str(&row);
            } else {
                text.push_str(row.trim_end());
                text.push('\n');
            }
        }
        text.truncate(text.trim_end().len());
        text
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

/// The character a cell shows. Tabs leave `\t` in the cells they cross and a cell may hold
/// NUL; neither may reach the drawing side, where a control character breaks the screen.
fn printable(cell: &Cell) -> char {
    if cell.c.is_control() { ' ' } else { cell.c }
}

fn cell_attrs(flags: Flags) -> Attrs {
    // SGR 4:x replaces the underline style, so at most one of these is set.
    let underline = if flags.contains(Flags::UNDERCURL) {
        Underline::Curly
    } else if flags.contains(Flags::DOTTED_UNDERLINE) {
        Underline::Dotted
    } else if flags.contains(Flags::DASHED_UNDERLINE) {
        Underline::Dashed
    } else if flags.contains(Flags::DOUBLE_UNDERLINE) {
        Underline::Double
    } else if flags.contains(Flags::UNDERLINE) {
        Underline::Single
    } else {
        Underline::None
    };
    Attrs {
        bold: flags.contains(Flags::BOLD),
        dim: flags.contains(Flags::DIM),
        italic: flags.contains(Flags::ITALIC),
        underline,
        strikeout: flags.contains(Flags::STRIKEOUT),
        inverse: flags.contains(Flags::INVERSE),
        hidden: flags.contains(Flags::HIDDEN),
    }
}

/// A cell colour as the frame carries it. A colour the program redefined (`OSC 4`, `10`, `11`)
/// becomes that RGB; otherwise palette colours stay indices, so the outer terminal draws them
/// with its own palette, and the default colours stay `Default`.
fn colour(colours: &Colors, colour: Color) -> Rgbish {
    let redefined = |i: usize| {
        colours[i]
            .filter(|_| i < COLOUR_COUNT)
            .map(|c| Rgbish::Rgb(c.r, c.g, c.b))
    };
    match colour {
        Color::Spec(c) => Rgbish::Rgb(c.r, c.g, c.b),
        Color::Indexed(i) => redefined(i as usize).unwrap_or(Rgbish::Indexed(i)),
        Color::Named(name) => redefined(name as usize).unwrap_or_else(|| {
            // Alacritty's renderer derives the dim and bright variants itself; as cell colours
            // they fall back to the palette entry or default they are a variant of. The cursor
            // colour on a cell is the foreground.
            use NamedColor::*;
            let base = match name {
                DimBlack | DimRed | DimGreen | DimYellow | DimBlue | DimMagenta | DimCyan | DimWhite => {
                    Some(name as usize - DimBlack as usize)
                }
                Background => return Rgbish::Default,
                Foreground | BrightForeground | DimForeground | Cursor => None,
                _ => Some(name as usize),
            };
            match base {
                Some(i) => redefined(i).unwrap_or(Rgbish::Indexed(i as u8)),
                None => redefined(FOREGROUND).unwrap_or(Rgbish::Default),
            }
        }),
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
        // C0 controls never reach the title (the parser drops them inside an OSC string), but
        // a C1 control such as U+009B, an 8-bit CSI, does.
        emu.feed("\x1b]2;x\u{9b}31my\x07".as_bytes());
        assert_eq!(emu.title(), "x31my");
    }

    #[test]
    fn a_long_title_is_cut() {
        let mut emu = Emulator::new(5, 20, 100);
        let long = "é".repeat(TITLE_MAX + 1);
        emu.feed(format!("\x1b]2;{long}\x07").as_bytes());
        assert_eq!(emu.title(), "é".repeat(TITLE_MAX));
    }

    #[test]
    fn marks_on_a_cell_are_bounded() {
        let mut emu = Emulator::new(2, 10, 100);
        let accents = "\u{301}".repeat(10_000);
        emu.feed(format!("a{accents}b漢{accents}c").as_bytes());
        let marks = |x: usize| emu.term.grid()[Line(0)][Column(x)].zerowidth().map_or(0, <[char]>::len);
        assert_eq!((marks(0), marks(1), marks(2)), (MAX_MARKS, 0, MAX_MARKS));
        assert_eq!(emu.line_text(0), "ab漢c");
        let frame = emu.frame(0);
        assert_eq!(frame.lines[0].runs[0].text.chars().count(), 1 + MAX_MARKS);
    }

    #[test]
    fn the_older_alternate_screen_modes_switch_screens() {
        for mode in ["47", "1047"] {
            let mut emu = Emulator::new(3, 10, 100);
            emu.feed(format!("abc\x1b[?{mode}h\x1b[2J\x1b[HALT").as_bytes());
            assert_eq!(emu.line_text(0), "ALT", "mode {mode}");
            emu.feed(format!("\x1b[?{mode}l").as_bytes());
            assert_eq!(emu.line_text(0), "abc", "mode {mode}");
        }
    }

    #[test]
    fn rows_pushed_into_history_are_counted() {
        let mut emu = Emulator::new(5, 20, 10);
        emu.feed(b"1\r\n2\r\n3\r\n4\r\n5\r\n6");
        assert_eq!((emu.history(), emu.pushed()), (1, 1));
        emu.feed(&b"x\r\n".repeat(9));
        assert_eq!((emu.history(), emu.pushed()), (10, 10));
        // A full history still counts what scrolls through it.
        emu.feed(b"a\r\nb\r\nc\r\n");
        assert_eq!((emu.history(), emu.pushed()), (10, 13));
        // The alternate screen has no history, and switching to it pushes nothing.
        emu.feed(b"\x1b[?1049h");
        emu.feed(&b"y\r\n".repeat(8));
        emu.feed(b"\x1b[?1049l");
        assert_eq!((emu.history(), emu.pushed()), (10, 13));
        emu.feed(b"\r\n");
        assert_eq!(emu.pushed(), 14);
        // Nor does a scroll region below the top line, while the history has room.
        let mut emu2 = Emulator::new(5, 20, 100);
        emu2.feed(b"1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n");
        emu2.feed(b"\x1b[2;5r\x1b[5;1H\n\n\n");
        assert_eq!((emu2.history(), emu2.pushed()), (2, 2));
        // Clearing the history pushes nothing either.
        emu.feed(b"\x1b[3J");
        assert_eq!((emu.history(), emu.pushed()), (0, 14));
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
        // A colour reply after another reply stays behind it.
        assert_eq!(
            replies(&mut emu, b"\x1b[6n\x1b]11;?\x07"),
            ["\x1b[1;1R", "\x1b]11;rgb:0000/0000/0000\x07"]
        );
    }

    #[test]
    fn kitty_query_is_answered() {
        let mut emu = Emulator::new(5, 20, 100);
        assert_eq!(replies(&mut emu, b"\x1b[?u"), ["\x1b[?0u"]);
        assert_eq!(replies(&mut emu, b"\x1b[>1u\x1b[?u"), ["\x1b[?1u"]);
        assert_eq!(emu.modes().kitty_flags, 1);
    }

    /// The four that `keys` honours are granted. Repeats and releases (2) are not, as no client sends them,
    /// so a program that reads the answer does not wait for one.
    #[test]
    fn only_the_kitty_flags_that_are_honoured_are_granted() {
        for (asked, granted) in [(1, 1), (2, 0), (4, 4), (7, 5), (8, 8), (16, 16), (31, 29), (32, 0)] {
            let mut emu = Emulator::new(5, 20, 100);
            let reply = replies(&mut emu, format!("\x1b[>{asked}u\x1b[?u").as_bytes());
            assert_eq!(reply, [format!("\x1b[?{granted}u")], "asked {asked}");
            assert_eq!(emu.modes().kitty_flags, granted, "asked {asked}");
        }
    }

    /// Feeds `bytes` and returns the kitty flags in effect, which the query has to agree with.
    fn flags_after(emu: &mut Emulator, bytes: &str) -> u8 {
        emu.feed(bytes.as_bytes());
        let flags = emu.modes().kitty_flags;
        assert_eq!(replies(emu, b"\x1b[?u"), [format!("\x1b[?{flags}u")], "after {bytes:?}");
        flags
    }

    #[test]
    fn kitty_flags_are_pushed_popped_and_set() {
        let mut emu = Emulator::new(5, 20, 100);
        assert_eq!(flags_after(&mut emu, "\x1b[>1u"), 1);
        assert_eq!(flags_after(&mut emu, "\x1b[>13u"), 13);
        assert_eq!(flags_after(&mut emu, "\x1b[<u"), 1);
        // A set changes the entry on top: all bits, then these on, then these off.
        assert_eq!(flags_after(&mut emu, "\x1b[=12u"), 12);
        assert_eq!(flags_after(&mut emu, "\x1b[=16;2u"), 28);
        assert_eq!(flags_after(&mut emu, "\x1b[=4;3u"), 24);
        assert_eq!(flags_after(&mut emu, "\x1b[<u"), 0);
        // With nothing pushed it makes an entry, which a pop takes away again.
        assert_eq!(flags_after(&mut emu, "\x1b[=5u"), 5);
        assert_eq!(flags_after(&mut emu, "\x1b[>8u"), 8);
        assert_eq!(flags_after(&mut emu, "\x1b[<u"), 5);
        assert_eq!(flags_after(&mut emu, "\x1b[<u"), 0);
        // A push without flags pushes none, and a pop of more than there is empties the stack.
        assert_eq!(flags_after(&mut emu, "\x1b[>1u\x1b[>u"), 0);
        assert_eq!(flags_after(&mut emu, "\x1b[<u"), 1);
        assert_eq!(flags_after(&mut emu, "\x1b[>8u\x1b[<9u"), 0);
        assert_eq!(flags_after(&mut emu, "\x1b[<u"), 0);
    }

    #[test]
    fn each_screen_has_its_own_kitty_flags() {
        for (enter, leave) in [("\x1b[?1049h", "\x1b[?1049l"), ("\x1b[?47h", "\x1b[?47l")] {
            let mut emu = Emulator::new(5, 20, 100);
            assert_eq!(flags_after(&mut emu, "\x1b[>1u"), 1);
            assert_eq!(flags_after(&mut emu, enter), 0, "{enter:?}");
            assert_eq!(flags_after(&mut emu, "\x1b[>8u\x1b[>4u"), 4);
            assert_eq!(flags_after(&mut emu, leave), 1, "{leave:?}");
            // Nothing that was pushed on the other screen is under a push and a pop here.
            assert_eq!(flags_after(&mut emu, "\x1b[>5u\x1b[<u"), 1);
            assert_eq!(flags_after(&mut emu, enter), 4, "{enter:?}");
            assert_eq!(flags_after(&mut emu, "\x1b[<u"), 8);
            assert_eq!(flags_after(&mut emu, leave), 1, "{leave:?}");
            // What was set, not pushed, stays with its screen too.
            assert_eq!(flags_after(&mut emu, "\x1b[<u\x1b[=4u"), 4);
            assert_eq!(flags_after(&mut emu, enter), 8, "{enter:?}");
            assert_eq!(flags_after(&mut emu, leave), 4, "{leave:?}");
        }
    }

    #[test]
    fn a_reset_clears_the_kitty_flags_of_both_screens() {
        for reset_on_alt in [false, true] {
            let mut emu = Emulator::new(5, 20, 100);
            emu.feed(b"\x1b[>1u\x1b[?1049h\x1b[>8u");
            if !reset_on_alt {
                emu.feed(b"\x1b[?1049l");
            }
            assert_eq!(flags_after(&mut emu, "\x1bc"), 0);
            // Nothing comes back from a stack of before.
            assert_eq!(flags_after(&mut emu, "\x1b[>4u\x1b[<u"), 0);
            assert_eq!(flags_after(&mut emu, "\x1b[?1049h"), 0);
            assert_eq!(flags_after(&mut emu, "\x1b[>4u\x1b[<u"), 0);
        }
    }

    /// Anything a pane prints can push: the stack stays bounded and the pane stays alive.
    #[test]
    fn a_full_kitty_stack_forgets_its_oldest_entry() {
        let mut emu = Emulator::new(5, 20, 100);
        let fill = "\x1b[>4u".repeat(KEY_STACK_MAX - 1);
        assert_eq!(flags_after(&mut emu, &format!("\x1b[>1u{fill}")), 4);
        assert_eq!(flags_after(&mut emu, &format!("\x1b[<{}u", KEY_STACK_MAX - 1)), 1);
        assert_eq!(flags_after(&mut emu, &format!("{fill}\x1b[>5u")), 5);
        // The entry of 1 was the oldest and made room for the last one.
        assert_eq!(flags_after(&mut emu, &format!("\x1b[<{}u", KEY_STACK_MAX - 1)), 4);
        assert_eq!(flags_after(&mut emu, "\x1b[<u"), 0);
        assert_eq!(flags_after(&mut emu, &"\x1b[>8u".repeat(10_000)), 8);
    }

    #[test]
    fn a_flushed_sync_update_keeps_its_kitty_flags() {
        let mut emu = Emulator::new(5, 20, 100);
        emu.feed(b"\x1b[?2026h\x1b[>5u");
        assert_eq!(emu.modes().kitty_flags, 0);
        emu.flush_sync();
        assert_eq!(emu.modes().kitty_flags, 5);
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

    /// Cell contents the parser does not write today but the grid can hold; written straight
    /// into the grid, since the frame must draw them all the same.
    #[test]
    fn odd_cells_draw_as_blanks() {
        let mut emu = Emulator::new(2, 8, 100);
        {
            let row = &mut emu.term.grid_mut()[Line(0)];
            row[Column(0)].c = '\0';
            row[Column(1)].c = 'b';
            row[Column(2)].flags = Flags::WIDE_CHAR_SPACER;
            row[Column(4)].c = '漢';
            row[Column(4)].flags = Flags::WIDE_CHAR;
            row[Column(7)].c = '字';
            row[Column(7)].flags = Flags::WIDE_CHAR;
        }
        let frame = emu.frame(0);
        let cells: Vec<(u16, &str)> = frame.lines[0].cells().map(|(x, s, _)| (x, s)).collect();
        assert_eq!(
            cells,
            [
                (0, " "),
                (1, "b"),
                (2, " "),
                (3, " "),
                (4, " "),
                (5, " "),
                (6, " "),
                (7, " ")
            ]
        );
    }

    #[test]
    fn every_named_colour_maps() {
        use NamedColor::*;
        let mut emu = Emulator::new(1, 2, 100);
        let fg = |emu: &mut Emulator, c: Color| {
            emu.term.grid_mut()[Line(0)][Column(0)].fg = c;
            emu.frame(0).lines[0].runs[0].fg
        };
        for (named, want) in [
            (Black, Rgbish::Indexed(0)),
            (Red, Rgbish::Indexed(1)),
            (White, Rgbish::Indexed(7)),
            (BrightBlack, Rgbish::Indexed(8)),
            (BrightRed, Rgbish::Indexed(9)),
            (BrightWhite, Rgbish::Indexed(15)),
            (DimBlack, Rgbish::Indexed(0)),
            (DimRed, Rgbish::Indexed(1)),
            (DimWhite, Rgbish::Indexed(7)),
            (Foreground, Rgbish::Default),
            (Background, Rgbish::Default),
            (Cursor, Rgbish::Default),
            (BrightForeground, Rgbish::Default),
            (DimForeground, Rgbish::Default),
        ] {
            assert_eq!(fg(&mut emu, Color::Named(named)), want, "{named:?}");
        }
        assert_eq!(fg(&mut emu, Color::Indexed(255)), Rgbish::Indexed(255));
        assert_eq!(
            fg(&mut emu, Color::Spec(Rgb { r: 1, g: 2, b: 3 })),
            Rgbish::Rgb(1, 2, 3)
        );

        emu.feed(b"\x1b]4;1;rgb:10/20/30\x07\x1b]10;rgb:40/50/60\x07");
        assert_eq!(fg(&mut emu, Color::Named(DimRed)), Rgbish::Rgb(0x10, 0x20, 0x30));
        assert_eq!(fg(&mut emu, Color::Named(DimGreen)), Rgbish::Indexed(2));
        for named in [Foreground, BrightForeground, DimForeground, Cursor] {
            assert_eq!(
                fg(&mut emu, Color::Named(named)),
                Rgbish::Rgb(0x40, 0x50, 0x60),
                "{named:?}"
            );
        }
        assert_eq!(fg(&mut emu, Color::Named(Background)), Rgbish::Default);
        emu.feed(b"\x1b]11;rgb:70/80/90\x07\x1b]12;rgb:a0/b0/c0\x07");
        assert_eq!(fg(&mut emu, Color::Named(Background)), Rgbish::Rgb(0x70, 0x80, 0x90));
        assert_eq!(fg(&mut emu, Color::Named(Cursor)), Rgbish::Rgb(0xa0, 0xb0, 0xc0));
    }

    #[test]
    fn modes_follow_the_program() {
        let mut emu = Emulator::new(5, 20, 100);
        assert_eq!(emu.modes(), Modes::default());
        emu.feed(b"\x1b[?1h\x1b[?2004h\x1b[?1000h");
        let modes = emu.modes();
        assert!(modes.application_cursor && modes.bracketed_paste && modes.mouse);
        assert!(!modes.mouse_sgr && !modes.mouse_utf8 && !modes.alternate_scroll);
        // The later of the two forms of a report counts.
        emu.feed(b"\x1b[?1005h\x1b[?1049h");
        let modes = emu.modes();
        assert!(modes.mouse_utf8 && !modes.mouse_sgr && modes.alternate_scroll);
        emu.feed(b"\x1b[?1006h");
        assert!(emu.modes().mouse_sgr && !emu.modes().mouse_utf8);
        // A full screen can ask not to have the wheel as arrow keys.
        emu.feed(b"\x1b[?1007l");
        assert!(!emu.modes().alternate_scroll);
        emu.feed(b"\x1b[?1l\x1b[?2004l\x1b[?1000l\x1b[?1006l\x1b[?1049l\x1b[?1007h");
        assert_eq!(emu.modes(), Modes::default());
    }

    #[test]
    fn scan_text_joins_wrapped_lines() {
        let mut emu = Emulator::new(5, 20, 100);
        let line = "0123456789abcdefghij0123456789ABCDEFGHIJ01234";
        assert_eq!(line.len(), 45);
        emu.feed(line.as_bytes());
        assert_eq!(emu.scan_text(0), line);
    }

    #[test]
    fn scan_text_breaks_rows_that_ended_in_a_newline() {
        let mut emu = Emulator::new(5, 20, 100);
        emu.feed(b"one\r\ntwo\r\nthree");
        assert_eq!(emu.scan_text(0), "one\ntwo\nthree");
    }

    #[test]
    fn scan_text_skips_wide_char_spacers() {
        let mut emu = Emulator::new(5, 20, 100);
        emu.feed("日本語".as_bytes());
        assert_eq!(emu.scan_text(0), "日本語");
    }

    #[test]
    fn scan_text_shows_an_overwritten_row() {
        let mut emu = Emulator::new(5, 20, 100);
        emu.feed(b"old text\r\x1b[2Knew");
        let text = emu.scan_text(0);
        assert_eq!(text, "new");
        assert!(!text.contains("old"));
    }

    #[test]
    fn scan_text_includes_history() {
        let mut emu = Emulator::new(5, 20, 100);
        for i in 0..30 {
            emu.feed(format!("line{i}\r\n").as_bytes());
        }
        assert!(emu.scan_text(200).contains("line0\n"));
        assert!(!emu.scan_text(0).contains("line0\n"));
        assert!(emu.scan_text(0).contains("line29"));
    }

    #[test]
    fn scan_text_trims_trailing_blanks() {
        let mut emu = Emulator::new(5, 20, 100);
        emu.feed(b"abc   \r\n  \r\ndef  ");
        assert_eq!(emu.scan_text(0), "abc\n\ndef");
    }

    fn state(news: &News) -> Vec<Option<crate::reported::State>> {
        news.told.iter().map(|told| told.as_ref().map(|t| t.state)).collect()
    }

    #[test]
    fn a_new_command_of_the_shell_ends_what_was_done_and_nothing_else() {
        use crate::reported::State::{Done, Error, Working};
        for (report, ended) in [("done", Done), ("error", Error)] {
            let mut emu = Emulator::new(2, 10, 0);
            emu.feed(format!("\x1b]7501;state={report}\x07\x1b]133;A\x07").as_bytes());
            assert_eq!(state(&emu.take_news()), [Some(ended)], "the prompt after it keeps it");
            emu.feed(b"\x1b]133;C\x07");
            assert_eq!(state(&emu.take_news()), [None], "{report}");
        }
        let mut emu = Emulator::new(2, 10, 0);
        emu.feed(b"\x1b]7501;state=working\x07\x1b]133;C;cmd=make\x07");
        assert_eq!(state(&emu.take_news()), [Some(Working)]);
    }

    #[test]
    fn a_string_longer_than_the_parser_may_hold_is_cut_off_where_it_is() {
        let mut emu = Emulator::new(2, 20, 0);
        emu.feed(b"\x1b]52;c;");
        for _ in 0..50 {
            emu.feed(&[b'A'; 4096]);
        }
        // Said before it ends, which it may never do.
        let news = emu.take_news();
        assert_eq!((news.copy, news.copies_dropped), (None, 1));
        // The rest of it is not for the screen, nor its end for the bell.
        emu.feed(b"AAAA\x07ok");
        assert_eq!(emu.scan_text(0), "ok");
        assert!(!emu.take_bell());
        assert_eq!(emu.take_news(), News::default());
    }

    #[test]
    fn what_follows_a_string_that_was_cut_off_is_read_as_ever() {
        for (end, shown) in [("\x1b\\", "ok"), ("\x1b[31mok", "ok"), ("\x18ok", "ok")] {
            let mut emu = Emulator::new(2, 20, 0);
            emu.feed(b"\x1b]0;");
            emu.feed(&vec![b'x'; 200 * 1024]);
            emu.feed(end.as_bytes());
            if !end.ends_with(shown) {
                emu.feed(shown.as_bytes());
            }
            assert_eq!(emu.scan_text(0), shown, "{end:?}");
        }
    }

    #[test]
    fn the_status_query_is_answered_with_what_ended_it() {
        let mut emu = Emulator::new(2, 10, 0);
        let answer = "\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth";
        assert_eq!(replies(&mut emu, b"\x1b]7501;?\x1b\\"), [format!("{answer}\x1b\\")]);
        assert_eq!(replies(&mut emu, b"\x1b]7501;?\x07"), [format!("{answer}\x07")]);
        assert!(emu.take_news().is_empty(), "asking says nothing");
    }

    #[test]
    fn the_answer_that_a_terminal_echoes_back_is_not_answered_again() {
        // With `stty -echoctl`, or over a serial line, what is written to a program comes back as its output.
        let mut emu = Emulator::new(2, 10, 0);
        for query in [&b"\x1b]7501;?\x1b\\"[..], b"\x1b]7501;?\x07"] {
            for answer in replies(&mut emu, query) {
                assert_eq!(replies(&mut emu, answer.as_bytes()), [""; 0]);
            }
        }
        assert!(emu.take_news().is_empty(), "nor is it a report");
    }

    #[test]
    fn answers_go_out_in_the_order_the_questions_came() {
        // A program asks, and then for its device attributes: an answer to the second that comes first would tell
        // it that the first is not coming.
        let mut emu = Emulator::new(2, 10, 0);
        let got = replies(&mut emu, b"\x1b[c\x1b]7501;?\x1b\\\x1b[c");
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(got[0].ends_with('c') && got[2] == got[0], "{got:?}");
        assert!(got[1].starts_with("\x1b]7501;?:states="), "{got:?}");
    }

    #[test]
    fn each_change_of_the_state_a_program_reports_is_kept_in_order() {
        use crate::reported::State::{Blocked, Done, Working};
        let mut emu = Emulator::new(2, 10, 0);
        emu.feed(b"\x1b]7501;state=working\x07\x1b]7501;state=working\x07\x1b]7501;state=blocked\x07ok");
        emu.feed(b"\x1b]7501;state=do");
        emu.feed(b"ne\x1b\\");
        let news = emu.take_news();
        assert_eq!(state(&news), [Some(Working), Some(Blocked), Some(Done)]);
        assert_eq!(emu.line_text(0), "ok", "none of it is drawn");
        assert!(emu.take_news().is_empty());
    }

    #[test]
    fn a_new_prompt_and_a_full_reset_end_what_was_under_way() {
        use crate::reported::State::{Done, Working};
        for (ends, left) in [(&b"\x1b]133;A\x07"[..], Some(Done)), (b"\x1bc", None)] {
            let mut emu = Emulator::new(2, 10, 0);
            emu.feed(b"\x1b]7501;state=done:id=a\x07\x1b]7501;state=working\x07");
            emu.feed(b"\x1b]133;D;0\x07");
            assert_eq!(state(&emu.take_news()), [Some(Done), Some(Working)]);
            emu.feed(ends);
            assert_eq!(state(&emu.take_news()), [left], "{ends:?}");
        }
    }

    #[test]
    fn notifications_are_kept_up_to_a_number_and_states_the_newest() {
        let mut emu = Emulator::new(2, 10, 0);
        for i in 0..100 {
            emu.feed(format!("\x1b]9;note {i}\x07").as_bytes());
        }
        let notes = emu.take_news().notes;
        assert_eq!((notes.len(), notes[0].body.as_str()), (NOTES_MAX, "note 0"));
        for _ in 0..100 {
            emu.feed(b"\x1b]7501;state=working\x07\x1b]7501;state=idle\x07");
        }
        emu.feed(b"\x1b]7501;state=done\x07");
        let news = emu.take_news();
        assert_eq!(news.told.len(), TOLD_MAX);
        assert_eq!(state(&news).last(), Some(&Some(crate::reported::State::Done)));
    }

    #[test]
    fn a_request_to_set_the_clipboard_is_taken_and_no_other() {
        let mut emu = Emulator::new(2, 10, 0);
        // "hi": of the clipboard, and of the selection that only some terminals have.
        assert_eq!(
            replies(&mut emu, b"\x1b]52;c;aGk=\x07\x1b]52;p;eW8=\x07\x1b]52;c;?\x07").len(),
            0
        );
        let news = emu.take_news();
        assert_eq!((news.copy.as_deref(), news.copies_dropped), (Some("hi"), 0));
        emu.feed(b"\x1b]52;c;!!!\x07\x1b]52;c;\x07");
        assert!(emu.take_news().is_empty(), "nothing to copy");
    }

    #[test]
    fn too_much_for_the_clipboard_is_dropped_and_counted() {
        let request = |len: usize| format!("\x1b]52;c;{}\x07", crate::reported::to_base64(&vec![b'x'; len]));
        let mut emu = Emulator::new(2, 10, 0);
        emu.feed(request(COPY_MAX + 1).as_bytes());
        let news = emu.take_news();
        assert_eq!((news.copy, news.copies_dropped), (None, 1));
        for _ in 0..3 {
            emu.feed(request(COPY_MAX).as_bytes());
        }
        let news = emu.take_news();
        assert_eq!((news.copy.map(|c| c.len()), news.copies_dropped), (Some(COPY_MAX), 2));
    }

    /// The text of screen lines `from` to `to`, whole.
    fn lines_of(emu: &Emulator, from: i64, to: i64) -> String {
        let pushed = emu.pushed() as i64;
        let at = |line, col| Spot {
            line: pushed + line,
            col,
        };
        emu.text(at(from, 0), at(to, 4)).0
    }

    #[test]
    fn a_selection_ending_where_a_wide_character_did_not_fit_takes_that_character() {
        // The row `abcd` has a blank at its end: the first wide character went to the next.
        let mut emu = Emulator::new(5, 5, 0);
        emu.feed("Zebra\r\nabcd漢字x".as_bytes());
        assert_eq!(lines_of(&emu, 1, 1), "abcd漢");
        assert_eq!(lines_of(&emu, 0, 1), "Zebra\nabcd漢");
        assert_eq!(lines_of(&emu, 1, 2), "abcd漢字x");
        // And on the oldest line there is, which has no row above it.
        let mut emu = Emulator::new(2, 5, 0);
        emu.feed("abcd漢".as_bytes());
        assert_eq!(lines_of(&emu, 0, 0), "abcd漢");
        // The next row has been erased since.
        emu.feed(b"\x1b[2;1H\x1b[K");
        assert_eq!(lines_of(&emu, 0, 0), "abcd");
    }
}
