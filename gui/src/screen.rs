//! The deck in pixels. It remembers what each cell shows, so that a frame costs what has changed in it.

use crate::colour::{self, CURSOR, GROUND, SELECTED};
use crate::fonts::{self, Fonts, Glyph, Style};
use crate::select::Selection;
use ratatui::backend::{Backend, ClearType, WindowSize};
use ratatui::buffer::{Buffer, Cell, CellDiffOption};
use ratatui::layout::{Position, Rect, Size};
use ratatui::style::Modifier;
use std::convert::Infallible;
use std::rc::Rc;
use unicode_width::UnicodeWidthStr;

/// What ratatui draws to. The cells are taken from the buffer of each whole frame, so of what it is told it
/// keeps only the place of the cursor.
#[derive(Default)]
pub struct Paper {
    pub size: Size,
    /// Shared with whoever draws, since a frame that is looked at keeps hold of this.
    pub cursor: Rc<Cursor>,
}

pub type Cursor = std::cell::Cell<Option<Position>>;

impl Backend for Paper {
    type Error = Infallible;

    fn draw<'a, I: Iterator<Item = (u16, u16, &'a Cell)>>(&mut self, _: I) -> Result<(), Infallible> {
        Ok(())
    }

    fn hide_cursor(&mut self) -> Result<(), Infallible> {
        self.cursor.set(None);
        Ok(())
    }

    fn show_cursor(&mut self) -> Result<(), Infallible> {
        Ok(())
    }

    fn get_cursor_position(&mut self) -> Result<Position, Infallible> {
        Ok(self.cursor.get().unwrap_or_default())
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> Result<(), Infallible> {
        self.cursor.set(Some(position.into()));
        Ok(())
    }

    fn clear(&mut self) -> Result<(), Infallible> {
        Ok(())
    }

    fn clear_region(&mut self, _: ClearType) -> Result<(), Infallible> {
        Ok(())
    }

    fn size(&self) -> Result<Size, Infallible> {
        Ok(self.size)
    }

    fn window_size(&mut self) -> Result<WindowSize, Infallible> {
        let pixels = Size::default();
        Ok(WindowSize {
            columns_rows: self.size,
            pixels,
        })
    }

    fn flush(&mut self) -> Result<(), Infallible> {
        Ok(())
    }
}

/// Where the cells lie in a window: with a margin, so that no text touches its edge, and what is left over around them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grid {
    pub width: u32,
    pub height: u32,
    pub cols: u16,
    pub rows: u16,
    cell: fonts::Cell,
    left: u32,
    top: u32,
}

impl Grid {
    pub fn new(width: u32, height: u32, cell: fonts::Cell) -> Grid {
        // It grows with the text, and so with the scale of the screen.
        let margin = 2 * (cell.h / 3);
        let count = |pixels: u32, cell: u32| (pixels.saturating_sub(margin) / cell).clamp(1, 1000) as u16;
        let (cols, rows) = (count(width, cell.w), count(height, cell.h));
        let rest = |pixels: u32, count: u16, cell: u32| pixels.saturating_sub(u32::from(count) * cell) / 2;
        Grid {
            width,
            height,
            cols,
            rows,
            cell,
            left: rest(width, cols, cell.w),
            top: rest(height, rows, cell.h),
        }
    }

    pub fn size(&self) -> Size {
        Size::new(self.cols, self.rows)
    }

    /// The cell at a place of the window, or the one nearest to it.
    pub fn at(&self, x: f64, y: f64) -> Position {
        let cell = |at: f64, first: u32, size: u32, count: u16| {
            let cell = ((at - f64::from(first)) / f64::from(size)).floor();
            cell.clamp(0.0, f64::from(count - 1)) as u16
        };
        Position::new(
            cell(x, self.left, self.cell.w, self.cols),
            cell(y, self.top, self.cell.h, self.rows),
        )
    }

    /// The pixels of `span` cells from `(x, y)`: from (left, top) up to, not with, (right, bottom).
    fn pixels(&self, x: u16, y: u16, span: u16) -> [u32; 4] {
        let left = self.left + u32::from(x) * self.cell.w;
        let top = self.top + u32::from(y) * self.cell.h;
        let right = left + u32::from(span) * self.cell.w;
        [left, top, right.min(self.width), (top + self.cell.h).min(self.height)]
    }

    /// The same with what is left over beside them, for the background: a bar at an edge fills it.
    fn background(&self, x: u16, y: u16, span: u16) -> [u32; 4] {
        let [mut left, mut top, mut right, mut bottom] = self.pixels(x, y, span);
        if x == 0 {
            left = 0;
        }
        if y == 0 {
            top = 0;
        }
        if x + span >= self.cols {
            right = self.width;
        }
        if y + 1 >= self.rows {
            bottom = self.height;
        }
        [left, top, right, bottom]
    }
}

/// What lies on a cell beside its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mark {
    #[default]
    None,
    Selected,
    /// The cursor, solid while the window has the keyboard.
    Cursor {
        solid: bool,
    },
}

/// The part of the window that changed: left, top, width and height.
pub type Damage = [u32; 4];

#[derive(Default)]
pub struct Screen {
    /// Cells that stay as they are, whatever the frames have there: text that is being selected must not move
    /// from under the mouse. Their marks do change.
    pub hold: Option<Rect>,
    cols: u16,
    cells: Vec<(Cell, Mark)>,
    /// Cells that are not as they were in the frame before.
    fresh: Vec<bool>,
    /// The same of the frame before: a buffer that comes back after two frames lacks both.
    before: Vec<bool>,
}

impl Screen {
    /// Takes a frame, with what `mark` says lies on each cell. Whether anything is to be painted.
    pub fn take(&mut self, frame: &Buffer, mark: impl Fn(Position) -> Mark) -> bool {
        let area = frame.area;
        let count = frame.content.len();
        let other_size = self.cols != area.width || self.cells.len() != count;
        if other_size {
            self.cols = area.width;
            self.cells = vec![Default::default(); count];
            self.before = vec![true; count];
            self.fresh = vec![true; count];
        }
        for (i, (cell, was)) in frame.content.iter().zip(&mut self.cells).enumerate() {
            let at = Position::new(
                (i % usize::from(area.width)) as u16,
                (i / usize::from(area.width)) as u16,
            );
            let mut mark = mark(at);
            let held = !other_size && self.hold.is_some_and(|hold| hold.contains(at));
            if held && mark != Mark::Selected {
                // The cursor as well stays where it was.
                mark = if was.1 == Mark::Selected { Mark::None } else { was.1 };
            }
            let kept;
            let cell = if held {
                kept = was.0.clone();
                &kept
            } else {
                cell
            };
            if was.0 != *cell || was.1 != mark {
                // A wide character reaches over the next cell, before or after the change.
                let wide = is_wide(&was.0) || is_wide(cell);
                self.fresh[i] = true;
                if wide && at.x + 1 < area.width {
                    self.fresh[i + 1] = true;
                }
                *was = (cell.clone(), mark);
            }
        }
        self.fresh.contains(&true)
    }

    /// Has all of it painted anew: the font or the window has another size.
    pub fn forget(&mut self) {
        self.fresh.fill(true);
        self.before.fill(true);
    }

    /// Paints what `pixels` lacks, which shows what was painted `age` frames ago, or nothing of use when that is
    /// 0. Returns what differs from the last frame.
    pub fn paint(&mut self, pixels: &mut [u32], grid: &Grid, fonts: &mut Fonts, age: u8) -> Vec<Damage> {
        let lacks = |i: usize| match age {
            1 => self.fresh[i],
            2 => self.fresh[i] || self.before[i],
            _ => true,
        };
        let cols = usize::from(self.cols);
        let mut damage = Vec::new();
        for (y, row) in self.cells.chunks(cols.max(1)).enumerate() {
            let first = y * cols;
            let y = y as u16;
            let mut x = 0;
            while x < cols {
                let span = self.span(first + x, cols - x);
                if (first + x..first + x + span).any(lacks) {
                    paint_cell(pixels, grid, fonts, (x as u16, y, span as u16), &row[x]);
                }
                x += span;
            }
            let fresh = &self.fresh[first..first + cols];
            if let (Some(from), Some(to)) = (fresh.iter().position(|f| *f), fresh.iter().rposition(|f| *f)) {
                // One more on the left, for the half of a wide character that changed on its right.
                let from = from.saturating_sub(1);
                let [left, top, right, bottom] = grid.background(from as u16, y, (to + 1 - from) as u16);
                damage.push([left, top, right - left, bottom - top]);
            }
        }
        std::mem::swap(&mut self.before, &mut self.fresh);
        self.fresh.fill(false);
        damage
    }

    /// How many cells the one at `i` takes, with `left` to the end of its row.
    fn span(&self, i: usize, left: usize) -> usize {
        if left < 2 {
            return 1;
        }
        let covered = self.cells[i + 1].0.diff_option == CellDiffOption::Skip;
        1 + usize::from(covered || is_wide(&self.cells[i].0))
    }

    /// The text of the cells from `from` to `to`, both included, in the columns of `area`: line by line, without
    /// the blanks at their ends, and with a line that was wrapped in one piece.
    pub fn text(&self, area: Rect, from: Position, to: Position) -> String {
        let mut text = String::new();
        for y in from.y..=to.y {
            let first = if y == from.y { from.x } else { area.x };
            let last = if y == to.y {
                to.x
            } else {
                area.right().saturating_sub(1)
            };
            let mut line = String::new();
            let mut x = first;
            while x <= last && x < self.cols {
                let i = usize::from(y) * usize::from(self.cols) + usize::from(x);
                let Some((cell, _)) = self.cells.get(i) else { break };
                line.push_str(cell.symbol());
                x += self.span(i, usize::from(self.cols - x)) as u16;
            }
            text.push_str(line.trim_end());
            if y < to.y && !self.wraps(area, y) {
                text.push('\n');
            }
        }
        text
    }

    /// Whether row `y` of `area` goes on in the next one. The cells do not say, so it is taken to when the row is
    /// filled to its last column and the next one begins in its first, with what is not a line or a block that
    /// a program draws frames with.
    fn wraps(&self, area: Rect, y: u16) -> bool {
        let written = |x, y| {
            let letter = self.letter(Position::new(x, y));
            !letter.is_whitespace() && !('\u{2500}'..='\u{259f}').contains(&letter)
        };
        let mut last = area.right().saturating_sub(1);
        // A wide character there reaches it from the column before.
        let before = usize::from(y) * usize::from(self.cols) + usize::from(last.saturating_sub(1));
        if last > area.x && self.cells.get(before).is_some_and(|(cell, _)| is_wide(cell)) {
            last -= 1;
        }
        written(last, y) && written(area.x, y + 1)
    }

    /// The text that `selection` has now.
    pub fn chosen(&self, selection: &Selection) -> String {
        let ends = selection.ends(|at| self.letter(at));
        ends.map_or_else(String::new, |(from, to)| self.text(selection.area, from, to))
    }

    /// The first character of the cell at `at`.
    pub fn letter(&self, at: Position) -> char {
        let i = usize::from(at.y) * usize::from(self.cols) + usize::from(at.x);
        let cell = self.cells.get(i);
        cell.and_then(|(cell, _)| cell.symbol().chars().next()).unwrap_or(' ')
    }
}

fn is_wide(cell: &Cell) -> bool {
    let symbol = cell.symbol();
    symbol.len() > 1 && symbol.width() == 2
}

/// Paints one character over the cells it takes.
fn paint_cell(
    pixels: &mut [u32],
    grid: &Grid,
    fonts: &mut Fonts,
    (x, y, span): (u16, u16, u16),
    (cell, mark): &(Cell, Mark),
) {
    let (mut fg, mut bg) = colour::of(cell);
    match mark {
        Mark::Selected => bg = SELECTED,
        Mark::Cursor { solid: true } => (fg, bg) = (GROUND, CURSOR),
        _ => {}
    }
    let mut fill = |[left, top, right, bottom]: [u32; 4], colour: u32| {
        for y in top..bottom.min(grid.height) {
            let row = (y * grid.width) as usize;
            pixels[row + left as usize..row + right.min(grid.width).max(left) as usize].fill(colour);
        }
    };
    let area = grid.pixels(x, y, span);
    if matches!(mark, Mark::Cursor { solid: true }) {
        // Not over the edge of the window.
        fill(grid.background(x, y, span), colour::of(cell).1);
        fill(area, bg);
    } else {
        fill(grid.background(x, y, span), bg);
    }
    let [left, top, right, bottom] = area;
    let metrics = fonts.cell;
    let has = |modifier| cell.modifier.contains(modifier);
    for (on, row) in [
        (has(Modifier::UNDERLINED), metrics.underline),
        (has(Modifier::CROSSED_OUT), metrics.strike),
    ] {
        if on {
            fill([left, top + row, right, top + row + metrics.stroke], fg);
        }
    }
    if *mark == (Mark::Cursor { solid: false }) {
        let s = metrics.stroke;
        for edge in [
            [left, top, right, top + s],
            [left, bottom - s, right, bottom],
            [left, top, left + s, bottom],
            [right - s, top, right, bottom],
        ] {
            fill(edge, CURSOR);
        }
    }

    let style = Style {
        bold: has(Modifier::BOLD),
        italic: has(Modifier::ITALIC),
    };
    let glyph = fonts.glyph(cell.symbol(), style, span == 2);
    let wide = (u32::from(span) * metrics.w) as usize;
    let places = (top..bottom).flat_map(|y| (left..right).map(move |x| (y - top, x - left, y * grid.width + x)));
    match glyph {
        Glyph::Blank => {}
        Glyph::Mask(mask) => {
            for (y, x, at) in places {
                let alpha = mask[y as usize * wide + x as usize];
                if alpha > 0 {
                    let pixel = &mut pixels[at as usize];
                    *pixel = colour::mix(*pixel, fg, alpha);
                }
            }
        }
        Glyph::Colour(picture) => {
            for (y, x, at) in places {
                let over = picture[y as usize * wide + x as usize];
                let pixel = &mut pixels[at as usize];
                *pixel = colour::mix(*pixel, over, (over >> 24) as u8);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    fn fonts() -> Fonts {
        Fonts::open("monospace", 15.0).unwrap()
    }

    /// What every window has beside its cells, each way.
    fn margin(fonts: &Fonts) -> u32 {
        2 * (fonts.cell.h / 3)
    }

    /// A window of exactly `cols` by `rows` cells, and `more` pixels each way.
    fn grid(fonts: &Fonts, cols: u32, rows: u32, more: u32) -> Grid {
        let more = more + margin(fonts);
        Grid::new(fonts.cell.w * cols + more, fonts.cell.h * rows + more, fonts.cell)
    }

    fn plain(_: Position) -> Mark {
        Mark::None
    }

    #[test]
    fn a_place_in_the_window_is_a_cell() {
        let fonts = fonts();
        let grid = grid(&fonts, 10, 4, 5);
        assert_eq!((grid.cols, grid.rows), (10, 4));
        let (w, h) = (f64::from(fonts.cell.w), f64::from(fonts.cell.h));
        let (left, top) = (f64::from(grid.left), f64::from(grid.top));
        assert!(left >= 4.0 && top >= 4.0, "no text touches the edge");
        assert_eq!(grid.at(left, top), Position::new(0, 0));
        assert_eq!(grid.at(left + w - 1.0, top + h - 1.0), Position::new(0, 0));
        assert_eq!(grid.at(left + w, top + h * 1.5), Position::new(1, 1));
        assert_eq!(
            grid.at(0.0, 0.0),
            Position::new(0, 0),
            "the margin belongs to the cell beside it"
        );
        assert_eq!(grid.at(-40.0, 1e6), Position::new(0, 3), "the nearest one outside");
        let tiny = Grid::new(1, 1, fonts.cell);
        assert_eq!((tiny.cols, tiny.rows), (1, 1));
    }

    #[test]
    fn a_painted_cell_has_its_colours_and_its_edge_reaches_the_window() {
        let mut fonts = fonts();
        let grid = grid(&fonts, 2, 1, 6);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 2, 1));
        buffer[(0, 0)]
            .set_symbol("█")
            .set_fg(Color::Rgb(9, 8, 7))
            .set_bg(Color::Rgb(1, 2, 3));
        let mut pixels = vec![0xdead; (grid.width * grid.height) as usize];
        let mut screen = Screen::default();
        assert!(screen.take(&buffer, plain));
        let damage = screen.paint(&mut pixels, &grid, &mut fonts, 0);
        assert_eq!(damage, [[0, 0, grid.width, grid.height]]);
        let at = |x: u32, y: u32| pixels[(y * grid.width + x) as usize];
        assert_eq!(at(0, 0), 0x0001_0203, "what is left over has the background");
        assert_eq!(at(grid.left - 1, grid.top), 0x0001_0203);
        assert_eq!(at(grid.left, grid.top), 0x0009_0807);
        assert_eq!(at(grid.left + fonts.cell.w, grid.top), GROUND);
        assert!(!pixels.contains(&0xdead), "nothing is left out");
    }

    #[test]
    fn only_what_changed_is_painted() {
        let mut fonts = fonts();
        let grid = grid(&fonts, 20, 3, 0);
        let mut buffer = Buffer::empty(Rect::new(0, 0, 20, 3));
        let mut pixels = vec![0; (grid.width * grid.height) as usize];
        let mut screen = Screen::default();
        screen.take(&buffer, plain);
        screen.paint(&mut pixels, &grid, &mut fonts, 0);
        assert!(!screen.take(&buffer, plain), "the same frame again is nothing");
        buffer[(5, 1)].set_symbol("x");
        assert!(screen.take(&buffer, plain));
        pixels.fill(0xdead);
        let damage = screen.paint(&mut pixels, &grid, &mut fonts, 1);
        let (w, h) = (fonts.cell.w, fonts.cell.h);
        assert_eq!(damage, [[grid.left + 4 * w, grid.top + h, 2 * w, h]]);
        assert_eq!(pixels.iter().filter(|p| **p != 0xdead).count() as u32, w * h);

        // The other buffer has not seen that one either.
        buffer[(9, 1)].set_symbol("y");
        assert!(screen.take(&buffer, plain));
        pixels.fill(0xdead);
        screen.paint(&mut pixels, &grid, &mut fonts, 2);
        assert_eq!(pixels.iter().filter(|p| **p != 0xdead).count() as u32, 2 * w * h);
    }

    #[test]
    fn a_wide_character_that_goes_takes_both_halves_along() {
        let mut fonts = fonts();
        let grid = grid(&fonts, 4, 1, 0);
        let area = Rect::new(0, 0, 4, 1);
        let blank = Buffer::empty(area);
        let mut wide = blank.clone();
        wide[(1, 0)].set_symbol("中");
        let mut pixels = vec![0; (grid.width * grid.height) as usize];
        let mut screen = Screen::default();
        screen.take(&wide, plain);
        screen.paint(&mut pixels, &grid, &mut fonts, 0);
        assert!(pixels.iter().any(|p| *p != GROUND));
        screen.take(&blank, plain);
        screen.paint(&mut pixels, &grid, &mut fonts, 1);
        assert!(pixels.iter().all(|p| *p == GROUND), "nothing of it stays");
    }

    #[test]
    fn marks_are_seen() {
        let mut fonts = fonts();
        let grid = grid(&fonts, 3, 1, 0);
        let buffer = Buffer::empty(Rect::new(0, 0, 3, 1));
        let mut pixels = vec![0; (grid.width * grid.height) as usize];
        let mut screen = Screen::default();
        screen.take(&buffer, plain);
        screen.paint(&mut pixels, &grid, &mut fonts, 0);
        let mark = |solid| move |at: Position| if at.x == 1 { Mark::Cursor { solid } } else { Mark::None };
        let count = |pixels: &[u32]| pixels.iter().filter(|p| **p == CURSOR).count() as u32;
        assert!(screen.take(&buffer, mark(true)));
        screen.paint(&mut pixels, &grid, &mut fonts, 1);
        assert_eq!(count(&pixels), fonts.cell.w * fonts.cell.h);
        assert!(screen.take(&buffer, mark(false)));
        screen.paint(&mut pixels, &grid, &mut fonts, 1);
        assert!(
            (1..fonts.cell.w * fonts.cell.h).contains(&count(&pixels)),
            "only its outline"
        );
        assert!(screen.take(&buffer, |_| Mark::Selected));
        screen.paint(&mut pixels, &grid, &mut fonts, 1);
        assert!(pixels.iter().all(|p| *p == SELECTED));
    }

    #[test]
    fn text_is_read_back_from_the_cells() {
        let area = Rect::new(0, 0, 12, 3);
        let mut buffer = Buffer::empty(area);
        for (y, line) in ["│one two  │", "│中文 x   │", "│three    │"].iter().enumerate() {
            buffer.set_string(0, y as u16, line, ratatui::style::Style::new());
        }
        let mut screen = Screen::default();
        screen.take(&buffer, plain);
        let pane = Rect::new(1, 0, 9, 3);
        let text = |from: (u16, u16), to: (u16, u16)| screen.text(pane, from.into(), to.into());
        assert_eq!(text((1, 0), (3, 0)), "one");
        assert_eq!(
            text((5, 0), (4, 1)),
            "two\n中文",
            "without the blanks at the end of a line"
        );
        assert_eq!(text((5, 0), (5, 2)), "two\n中文 x\nthree");
        assert_eq!(screen.letter((2, 0).into()), 'n');
    }

    #[test]
    fn what_is_held_stays_as_it_was_while_the_program_prints() {
        let area = Rect::new(0, 0, 8, 1);
        let frame = |text: &str| {
            let mut buffer = Buffer::empty(area);
            buffer.set_string(0, 0, text, ratatui::style::Style::new());
            buffer
        };
        let pane = Rect::new(1, 0, 6, 1);
        let text = |screen: &Screen| screen.text(area, (0, 0).into(), (7, 0).into());
        let cursor = |at: Position| {
            if at.x == 4 {
                Mark::Cursor { solid: true }
            } else {
                Mark::None
            }
        };
        let mut screen = Screen::default();
        screen.take(&frame("|one   |"), cursor);
        screen.hold = Some(pane);
        let selected = |at: Position| if at.x < 3 { Mark::Selected } else { Mark::None };
        assert!(screen.take(&frame("#two one"), selected), "the marks still move");
        assert_eq!(text(&screen), "#one   e", "and all beside the pane");
        assert_eq!(screen.cells[2].1, Mark::Selected);
        assert_eq!(screen.cells[4].1, Mark::Cursor { solid: true }, "it stays where it was");
        screen.hold = None;
        screen.take(&frame("#two one"), plain);
        assert_eq!(text(&screen), "#two one");
    }

    /// The text of the whole of a pane, `cols` wide, that shows `lines`, without the margin beside it.
    fn read_back(cols: u16, lines: &[&str]) -> String {
        let area = Rect::new(0, 0, cols + 2, lines.len() as u16);
        let mut buffer = Buffer::empty(area);
        for (y, line) in lines.iter().enumerate() {
            buffer.set_string(1, y as u16, line, ratatui::style::Style::new());
        }
        let mut screen = Screen::default();
        screen.take(&buffer, plain);
        let pane = Rect::new(1, 0, cols, area.height);
        screen.text(pane, (1, 0).into(), (cols, area.height - 1).into())
    }

    #[test]
    fn a_line_that_was_wrapped_is_copied_as_one() {
        assert_eq!(
            read_back(10, &["see https:", "//a.test/x", "yz done", "next"]),
            "see https://a.test/xyz done\nnext"
        );
        assert_eq!(
            read_back(7, &["ab 中文", "cd"]),
            "ab 中文cd",
            "a wide character fills it too"
        );
        // One that stops short of the edge ends there, and so does one before a line that is indented or blank.
        assert_eq!(read_back(10, &["short", "lines"]), "short\nlines");
        assert_eq!(
            read_back(5, &["abcde", "  in", "fghij", "", "k"]),
            "abcde\n  in\nfghij\n\nk"
        );
        // A frame or a rule that reaches the edge is no wrapped text.
        assert_eq!(read_back(5, &["│ a │", "│ b │"]), "│ a │\n│ b │");
        assert_eq!(read_back(5, &["─────", "after", "█"]), "─────\nafter\n█");
    }
}
