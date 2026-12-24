//! Text chosen with the mouse, in the cells of one pane.

use ratatui::layout::{Position, Rect};

/// What a click takes at once, by how many there were.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unit {
    Letter,
    Word,
    Line,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    /// The inside of the pane: text beside it does not belong to it.
    pub area: Rect,
    from: Position,
    to: Position,
    unit: Unit,
    /// Whether the button is still down.
    pub held: bool,
    /// What is chosen, as it was when the button came up.
    pub text: String,
}

impl Selection {
    /// Begins at `at` with the click that is number `clicks` in a row.
    pub fn new(area: Rect, at: Position, clicks: u32) -> Selection {
        let unit = [Unit::Letter, Unit::Word, Unit::Line][(clicks.max(1) as usize - 1) % 3];
        Selection {
            area,
            from: at,
            to: at,
            unit,
            held: true,
            text: String::new(),
        }
    }

    /// The mouse is at `at` now, or beside the pane. Whether that changes anything.
    pub fn drag(&mut self, at: Position) -> bool {
        let within = |at: u16, first: u16, size: u16| at.clamp(first, first + size.max(1) - 1);
        let at = Position::new(
            within(at.x, self.area.x, self.area.width),
            within(at.y, self.area.y, self.area.height),
        );
        std::mem::replace(&mut self.to, at) != at
    }

    /// The first and the last cell that are chosen, in the order of reading. `letter` is what a cell shows. A
    /// click alone chooses nothing.
    pub fn ends(&self, letter: impl Fn(Position) -> char) -> Option<(Position, Position)> {
        let ordered = (self.from.y, self.from.x) <= (self.to.y, self.to.x);
        let (mut from, mut to) = if ordered {
            (self.from, self.to)
        } else {
            (self.to, self.from)
        };
        let last = self.area.right().saturating_sub(1);
        match self.unit {
            Unit::Letter if from == to => return None,
            Unit::Letter => {}
            Unit::Line => (from.x, to.x) = (self.area.x, last),
            Unit::Word => {
                let word = |x: u16, y: u16| is_word(letter(Position::new(x, y)));
                if word(from.x, from.y) {
                    while from.x > self.area.x && word(from.x - 1, from.y) {
                        from.x -= 1;
                    }
                }
                if word(to.x, to.y) {
                    while to.x < last && word(to.x + 1, to.y) {
                        to.x += 1;
                    }
                }
            }
        }
        Some((from, to))
    }

    /// Whether the cell at `at` lies between these two.
    pub fn covers(area: Rect, (from, to): (Position, Position), at: Position) -> bool {
        area.contains(at) && ((from.y, from.x)..=(to.y, to.x)).contains(&(at.y, at.x))
    }
}

/// Whether `c` is part of what is chosen by two clicks: a word, a path or an address.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || "_-./~:@%+#=?&".contains(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PANE: Rect = Rect::new(10, 5, 20, 4);

    fn at(x: u16, y: u16) -> Position {
        Position::new(x, y)
    }

    #[test]
    fn a_click_chooses_nothing_and_a_drag_does() {
        let mut drag = Selection::new(PANE, at(12, 6), 1);
        assert_eq!(drag.ends(|_| 'x'), None);
        assert!(!drag.drag(at(12, 6)));
        assert!(drag.drag(at(15, 7)));
        assert_eq!(drag.ends(|_| 'x'), Some((at(12, 6), at(15, 7))));
        drag.drag(at(11, 5));
        assert_eq!(drag.ends(|_| 'x'), Some((at(11, 5), at(12, 6))), "backwards as well");
    }

    #[test]
    fn a_drag_stays_in_its_pane() {
        let mut drag = Selection::new(PANE, at(12, 6), 1);
        drag.drag(at(90, 90));
        assert_eq!(drag.ends(|_| 'x'), Some((at(12, 6), at(29, 8))));
        drag.drag(at(0, 0));
        assert_eq!(drag.ends(|_| 'x'), Some((at(10, 5), at(12, 6))));
    }

    #[test]
    fn whole_lines_are_taken_between_the_ends() {
        let ends = (at(15, 5), at(12, 7));
        let covers = |x, y| Selection::covers(PANE, ends, at(x, y));
        assert!(!covers(14, 5) && covers(15, 5) && covers(29, 5));
        assert!(covers(10, 6) && covers(29, 6) && covers(12, 7) && !covers(13, 7));
        assert!(!covers(30, 6) && !covers(9, 6), "not the pane beside it");
    }

    #[test]
    fn two_clicks_choose_a_word_and_three_a_line() {
        let line = "see src/main.rs (now)";
        let letter = |at: Position| line.chars().nth(usize::from(at.x - PANE.x)).unwrap_or(' ');
        let word = Selection::new(PANE, at(18, 5), 2);
        assert_eq!(word.ends(letter), Some((at(14, 5), at(24, 5))));
        let blank = Selection::new(PANE, at(13, 5), 2);
        assert_eq!(blank.ends(letter), Some((at(13, 5), at(13, 5))));
        let all = Selection::new(PANE, at(18, 5), 3);
        assert_eq!(all.ends(letter), Some((at(10, 5), at(29, 5))));
        assert_eq!(Selection::new(PANE, at(18, 5), 4).unit, Unit::Letter, "and round again");
    }
}
