//! The marks one client has in its view of a pane: where its search is, its cursor and what it has selected
//! (spec §8.2, §8.3). The daemon keeps them, since it alone has the text of the history, and paints them into
//! that client's frames, so that every client draws them without knowing of them.
//!
//! While a client searches or selects, its view stands on its text: what the program prints meanwhile does not
//! move it.

use crate::emu::Emulator;
use crate::frame::Frame;
use crate::proto::{Motion, PickUnit};

/// A cell of a pane's text. The line keeps its number while the program prints: it is the rows pushed into the
/// history so far plus the row of the screen, which is negative in the history.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Spot {
    pub line: i64,
    pub col: u16,
}

pub struct Marks {
    /// The line at the top of the view.
    top: i64,
    /// The screen they were made on (see [`Emulator::shape`]). Another one has other lines.
    shape: (usize, usize, bool),
    /// Whether the view is held on `top`.
    held: bool,
    /// Whether the view was on the live screen and has not been moved since, so that it goes back to it.
    live: bool,
    search: Option<Search>,
    picked: Option<Picked>,
}

/// What was searched for, and the match the view is at.
struct Search {
    pattern: String,
    hit: (Spot, Spot),
    /// All the matches, as the text had them at `revision` (see [`Emulator::revision`]). A search reads the whole
    /// history with the emulator held, which is not done again for a step through text that is the same.
    found: Vec<(Spot, Spot)>,
    revision: u64,
}

/// The cursor of a selection, and where it is selected from.
struct Picked {
    cursor: Spot,
    anchor: Option<Spot>,
    unit: PickUnit,
    /// Whether it is moved with the keys, and then drawn as a cursor.
    by_keys: bool,
}

impl Marks {
    /// No mark yet, in a view whose top line is `top`. `live` is whether the client has it as the live screen,
    /// which more printed since would not tell.
    pub fn new(emu: &Emulator, top: i64, live: bool) -> Marks {
        Marks {
            top,
            shape: emu.shape(),
            held: false,
            live,
            search: None,
            picked: None,
        }
    }

    /// Whether the screen they were made on is gone: the pane was resized, or its program changed screens.
    pub fn stale(&self, emu: &Emulator) -> bool {
        self.shape != emu.shape()
    }

    /// Whether the view stands where they say (see [`Marks::offset`]).
    pub fn held(&self) -> bool {
        self.held
    }

    /// Moves the view by `by` rows, up into the history when positive. [`Marks::offset`] cuts what goes past
    /// its ends.
    pub fn scroll(&mut self, by: i32) {
        self.top = self.top.saturating_sub(by.into());
        self.live = false;
    }

    /// Cuts the view to the lines there are, and returns how many rows it is scrolled back.
    pub fn offset(&mut self, emu: &Emulator) -> usize {
        let pushed = emu.pushed() as i64;
        let history = emu.history() as i64;
        let back = pushed.saturating_sub(self.top).clamp(0, history);
        self.top = pushed - back;
        back as usize
    }

    /// Goes to the next match of `pattern` that is older than where the cursor is, or else the match the view
    /// is at, or newer, and round at the ends. A new pattern is looked for from what the view shows. The view
    /// moves when the match is not in it. Returns which match it is, counted from the newest, and how many
    /// there are: (0, 0) with none.
    pub fn find(&mut self, emu: &Emulator, pattern: &str, older: bool) -> (u32, u32) {
        self.held = true;
        let revision = emu.revision();
        let before = self.search.take().filter(|s| s.pattern == pattern);
        let last = before.as_ref().map(|s| s.hit.0);
        let found = match before {
            Some(search) if search.revision == revision => search.found,
            _ => emu.find(pattern),
        };
        let rows = self.shape.0 as i64;
        let from = self.keys().map(|picked| picked.cursor).or(last);
        let below = Spot {
            line: self.top + rows,
            col: 0,
        };
        let top = Spot { line: self.top, col: 0 };
        let next = if older {
            let limit = from.unwrap_or(below);
            let older = found.iter().rposition(|&(start, _)| start < limit);
            older.or(found.len().checked_sub(1))
        } else {
            let newer = found
                .iter()
                .position(|&(start, _)| from.map_or(start >= top, |from| start > from));
            newer.or((!found.is_empty()).then_some(0))
        };
        let Some(at) = next else { return (0, 0) };
        let hit = found[at];
        if hit.0.line < self.top || hit.1.line >= self.top + rows {
            // In the middle, with what is around it. `offset` cuts it to what there is.
            self.top = hit.0.line - rows / 2;
            self.live = false;
            self.offset(emu);
        }
        if let Some(picked) = self.picked.as_mut().filter(|picked| picked.by_keys) {
            picked.cursor = hit.0;
        }
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        let which = (count(found.len() - at), count(found.len()));
        self.search = Some(Search {
            pattern: pattern.to_string(),
            hit,
            found,
            revision,
        });
        which
    }

    /// Puts a cursor in the text, unless there is one: on the match of the search, which is then over, else on
    /// the program's cursor when that is in view, else at the bottom of the view.
    pub fn cursor(&mut self, emu: &Emulator) {
        self.held = true;
        if self.keys().is_some() {
            return;
        }
        self.offset(emu);
        let bottom = self.top + self.shape.0 as i64 - 1;
        let program = emu.cursor_spot();
        let below = Spot { line: bottom, col: 0 };
        let shown = (self.top..=bottom).contains(&program.line);
        let cursor = match self.search.take() {
            Some(search) => search.hit.0,
            None if shown => program,
            None => below,
        };
        self.picked = Some(Picked {
            cursor,
            anchor: None,
            unit: PickUnit::Cell,
            by_keys: true,
        });
    }

    /// Moves the cursor of the keys, and the view so that it stays in it.
    pub fn motion(&mut self, emu: &Emulator, motion: Motion) {
        self.cursor(emu);
        let Some(from) = self.keys().map(|picked| picked.cursor) else {
            return;
        };
        let (first, last) = emu.lines();
        let page = (self.shape.0 as i64 - 1).max(1);
        let row = |line: i64| Spot {
            line: line.clamp(first, last),
            col: from.col,
        };
        let to = match motion {
            // Both halves of a wide character are one step.
            Motion::Left => {
                let to = self.before(emu, from).unwrap_or(from);
                match emu.cell(to).1 {
                    true => self.before(emu, to).unwrap_or(to),
                    false => to,
                }
            }
            Motion::Right => {
                let to = self.after(emu, from).unwrap_or(from);
                match emu.cell(to).1 {
                    true => self.after(emu, to).unwrap_or(from),
                    false => to,
                }
            }
            Motion::Up => row(from.line - 1),
            Motion::Down => row(from.line + 1),
            Motion::PageUp => row(from.line - page),
            Motion::PageDown => row(from.line + page),
            Motion::Top => Spot { line: first, col: 0 },
            Motion::Bottom => Spot { line: last, col: 0 },
            Motion::LineStart => self.line_start(emu, from, first),
            Motion::LineEnd => {
                let start = self.line_start(emu, from, first);
                let mut at = self.line_end(emu, from, last);
                while at > start && emu.cell(at).0 == ' ' {
                    at = self.before(emu, at).unwrap_or(start);
                }
                at
            }
            Motion::WordNext => {
                let mut at = from;
                let mut left = !in_word(emu, at);
                while let Some(next) = self.after(emu, at) {
                    // A line ends a word, unless it goes on in the next.
                    left |= next.line != at.line && !emu.wraps(at.line);
                    at = next;
                    if !in_word(emu, at) {
                        left = true;
                    } else if left {
                        break;
                    }
                }
                at
            }
            Motion::WordBack => {
                let mut at = from;
                while let Some(before) = self.before(emu, at) {
                    at = before;
                    if in_word(emu, at) {
                        break;
                    }
                }
                self.word_start(emu, at, first)
            }
        };
        if let Some(picked) = &mut self.picked {
            picked.cursor = to;
        }
        self.follow(emu, to.line);
    }

    /// Starts to select from the cursor, by cells or whole lines; asked again it stops.
    pub fn select(&mut self, emu: &Emulator, lines: bool) {
        self.cursor(emu);
        if let Some(picked) = &mut self.picked {
            let unit = if lines { PickUnit::Line } else { PickUnit::Cell };
            if picked.anchor.is_some() && picked.unit == unit {
                picked.anchor = None;
            } else {
                picked.unit = unit;
                picked.anchor.get_or_insert(picked.cursor);
            }
        }
    }

    pub fn unselect(&mut self) {
        if let Some(picked) = &mut self.picked {
            picked.anchor = None;
        }
    }

    /// Starts to select with the mouse at a cell of the view.
    pub fn press(&mut self, emu: &Emulator, row: u16, col: u16, unit: PickUnit) {
        self.held = true;
        self.offset(emu);
        let at = self.cell_at(row.into(), col);
        self.search = None;
        self.picked = Some(Picked {
            cursor: at,
            anchor: Some(at),
            unit,
            by_keys: false,
        });
    }

    /// The mouse is at `(row, col)` of the view now; a row above or below it moves the view that far.
    pub fn drag(&mut self, emu: &Emulator, row: i32, col: u16) {
        if self.picked.is_none() {
            return;
        }
        let bottom = i32::try_from(self.shape.0).unwrap_or(i32::MAX).saturating_sub(1).max(0);
        let past = if row < 0 {
            row.saturating_neg()
        } else {
            bottom.saturating_sub(row).min(0)
        };
        if past != 0 {
            self.scroll(past);
        }
        self.offset(emu);
        let at = self.cell_at(row.clamp(0, bottom).into(), col);
        if let Some(picked) = &mut self.picked {
            picked.cursor = at;
        }
    }

    /// What is selected, or with nothing selected the line of the cursor, and whether it is cut.
    pub fn copy(&self, emu: &Emulator) -> (String, bool) {
        let Some(picked) = &self.picked else {
            return (String::new(), false);
        };
        let (a, unit) = match picked.anchor {
            Some(anchor) => (anchor, picked.unit),
            None => (picked.cursor, PickUnit::Line),
        };
        let (from, to) = self.range(emu, a, picked.cursor, unit, emu.lines());
        emu.text(from, to)
    }

    /// Lets the view go after a selection with the mouse, and returns how many rows it is to stay scrolled
    /// back, counted from the screen as it is now. `None` while the keys select, which hold the view until they
    /// are done.
    pub fn release(&mut self, emu: &Emulator) -> Option<usize> {
        if self.keys().is_some() || !self.held {
            return None;
        }
        self.held = false;
        Some(if self.live { 0 } else { self.offset(emu) })
    }

    /// Marks what there is to mark in `frame`, whose first row is line `top`.
    pub fn paint(&self, emu: &Emulator, top: i64, frame: &mut Frame) {
        // Not while something is selected: a cell marked twice would be drawn as not marked.
        let selecting = self.picked.as_ref().is_some_and(|picked| picked.anchor.is_some());
        if let Some(search) = self.search.as_ref().filter(|_| !selecting) {
            paint(frame, top, search.hit);
        }
        let Some(picked) = &self.picked else { return };
        if let Some(anchor) = picked.anchor {
            // Only what is in the frame: one wrapped line can be as long as the whole history.
            let seen = (top, top + i64::from(frame.rows) - 1);
            paint(frame, top, self.range(emu, anchor, picked.cursor, picked.unit, seen));
        }
        if picked.by_keys {
            let row = u16::try_from(picked.cursor.line - top).ok();
            frame.cursor = row.filter(|&row| row < frame.rows).map(|row| (row, picked.cursor.col));
        }
    }

    fn keys(&self) -> Option<&Picked> {
        self.picked.as_ref().filter(|picked| picked.by_keys)
    }

    fn cell_at(&self, row: i64, col: u16) -> Spot {
        Spot {
            line: self.top + row.min(self.shape.0 as i64 - 1),
            col: col.min(self.last_col()),
        }
    }

    fn last_col(&self) -> u16 {
        self.shape.1.saturating_sub(1) as u16
    }

    /// Moves the view so that `line` is in it.
    fn follow(&mut self, emu: &Emulator, line: i64) {
        self.offset(emu);
        let rows = self.shape.0 as i64;
        let top = self.top.clamp(line - rows + 1, line);
        if top != self.top {
            self.top = top;
            self.live = false;
            self.offset(emu);
        }
    }

    /// The first and the last cell of what is selected from `a` to `b`, in the order of reading. The ends of a
    /// word or of a line are looked for no further than the lines `first` to `last`.
    fn range(&self, emu: &Emulator, a: Spot, b: Spot, unit: PickUnit, (first, last): (i64, i64)) -> (Spot, Spot) {
        let (from, to) = (a.min(b), a.max(b));
        match unit {
            PickUnit::Cell => (from, to),
            PickUnit::Word => (self.word_start(emu, from, first), self.word_end(emu, to, last)),
            PickUnit::Line => (self.line_start(emu, from, first), self.line_end(emu, to, last)),
        }
    }

    /// The cell before `at` in the order of reading.
    fn before(&self, emu: &Emulator, at: Spot) -> Option<Spot> {
        if let Some(col) = at.col.checked_sub(1) {
            return Some(Spot { col, ..at });
        }
        let line = at.line - 1;
        let col = self.last_col();
        (line >= emu.lines().0).then_some(Spot { line, col })
    }

    fn after(&self, emu: &Emulator, at: Spot) -> Option<Spot> {
        if at.col < self.last_col() {
            return Some(Spot { col: at.col + 1, ..at });
        }
        let line = at.line + 1;
        (line <= emu.lines().1).then_some(Spot { line, col: 0 })
    }

    /// The first cell of the word that `at` is in, or `at` when it is in none, from line `first` on.
    fn word_start(&self, emu: &Emulator, mut at: Spot, first: i64) -> Spot {
        while in_word(emu, at)
            && let Some(before) = self.before(emu, at)
            && (before.line == at.line || before.line >= first && emu.wraps(before.line))
            && in_word(emu, before)
        {
            at = before;
        }
        at
    }

    fn word_end(&self, emu: &Emulator, mut at: Spot, last: i64) -> Spot {
        while in_word(emu, at)
            && let Some(after) = self.after(emu, at)
            && (after.line == at.line || after.line <= last && emu.wraps(at.line))
            && in_word(emu, after)
        {
            at = after;
        }
        at
    }

    fn line_start(&self, emu: &Emulator, at: Spot, first: i64) -> Spot {
        let mut line = at.line;
        while line > first && emu.wraps(line - 1) {
            line -= 1;
        }
        Spot { line, col: 0 }
    }

    fn line_end(&self, emu: &Emulator, at: Spot, last: i64) -> Spot {
        let mut line = at.line;
        while line < last && emu.wraps(line) {
            line += 1;
        }
        Spot {
            line,
            col: self.last_col(),
        }
    }
}

/// Whether `c` is part of what is taken as one word: a word, a path or an address.
pub fn is_word(c: char) -> bool {
    c.is_alphanumeric() || "_-./~:@%+#=?&".contains(c)
}

fn in_word(emu: &Emulator, at: Spot) -> bool {
    is_word(emu.cell(at).0)
}

/// Inverts the cells from `from` to `to`, both included, that are in `frame`, whose first row is line `top`.
fn paint(frame: &mut Frame, top: i64, (from, to): (Spot, Spot)) {
    let last = frame.cols.saturating_sub(1);
    for (line, row) in (top..).zip(&mut frame.lines) {
        if line >= from.line && line <= to.line {
            let first = if line == from.line { from.col } else { 0 };
            row.invert(first, if line == to.line { to.col } else { last });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A screen of 4 rows of 20 with the lines `1` to `last` printed and the cursor below them.
    fn numbered(last: u32) -> Emulator {
        let mut emu = Emulator::new(4, 20, 100);
        for i in 1..=last {
            emu.feed(format!("line {i}\r\n").as_bytes());
        }
        emu
    }

    /// The rows as the client sees them, with what is marked in brackets.
    fn seen(marks: &mut Marks, emu: &Emulator) -> Vec<String> {
        let offset = marks.offset(emu);
        let mut frame = emu.frame(offset);
        marks.paint(emu, emu.pushed() as i64 - offset as i64, &mut frame);
        let row = |row: &crate::frame::Row| {
            let text: String = row
                .runs
                .iter()
                .map(|run| match run.attrs.inverse {
                    true => format!("[{}]", run.text),
                    false => run.text.clone(),
                })
                .collect();
            text.trim_end().to_string()
        };
        frame.lines.iter().map(row).collect()
    }

    fn live(emu: &Emulator) -> Marks {
        Marks::new(emu, emu.pushed() as i64, true)
    }

    #[test]
    fn a_search_goes_to_older_and_newer_matches_and_round() {
        let mut emu = numbered(30);
        emu.feed(b"line 3 again");
        let mut marks = live(&emu);
        // The newest in sight first. `line 3` is in `line 30` too.
        assert_eq!(marks.find(&emu, "line 3", true), (1, 3));
        assert_eq!(
            seen(&mut marks, &emu),
            ["line 28", "line 29", "line 30", "[line 3] again"]
        );
        assert_eq!(marks.find(&emu, "line 3", true), (2, 3));
        assert_eq!(seen(&mut marks, &emu)[2], "[line 3]0", "in sight: the view stays");
        // Out of sight: it comes to the middle.
        assert_eq!(marks.find(&emu, "line 3", true), (3, 3));
        assert_eq!(seen(&mut marks, &emu), ["line 1", "line 2", "[line 3]", "line 4"]);
        assert_eq!(marks.find(&emu, "line 3", true), (1, 3), "round");
        assert_eq!(marks.find(&emu, "line 3", false), (3, 3), "and back");
        assert_eq!(marks.find(&emu, "line 3", false), (2, 3));
    }

    #[test]
    fn a_new_search_starts_from_what_the_view_shows() {
        let emu = numbered(30);
        let mut marks = live(&emu);
        marks.scroll(20);
        assert_eq!(seen(&mut marks, &emu)[0], "line 8");
        // Not the newest of them, which is far below.
        assert_eq!(marks.find(&emu, "line 1", true), (9, 11));
        assert_eq!(seen(&mut marks, &emu), ["line 8", "line 9", "line 10", "[line 1]1"]);
        // Newer: the first from the top of the view on.
        assert_eq!(marks.find(&emu, "line 2", false), (10, 11));
        assert_eq!(seen(&mut marks, &emu)[2], "[line 2]0");
    }

    #[test]
    fn a_search_ignores_case_until_a_capital_is_typed_and_takes_every_character_as_it_is() {
        let mut emu = Emulator::new(4, 40, 100);
        emu.feed(b"Error: a+b (x) [1].*\r\nerror: ab\r\n");
        let mut marks = live(&emu);
        assert_eq!(marks.find(&emu, "error", true).1, 2);
        assert_eq!(marks.find(&emu, "Error", true).1, 1);
        for text in ["a+b", "(x)", "[1]", ".*", "Error: a+b (x) [1].*"] {
            assert_eq!(marks.find(&emu, text, true), (1, 1), "{text}");
        }
        for text in ["a.b", "", "nothing"] {
            assert_eq!(marks.find(&emu, text, true), (0, 0), "{text:?}");
        }
        assert_eq!(
            seen(&mut marks, &emu)[0],
            "Error: a+b (x) [1].*",
            "nothing stays marked"
        );
    }

    #[test]
    fn a_match_over_a_wrapped_line_is_marked_whole() {
        let mut emu = Emulator::new(4, 6, 100);
        emu.feed("abcdefgh\r\n漢字".as_bytes());
        let mut marks = live(&emu);
        assert_eq!(marks.find(&emu, "efgh", true), (1, 1));
        assert_eq!(seen(&mut marks, &emu)[..2], ["abcd[ef]", "[gh]"]);
        assert_eq!(marks.find(&emu, "字", true), (1, 1));
        assert_eq!(seen(&mut marks, &emu)[2], "漢[字]");
    }

    #[test]
    fn a_view_with_marks_stays_on_its_text_while_the_program_prints() {
        let mut emu = numbered(10);
        let mut marks = live(&emu);
        marks.find(&emu, "line 9", true);
        let was = seen(&mut marks, &emu);
        for _ in 0..50 {
            emu.feed(b"more\r\n");
        }
        // The row that was empty has something now, and the text above it has not moved.
        assert_eq!(seen(&mut marks, &emu)[..3], was[..3]);
        assert_eq!(marks.offset(&emu), 50);
        // Steps are cut at both ends.
        marks.scroll(i32::MIN);
        assert_eq!(marks.offset(&emu), 0);
        marks.scroll(i32::MAX);
        assert_eq!(marks.offset(&emu), emu.history());
        marks.scroll(-1);
        assert_eq!(marks.offset(&emu), emu.history() - 1);
    }

    #[test]
    fn marks_do_not_outlive_the_screen_they_were_made_on() {
        let mut emu = numbered(10);
        let marks = live(&emu);
        emu.feed(b"printed");
        assert!(!marks.stale(&emu));
        emu.feed(b"\x1b[?1049h");
        assert!(marks.stale(&emu));
        emu.feed(b"\x1b[?1049l");
        assert!(!marks.stale(&emu));
        emu.resize(4, 30);
        assert!(marks.stale(&emu));
    }

    /// A wrapped line, a path and a prompt, on a screen of 4 rows of 12 with history above.
    fn prose() -> Emulator {
        let mut emu = Emulator::new(4, 12, 100);
        emu.feed(b"first line\r\none two\r\nabcdefghijklmnop qr\r\nsee a/b.rs:3\r\n$ ");
        emu
    }

    /// The row and column of the cursor on screen.
    fn cursor(marks: &mut Marks, emu: &Emulator) -> Option<(u16, u16)> {
        let offset = marks.offset(emu);
        let mut frame = emu.frame(offset);
        marks.paint(emu, emu.pushed() as i64 - offset as i64, &mut frame);
        frame.cursor
    }

    #[test]
    fn the_cursor_starts_on_the_programs_and_walks_the_text() {
        use Motion::*;
        let emu = prose();
        let mut marks = live(&emu);
        marks.cursor(&emu);
        assert_eq!(cursor(&mut marks, &emu), Some((3, 2)));
        let mut go = |motion| {
            marks.motion(&emu, motion);
            cursor(&mut marks, &emu)
        };
        assert_eq!(go(Left), Some((3, 1)));
        assert_eq!(go(Up), Some((2, 1)));
        assert_eq!(go(LineStart), Some((2, 0)));
        assert_eq!(go(WordNext), Some((2, 4)), "the path is one word");
        assert_eq!(go(WordBack), Some((2, 0)));
        assert_eq!(go(WordBack), Some((1, 5)), "`qr`, at the end of the line before");
        assert_eq!(go(LineStart), Some((0, 0)), "the start of the wrapped line");
        assert_eq!(go(LineEnd), Some((1, 6)), "and its end");
        assert_eq!(go(Right), Some((1, 7)));
        assert_eq!(go(Top), Some((0, 0)));
        assert_eq!(go(Up), Some((0, 0)), "there is nothing above");
        assert_eq!(go(PageDown), Some((3, 0)));
        assert_eq!(go(Bottom), Some((3, 0)));
        assert_eq!(go(Down), Some((3, 0)));
    }

    #[test]
    fn what_the_keys_select_is_marked_and_copied_with_wrapped_lines_joined() {
        let emu = prose();
        let mut marks = live(&emu);
        marks.cursor(&emu);
        for _ in 0..3 {
            marks.motion(&emu, Motion::Up);
        }
        // Nothing selected: the line of the cursor, whole.
        assert_eq!(marks.copy(&emu), ("abcdefghijklmnop qr".into(), false));
        marks.motion(&emu, Motion::LineStart);
        marks.motion(&emu, Motion::Right);
        marks.select(&emu, false);
        marks.motion(&emu, Motion::Down);
        marks.motion(&emu, Motion::Right);
        assert_eq!(marks.copy(&emu).0, "bcdefghijklmno");
        assert_eq!(seen(&mut marks, &emu)[..2], ["a[bcdefghijkl]", "[mno]p qr"]);
        marks.select(&emu, true);
        assert_eq!(marks.copy(&emu).0, "abcdefghijklmnop qr", "by lines now");
        marks.motion(&emu, Motion::Down);
        assert_eq!(marks.copy(&emu).0, "abcdefghijklmnop qr\nsee a/b.rs:3");
        marks.unselect();
        assert_eq!(marks.copy(&emu).0, "see a/b.rs:3");
        // Selecting by lines twice stops it too.
        marks.select(&emu, true);
        marks.select(&emu, true);
        assert!(!seen(&mut marks, &emu).concat().contains('['));
    }

    #[test]
    fn the_mouse_selects_cells_words_and_lines() {
        let emu = prose();
        let mut marks = live(&emu);
        let mut pick = |from: (u16, u16), to: (i32, u16), unit| {
            marks.press(&emu, from.0, from.1, unit);
            marks.drag(&emu, to.0, to.1);
            marks.copy(&emu).0
        };
        assert_eq!(pick((2, 4), (2, 6), PickUnit::Cell), "a/b");
        assert_eq!(pick((2, 6), (2, 4), PickUnit::Cell), "a/b", "backwards");
        assert_eq!(pick((2, 8), (2, 8), PickUnit::Word), "a/b.rs:3");
        assert_eq!(
            pick((0, 3), (0, 3), PickUnit::Word),
            "abcdefghijklmnop",
            "over the wrap"
        );
        assert_eq!(
            pick((1, 1), (2, 0), PickUnit::Line),
            "abcdefghijklmnop qr\nsee a/b.rs:3"
        );
        assert_eq!(
            pick((2, 0), (3, 99), PickUnit::Cell),
            "see a/b.rs:3\n$",
            "no blanks at the end"
        );
    }

    #[test]
    fn a_drag_past_the_view_moves_it_and_copies_from_the_history() {
        let emu = numbered(30);
        let mut marks = live(&emu);
        marks.press(&emu, 1, 6, PickUnit::Cell);
        marks.drag(&emu, -3, 5);
        assert_eq!(marks.offset(&emu), 3);
        assert_eq!(marks.copy(&emu).0, "25\nline 26\nline 27\nline 28\nline 29");
        marks.drag(&emu, 99, 0);
        assert_eq!(marks.offset(&emu), 0);
    }

    #[test]
    fn the_mouse_lets_the_view_go_and_the_keys_hold_it() {
        let mut emu = numbered(30);
        let mut marks = live(&emu);
        marks.press(&emu, 0, 0, PickUnit::Line);
        emu.feed(b"more\r\n");
        assert_eq!(marks.offset(&emu), 1, "held while the button is down");
        assert_eq!(marks.release(&emu), Some(0), "and back to the live screen");
        assert!(!marks.held());
        // Scrolled back, it stays where it is.
        let mut marks = Marks::new(&emu, emu.pushed() as i64 - 5, false);
        marks.press(&emu, 0, 0, PickUnit::Line);
        assert_eq!(marks.release(&emu), Some(5));
        marks.cursor(&emu);
        assert_eq!(marks.release(&emu), None);
        assert!(marks.held());
    }

    #[test]
    fn a_cursor_takes_the_match_of_a_search_over_and_moves_with_the_next() {
        let emu = numbered(30);
        let mut marks = live(&emu);
        marks.find(&emu, "line 2", true);
        marks.cursor(&emu);
        assert_eq!(seen(&mut marks, &emu)[2], "line 30", "no match is marked any more");
        assert_eq!(cursor(&mut marks, &emu), Some((1, 0)));
        marks.find(&emu, "ne 2", true);
        assert_eq!(cursor(&mut marks, &emu), Some((0, 2)));
    }

    #[test]
    fn a_match_that_is_being_selected_up_to_is_not_marked_a_second_time() {
        let mut emu = Emulator::new(2, 20, 10);
        emu.feed(b"foo bar baz");
        let mut marks = live(&emu);
        marks.cursor(&emu);
        marks.motion(&emu, Motion::LineStart);
        marks.select(&emu, false);
        marks.find(&emu, "baz", true);
        assert_eq!(marks.copy(&emu).0, "foo bar b");
        assert_eq!(seen(&mut marks, &emu)[0], "[foo bar b]az");
        marks.unselect();
        assert_eq!(
            seen(&mut marks, &emu)[0],
            "foo bar [baz]",
            "marked again with nothing selected"
        );
    }

    #[test]
    fn a_wide_character_is_one_step_and_is_selected_whole() {
        let mut emu = Emulator::new(2, 10, 10);
        emu.feed("a漢字b".as_bytes());
        let mut marks = live(&emu);
        marks.cursor(&emu);
        marks.motion(&emu, Motion::LineStart);
        marks.motion(&emu, Motion::Right);
        marks.select(&emu, false);
        marks.motion(&emu, Motion::Right);
        assert_eq!(cursor(&mut marks, &emu), Some((0, 3)));
        assert_eq!(marks.copy(&emu).0, "漢字");
        marks.motion(&emu, Motion::Left);
        assert_eq!(cursor(&mut marks, &emu), Some((0, 1)));
        assert_eq!(seen(&mut marks, &emu)[0], "a[漢]字b");
    }

    #[test]
    fn what_is_copied_has_no_control_characters_and_a_bound() {
        let mut emu = Emulator::new(2, 1000, 2000);
        emu.feed(&b"x".repeat(1000 * 1200));
        let (first, last) = emu.lines();
        let (from, to) = (Spot { line: first, col: 0 }, Spot { line: last, col: 999 });
        let (text, cut) = emu.text(from, to);
        assert!(cut && text.len() == crate::emu::PICK_MAX);
        let mut emu = Emulator::new(2, 10, 10);
        emu.feed(b"a\tb");
        let at = |col| Spot { line: 0, col };
        assert_eq!(emu.text(at(0), at(9)), ("a\tb".into(), false));
    }

    #[test]
    fn what_has_left_a_full_history_is_left_out_of_a_copy_and_said() {
        let mut emu = Emulator::new(2, 20, 3);
        for i in 1..=10 {
            emu.feed(format!("line {i}\r\n").as_bytes());
        }
        let mut marks = live(&emu);
        marks.cursor(&emu);
        marks.motion(&emu, Motion::Top);
        marks.select(&emu, false);
        marks.motion(&emu, Motion::Bottom);
        marks.motion(&emu, Motion::Up);
        marks.motion(&emu, Motion::LineEnd);
        assert_eq!(marks.copy(&emu), ("line 7\nline 8\nline 9\nline 10".into(), false));
        emu.feed(b"one more\r\n");
        assert_eq!(marks.copy(&emu), ("line 8\nline 9\nline 10".into(), true));
        for i in 1..=10 {
            emu.feed(format!("later {i}\r\n").as_bytes());
        }
        assert_eq!(marks.copy(&emu), (String::new(), false), "nothing of it is left");
    }

    #[test]
    fn a_step_to_the_next_match_searches_anew_only_when_the_text_has_changed() {
        let mut emu = numbered(30);
        let mut marks = live(&emu);
        assert_eq!(marks.find(&emu, "line 3", true), (1, 2));
        let found = |marks: &Marks| marks.search.as_ref().map(|search| search.found.as_ptr());
        let kept = found(&marks);
        assert_eq!(marks.find(&emu, "line 3", true), (2, 2));
        assert_eq!(marks.find(&emu, "line 3", false), (1, 2));
        assert_eq!(found(&marks), kept);
        emu.feed(b"line 3 again");
        assert_eq!(marks.find(&emu, "line 3", false), (1, 3), "the new one is found");
        emu.resize(4, 30);
        emu.resize(4, 20);
        let kept = found(&marks);
        marks.find(&emu, "line 3", true);
        assert_ne!(found(&marks), kept, "the lines were wrapped again");
    }

    #[test]
    fn the_ends_of_a_word_and_of_a_line_are_looked_for_no_further_than_asked() {
        // One wrapped line of one word, far longer than the screen.
        let mut emu = Emulator::new(2, 10, 100);
        emu.feed(&[b'x'; 200]);
        let marks = live(&emu);
        let (first, last) = emu.lines();
        let at = Spot {
            line: first + 9,
            col: 3,
        };
        let spot = |line, col| Spot { line, col };
        for unit in [PickUnit::Word, PickUnit::Line] {
            let near = (at.line - 1, at.line + 1);
            assert_eq!(
                marks.range(&emu, at, at, unit, near),
                (spot(near.0, 0), spot(near.1, 9))
            );
            let whole = marks.range(&emu, at, at, unit, (first, last));
            assert_eq!(whole, (spot(first, 0), spot(last, 9)));
        }
    }
}
