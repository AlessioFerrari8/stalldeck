//! The marks one client has in its view of a pane: where its search is (spec §8.2). The daemon keeps them,
//! since it alone has the text of the history, and paints them into that client's frames, so that every client
//! draws them without knowing of them.
//!
//! A view with marks stands on its text: what the program prints meanwhile does not move it.

use crate::emu::Emulator;
use crate::frame::Frame;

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
    search: Option<Search>,
}

/// What was searched for, and the match the view is at.
struct Search {
    pattern: String,
    hit: (Spot, Spot),
}

impl Marks {
    /// No mark yet, in a view whose top line is `top`.
    pub fn new(emu: &Emulator, top: i64) -> Marks {
        Marks {
            top,
            shape: emu.shape(),
            search: None,
        }
    }

    /// Whether the screen they were made on is gone: the pane was resized, or its program changed screens.
    pub fn stale(&self, emu: &Emulator) -> bool {
        self.shape != emu.shape()
    }

    /// Moves the view by `by` rows, up into the history when positive. [`Marks::offset`] cuts what goes past
    /// its ends.
    pub fn scroll(&mut self, by: i32) {
        self.top = self.top.saturating_sub(by.into());
    }

    /// Cuts the view to the lines there are, and returns how many rows it is scrolled back.
    pub fn offset(&mut self, emu: &Emulator) -> usize {
        let pushed = emu.pushed() as i64;
        let history = emu.history() as i64;
        let back = pushed.saturating_sub(self.top).clamp(0, history);
        self.top = pushed - back;
        back as usize
    }

    /// Goes to the next match of `pattern` that is older than the one the view is at, or newer, and round at the
    /// ends. A new pattern is looked for from what the view shows. The view moves when the match is not in it.
    /// Returns which match it is, counted from the newest, and how many there are: (0, 0) with none.
    pub fn find(&mut self, emu: &Emulator, pattern: &str, older: bool) -> (u32, u32) {
        let found = emu.find(pattern);
        let rows = self.shape.0 as i64;
        let from = self.search.take().filter(|s| s.pattern == pattern).map(|s| s.hit.0);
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
            self.offset(emu);
        }
        self.search = Some(Search {
            pattern: pattern.to_string(),
            hit,
        });
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        (count(found.len() - at), count(found.len()))
    }

    /// Marks what there is to mark in `frame`, whose first row is line `top`.
    pub fn paint(&self, frame: &mut Frame) {
        if let Some(search) = &self.search {
            paint(frame, self.top, search.hit);
        }
    }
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
        let mut frame = emu.frame(marks.offset(emu));
        marks.paint(&mut frame);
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
        Marks::new(emu, emu.pushed() as i64)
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
}
