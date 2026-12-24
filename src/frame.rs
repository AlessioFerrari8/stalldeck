//! The picture of a screen as plain data, free of any emulator type.
//!
//! The UI draws a [`Frame`] and the daemon sends frames to its clients, so neither depends on
//! how the screen was emulated. A row is a list of runs of equal style
//! rather than a grid of cells: a screen of code is mostly long stretches of one colour.
//!
//! Rows are sent as they are, so what `crate::proto` says about changing a message holds for
//! [`Row`] and everything in it.

use crate::emu::MAX_MARKS;
use serde::{Deserialize, Serialize};

/// A colour as the program asked for it. `Default` leaves the choice to the outer terminal,
/// which is what makes a pane follow the user's own theme.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Rgbish {
    #[default]
    Default,
    /// An entry of the 256-colour palette, drawn with the outer terminal's own palette.
    Indexed(u8),
    Rgb(u8, u8, u8),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Underline {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

/// Text attributes of a run. Inverse and hidden are kept as flags, not applied, so the
/// drawing side decides how they look.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Attrs {
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: Underline,
    pub strikeout: bool,
    pub inverse: bool,
    pub hidden: bool,
}

/// Cells of one style, side by side.
///
/// So that a consumer can place every cell without a table of character widths, a run is one
/// of two shapes:
/// - a single cell: a wide character (`wide`, `width == 2`), or a narrow cell that carries
///   combining or zero-width characters after its base character (`width == 1`);
/// - `width` narrow cells holding one character each, so `text` has exactly `width` chars.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Run {
    pub text: String,
    pub fg: Rgbish,
    pub bg: Rgbish,
    pub attrs: Attrs,
    /// Cells covered, wide characters counting two.
    pub width: u16,
    pub wide: bool,
}

impl Run {
    fn is_well_formed(&self) -> bool {
        let single = match (self.wide, self.width) {
            (true, 2) | (false, 1) => true,
            (true, _) | (false, 0) => return false,
            (false, _) => false,
        };
        // A single cell holds a base character and at most the marks the emulator keeps; a run of
        // narrow cells holds one character each. Not all of a text that is far too long is counted.
        let max = if single { MAX_MARKS + 1 } else { usize::from(self.width) };
        let chars = self.text.chars().take(max + 1);
        // A control character would reach the terminal the row is drawn on, which obeys it.
        if chars.clone().any(char::is_control) {
            return false;
        }
        let count = chars.count();
        if single {
            (1..=max).contains(&count)
        } else {
            count == max
        }
    }
}

/// One screen line. Its runs cover exactly the frame's `cols` cells.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Row {
    pub runs: Vec<Run>,
}

impl Row {
    /// Whether this is a row of a screen with `cols` columns, so that [`Row::cells`] can place what is in
    /// it: every run has one of its two shapes, and together they are as wide as the screen. For a row
    /// that comes from another process.
    pub fn fits(&self, cols: u16) -> bool {
        let total: u64 = self.runs.iter().map(|run| u64::from(run.width)).sum();
        total == u64::from(cols) && self.runs.iter().all(Run::is_well_formed)
    }

    /// Swaps the colours of the cells from column `from` to column `to`, both included, to mark them. A wide
    /// character is swapped whole.
    pub(crate) fn invert(&mut self, from: u16, to: u16) {
        let mut row = RowBuilder::new();
        for (x, symbol, run) in self.cells() {
            let width = if run.wide { 2 } else { 1 };
            let mut attrs = run.attrs;
            attrs.inverse ^= x <= to && x + width > from;
            let mut chars = symbol.chars();
            let base = chars.next().unwrap_or(' ');
            let marks: Vec<char> = chars.collect();
            row.push(base, &marks, run.wide, run.fg, run.bg, attrs);
        }
        let cols = row.width;
        *self = row.finish(cols);
    }

    /// Each drawn cell as (column, symbol, its run). A wide character is one cell at its first
    /// column; the column after it is covered and not listed.
    pub fn cells(&self) -> impl Iterator<Item = (u16, &str, &Run)> {
        let mut col = 0u16;
        self.runs.iter().flat_map(move |run| {
            let start = col;
            col += run.width;
            let single = run.wide || run.width == 1;
            let symbols: Vec<(u16, &str)> = if single {
                vec![(start, run.text.as_str())]
            } else {
                run.text
                    .char_indices()
                    .zip(start..)
                    .map(|((i, c), x)| (x, &run.text[i..i + c.len_utf8()]))
                    .collect()
            };
            symbols.into_iter().map(move |(x, s)| (x, s, run))
        })
    }
}

/// A screen: `rows` lines of `cols` cells.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub rows: u16,
    pub cols: u16,
    pub lines: Vec<Row>,
    /// Where the cursor is, as **(row, col)** from the top left, when it is shown on this frame.
    pub cursor: Option<(u16, u16)>,
}

/// Builds a [`Row`] cell by cell, merging cells into runs where the run shapes allow.
pub(crate) struct RowBuilder {
    row: Row,
    width: u16,
    /// The last run holds plain narrow cells, so one more of its style can join it.
    open: bool,
}

impl RowBuilder {
    pub(crate) fn new() -> RowBuilder {
        RowBuilder {
            row: Row::default(),
            width: 0,
            open: false,
        }
    }

    /// Appends one cell: `base` and the zero-width `marks` drawn over it.
    pub(crate) fn push(&mut self, base: char, marks: &[char], wide: bool, fg: Rgbish, bg: Rgbish, attrs: Attrs) {
        let width = if wide { 2 } else { 1 };
        self.width += width;
        let plain = !wide && marks.is_empty();
        if plain
            && self.open
            && let Some(last) = self.row.runs.last_mut()
            && (last.fg, last.bg, last.attrs) == (fg, bg, attrs)
        {
            last.text.push(base);
            last.width += 1;
            return;
        }
        let mut text = String::from(base);
        // Control characters would break the screen they are drawn on.
        text.extend(marks.iter().filter(|c| !c.is_control()));
        self.row.runs.push(Run {
            text,
            fg,
            bg,
            attrs,
            width,
            wide,
        });
        self.open = plain;
    }

    /// The row, padded with blanks if fewer than `cols` cells were pushed.
    pub(crate) fn finish(mut self, cols: u16) -> Row {
        debug_assert_eq!(self.width, cols, "a row must cover every column");
        while self.width < cols {
            self.push(' ', &[], false, Rgbish::Default, Rgbish::Default, Attrs::default());
        }
        self.row
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emu::Emulator;

    fn frame(rows: u16, cols: u16, bytes: &[u8]) -> Frame {
        let mut emu = Emulator::new(rows, cols, 100);
        emu.feed(bytes);
        let frame = emu.frame(0);
        assert_full(&frame);
        frame
    }

    /// Every row covers exactly `cols` cells, and its cells tile them without gaps.
    fn assert_full(frame: &Frame) {
        assert_eq!(frame.lines.len(), frame.rows as usize);
        for (y, row) in frame.lines.iter().enumerate() {
            let total: u16 = row.runs.iter().map(|r| r.width).sum();
            assert_eq!(total, frame.cols, "row {y}: {row:?}");
            let mut next = 0;
            for (x, _, run) in row.cells() {
                assert_eq!(x, next, "row {y}");
                next = x + if run.wide { 2 } else { 1 };
            }
            assert_eq!(next, frame.cols, "row {y}");
        }
    }

    fn text(row: &Row) -> String {
        row.runs.iter().map(|r| r.text.as_str()).collect()
    }

    fn cell(frame: &Frame, y: usize, x: u16) -> (&str, &Run) {
        let (_, symbol, run) = frame.lines[y]
            .cells()
            .find(|&(col, ..)| col == x)
            .expect("a cell starts there");
        (symbol, run)
    }

    #[test]
    fn runs_merge_equal_styles() {
        let f = frame(3, 10, b"\x1b[31mab\x1b[0m c");
        let runs = &f.lines[0].runs;
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert_eq!(
            (runs[0].text.as_str(), runs[0].fg, runs[0].width),
            ("ab", Rgbish::Indexed(1), 2)
        );
        assert_eq!(runs[1].text, " c      ");
        assert_eq!((runs[1].fg, runs[1].bg, runs[1].attrs), Default::default());
        assert_eq!(f.lines[1].runs.len(), 1);
    }

    #[test]
    fn wide_chars_keep_alignment() {
        let f = frame(3, 10, "漢x\x1b[41m字\x1b[0my".as_bytes());
        let row = &f.lines[0];
        assert_eq!(cell(&f, 0, 0).0, "漢");
        assert!(cell(&f, 0, 0).1.wide);
        assert_eq!(cell(&f, 0, 2).0, "x");
        let (wide, run) = cell(&f, 0, 3);
        assert_eq!((wide, run.width, run.bg), ("字", 2, Rgbish::Indexed(1)));
        assert_eq!(cell(&f, 0, 5).0, "y");
        assert!(
            row.cells().all(|(x, ..)| x != 1 && x != 4),
            "spacer cells are not drawn"
        );
    }

    #[test]
    fn a_wide_char_that_does_not_fit_wraps_and_leaves_a_blank() {
        let f = frame(3, 5, "abcd漢e".as_bytes());
        assert_eq!(text(&f.lines[0]), "abcd ");
        assert_eq!(cell(&f, 1, 0).0, "漢");
        assert_eq!(cell(&f, 1, 2).0, "e");
    }

    #[test]
    fn combining_marks_stay_on_their_cell() {
        let f = frame(3, 6, "e\u{301}x\u{200b}y".as_bytes());
        assert_eq!(cell(&f, 0, 0).0, "e\u{301}");
        assert_eq!(cell(&f, 0, 1).0, "x\u{200b}");
        assert_eq!(cell(&f, 0, 2).0, "y");
        let f = frame(3, 6, "漢\u{301}z".as_bytes());
        assert_eq!(cell(&f, 0, 0).0, "漢\u{301}");
        assert_eq!(cell(&f, 0, 2).0, "z");
    }

    #[test]
    fn emoji_presentation_widens_a_narrow_cell() {
        let f = frame(3, 10, "⚠\u{fe0f}x❤\u{fe0f}|a\u{fe0f}b".as_bytes());
        let (symbol, run) = cell(&f, 0, 0);
        assert_eq!((symbol, run.wide, run.width), ("⚠\u{fe0f}", true, 2));
        assert_eq!(cell(&f, 0, 2).0, "x");
        assert!(cell(&f, 0, 3).1.wide);
        assert_eq!(cell(&f, 0, 5).0, "|");
        // A base without an emoji form stays one cell.
        assert_eq!(cell(&f, 0, 6).0, "a\u{fe0f}");
        assert_eq!(cell(&f, 0, 7).0, "b");
        // A program that counts the emoji as two cells moves back over what follows it.
        let f = frame(3, 10, "⚠\u{fe0f} ab\x1b[1;4HX".as_bytes());
        assert_eq!(text(&f.lines[0]).trim_end(), "⚠\u{fe0f} Xb");
        // Widening pushes out the right half of a wide character it lands on.
        let f = frame(3, 10, "❤漢\x1b[1;2H\u{fe0f}z".as_bytes());
        assert_eq!(cell(&f, 0, 0).0, "❤\u{fe0f}");
        assert_eq!(cell(&f, 0, 2).0, "z");
        // On the last column there is no room: the cell stays narrow, as it was written.
        let f = frame(3, 4, "abc⚠\u{fe0f}".as_bytes());
        assert_eq!(cell(&f, 0, 3).0, "⚠\u{fe0f}");
    }

    #[test]
    fn tabs_are_drawn_as_blanks() {
        let f = frame(3, 12, b"a\tb");
        assert_eq!(text(&f.lines[0]), "a       b   ");
    }

    #[test]
    fn truecolor_and_attrs() {
        let f = frame(3, 10, b"\x1b[1;3;4;7;38;2;1;2;3mx");
        let run = cell(&f, 0, 0).1;
        assert_eq!(run.fg, Rgbish::Rgb(1, 2, 3));
        let a = run.attrs;
        assert!(a.bold && a.italic && a.inverse);
        assert_eq!(a.underline, Underline::Single);
        assert!(!a.dim && !a.hidden && !a.strikeout);
    }

    #[test]
    fn every_attr_reaches_the_run() {
        let attrs = |sgr: &str| cell(&frame(2, 4, format!("\x1b[{sgr}mx").as_bytes()), 0, 0).1.attrs;
        assert!(attrs("2").dim);
        assert!(attrs("8").hidden);
        assert!(attrs("9").strikeout);
        assert!(attrs("7").inverse);
        for (sgr, want) in [
            ("4", Underline::Single),
            ("4:1", Underline::Single),
            ("4:2", Underline::Double),
            ("4:3", Underline::Curly),
            ("4:4", Underline::Dotted),
            ("4:5", Underline::Dashed),
            ("4:5;24", Underline::None),
        ] {
            assert_eq!(attrs(sgr).underline, want, "SGR {sgr}");
        }
    }

    #[test]
    fn named_and_indexed_colours() {
        let fg = |sgr: &str| cell(&frame(2, 4, format!("\x1b[{sgr}mx").as_bytes()), 0, 0).1.fg;
        let bg = |sgr: &str| cell(&frame(2, 4, format!("\x1b[{sgr}mx").as_bytes()), 0, 0).1.bg;
        assert_eq!(fg("30"), Rgbish::Indexed(0));
        assert_eq!(fg("37"), Rgbish::Indexed(7));
        assert_eq!(fg("91"), Rgbish::Indexed(9));
        assert_eq!(fg("97"), Rgbish::Indexed(15));
        assert_eq!(bg("100"), Rgbish::Indexed(8));
        assert_eq!(fg("38;5;200"), Rgbish::Indexed(200));
        assert_eq!(bg("48;2;9;8;7"), Rgbish::Rgb(9, 8, 7));
        assert_eq!(fg("31;39"), Rgbish::Default);
        assert_eq!(bg("41;49"), Rgbish::Default);
    }

    #[test]
    fn redefined_palette_wins() {
        let f = frame(3, 10, b"\x1b]4;1;rgb:ff/00/00\x07\x1b[31ma\x1b[38;5;1mb\x1b[32mc");
        assert_eq!(cell(&f, 0, 0).1.fg, Rgbish::Rgb(255, 0, 0));
        assert_eq!(cell(&f, 0, 1).1.fg, Rgbish::Rgb(255, 0, 0));
        assert_eq!(cell(&f, 0, 2).1.fg, Rgbish::Indexed(2));
        // A redefined default foreground or background replaces `Default`.
        let f = frame(3, 10, b"\x1b]10;rgb:01/02/03\x07\x1b]11;rgb:04/05/06\x07x");
        let run = cell(&f, 0, 0).1;
        assert_eq!((run.fg, run.bg), (Rgbish::Rgb(1, 2, 3), Rgbish::Rgb(4, 5, 6)));
        // Resetting the palette brings the plain colour back.
        let f = frame(3, 10, b"\x1b]4;1;rgb:ff/00/00\x07\x1b]104\x07\x1b[31mx");
        assert_eq!(cell(&f, 0, 0).1.fg, Rgbish::Indexed(1));
    }

    #[test]
    fn offset_reads_history() {
        let mut emu = Emulator::new(10, 20, 100);
        let lines: Vec<String> = (0..30).map(|i| format!("line {i}")).collect();
        emu.feed(lines.join("\r\n").as_bytes());
        assert_eq!(emu.history(), 20);
        let line = |f: &Frame, y: usize| text(&f.lines[y]).trim_end().to_string();
        assert_eq!(line(&emu.frame(0), 0), "line 20");
        let f = emu.frame(5);
        assert_full(&f);
        assert_eq!(line(&f, 0), "line 15");
        assert_eq!(line(&f, 9), "line 24");
        let f = emu.frame(usize::MAX);
        assert_full(&f);
        assert_eq!(f, emu.frame(20));
        assert_eq!(line(&f, 0), "line 0");
    }

    #[test]
    fn cursor_is_reported_only_when_shown() {
        let mut emu = Emulator::new(10, 20, 100);
        let lines: Vec<String> = (0..12).map(|i| format!("{i}")).collect();
        emu.feed(lines.join("\r\n").as_bytes());
        emu.feed(b"\r\n\x1b[3Cab");
        // (row, col): the last row, after three moved and two written columns.
        assert_eq!(emu.frame(0).cursor, Some((9, 5)));
        assert_eq!(emu.frame(1).cursor, None);
        emu.feed(b"\x1b[?25l");
        assert_eq!(emu.frame(0).cursor, None);
        emu.feed(b"\x1b[?25h\x1b[2;7H");
        assert_eq!(emu.frame(0).cursor, Some((1, 6)));
    }

    #[test]
    fn the_alternate_screen_is_what_shows() {
        let mut emu = Emulator::new(4, 10, 100);
        emu.feed(b"1\r\n2\r\n3\r\n4\r\n5\r\nmain");
        assert_eq!(emu.history(), 2);
        emu.feed(b"\x1b[?1049h\x1b[Halt");
        let f = emu.frame(0);
        assert_full(&f);
        assert_eq!(text(&f.lines[0]).trim_end(), "alt");
        assert_eq!(text(&f.lines[3]).trim_end(), "");
        // The alternate screen has no history: any offset clamps to the live screen.
        assert_eq!(emu.frame(3), f);
        emu.feed(b"\x1b[?1049l");
        let f = emu.frame(0);
        assert_eq!(text(&f.lines[3]).trim_end(), "main");
        assert_eq!(text(&emu.frame(2).lines[0]).trim_end(), "1");
    }

    #[test]
    fn the_builder_merges_only_plain_cells() {
        let mut b = RowBuilder::new();
        let d = Rgbish::Default;
        let a = Attrs::default();
        b.push('a', &[], false, d, d, a);
        b.push('b', &[], false, d, d, a);
        b.push('e', &['\u{301}'], false, d, d, a);
        b.push('c', &[], false, d, d, a);
        b.push('漢', &[], true, d, d, a);
        b.push('d', &[], false, d, d, a);
        let row = b.finish(7);
        let texts: Vec<&str> = row.runs.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(texts, ["ab", "e\u{301}", "c", "漢", "d"]);
        let cells: Vec<(u16, &str)> = row.cells().map(|(x, s, _)| (x, s)).collect();
        assert_eq!(
            cells,
            [(0, "a"), (1, "b"), (2, "e\u{301}"), (3, "c"), (4, "漢"), (6, "d")]
        );
    }

    #[test]
    fn a_row_fits_only_as_wide_as_its_screen_and_with_a_character_for_each_cell() {
        let run = |text: &str, width, wide| Run {
            text: text.into(),
            fg: Rgbish::Default,
            bg: Rgbish::Default,
            attrs: Attrs::default(),
            width,
            wide,
        };
        let fits = |runs: Vec<Run>, cols| Row { runs }.fits(cols);
        let good = || {
            vec![
                run("ab", 2, false),
                run("漢\u{301}", 2, true),
                run("e\u{301}", 1, false),
            ]
        };
        assert!(fits(good(), 5));
        assert!(!fits(good(), 4) && !fits(good(), 6));
        assert!(fits(vec![], 0) && !fits(vec![], 1));
        for (odd, cols) in [
            (run("abc", 2, false), 2),
            (run("a", 2, false), 2),
            (run("漢", 1, true), 1),
            (run("漢漢漢", 3, true), 3),
            (run("", 1, false), 1),
            (run("", 2, true), 2),
            (run("", 0, false), 0),
            (run("x", 0, false), 0),
            // A control character would be obeyed by the terminal a cell is drawn on: an OSC 52
            // in a cell sets the clipboard, and a newline panics the drawing side.
            (run("\u{1b}]52;c;eA==\u{7}", 1, false), 1),
            (run("a\n\0b", 3, false), 3),
            (run("ab\u{1b}", 2, false), 2),
            // More marks than a cell can carry, on a narrow and on a wide cell, and a control after
            // the base character.
            (run(&format!("a{}", "\u{301}".repeat(MAX_MARKS + 1)), 1, false), 1),
            (run(&format!("漢{}", "\u{301}".repeat(MAX_MARKS + 1)), 2, true), 2),
            (run("a\u{7}", 1, false), 1),
            (run("漢\u{1b}", 2, true), 2),
        ] {
            assert!(!fits(vec![odd.clone()], cols), "{odd:?}");
        }
        // A cell with as many marks as the emulator keeps is still a cell.
        assert!(fits(
            vec![run(&format!("a{}", "\u{301}".repeat(MAX_MARKS)), 1, false)],
            1
        ));
        assert!(fits(
            vec![run(&format!("漢{}", "\u{301}".repeat(MAX_MARKS)), 2, true)],
            2
        ));
        // The widths do not fit a `u16`, and what is left of them there would be 4.
        let wide = "x".repeat(usize::from(u16::MAX));
        assert!(!fits(vec![run(&wide, u16::MAX, false), run("abcde", 5, false)], 4));
        // What an emulator makes of the widest cells there are does.
        let f = frame(3, 10, "漢e\u{301}⚠\u{fe0f}\tab".as_bytes());
        assert!(f.lines.iter().all(|row| row.fits(10) && !row.fits(9)));
    }
}
