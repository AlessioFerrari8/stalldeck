//! Lines, blocks and braille dots drawn by code to the size of the cell. A font's own leave gaps between the
//! cells, or do not join at all when they come from another font than the rest.

/// How opaque each pixel of a cell is, row by row.
type Mask = Vec<u8>;

/// The arms of U+2500 to U+257F that are made of straight strokes from the middle to an edge, two bits each:
/// up, right, down, left from the lowest. 1 is light, 2 heavy, 3 double. 0 as a whole: drawn in another way.
#[rustfmt::skip]
const ARMS: [u8; 128] = [
    0x44, 0x88, 0x11, 0x22, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x14, 0x18, 0x24, 0x28,
    0x50, 0x90, 0x60, 0xa0, 0x05, 0x09, 0x06, 0x0a, 0x41, 0x81, 0x42, 0x82, 0x15, 0x19, 0x16, 0x25,
    0x26, 0x1a, 0x29, 0x2a, 0x51, 0x91, 0x52, 0x61, 0x62, 0x92, 0xa1, 0xa2, 0x54, 0x94, 0x58, 0x98,
    0x64, 0xa4, 0x68, 0xa8, 0x45, 0x85, 0x49, 0x89, 0x46, 0x86, 0x4a, 0x8a, 0x55, 0x95, 0x59, 0x99,
    0x56, 0x65, 0x66, 0x96, 0x5a, 0xa5, 0x69, 0x9a, 0xa9, 0xa6, 0x6a, 0xaa, 0x00, 0x00, 0x00, 0x00,
    0xcc, 0x33, 0x1c, 0x34, 0x3c, 0xd0, 0x70, 0xf0, 0x0d, 0x07, 0x0f, 0xc1, 0x43, 0xc3, 0x1d, 0x37,
    0x3f, 0xd1, 0x73, 0xf3, 0xdc, 0x74, 0xfc, 0xcd, 0x47, 0xcf, 0xdd, 0x77, 0xff, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x40, 0x01, 0x04, 0x10, 0x80, 0x02, 0x08, 0x20, 0x48, 0x21, 0x84, 0x12,
];

/// `c` in a cell of `w` by `h` pixels, when it is one of those drawn here. `stroke` is how thick a light line is.
pub fn draw(c: char, w: u32, h: u32, stroke: u32) -> Option<Mask> {
    let mut pen = Pen {
        mask: vec![0; (w * h) as usize],
        w: w as i32,
        h: h as i32,
        light: stroke.max(1) as i32,
    };
    match c {
        '\u{2500}'..='\u{257f}' => pen.line(c),
        '\u{2580}'..='\u{259f}' => pen.block(c),
        // Claude starts the lines of a tool's output with it, and most fonts lack it.
        '⎿' => pen.bracket(),
        '\u{2800}'..='\u{28ff}' => pen.dots(c as u32 - 0x2800),
        _ => return None,
    }
    Some(pen.mask)
}

struct Pen {
    mask: Mask,
    w: i32,
    h: i32,
    light: i32,
}

impl Pen {
    /// Fills the pixels from (`x0`, `y0`) up to, not with, (`x1`, `y1`).
    fn fill(&mut self, (x0, y0): (i32, i32), (x1, y1): (i32, i32)) {
        for y in y0.max(0)..y1.min(self.h) {
            for x in x0.max(0)..x1.min(self.w) {
                self.mask[(y * self.w + x) as usize] = 255;
            }
        }
    }

    /// Covers each pixel by how much of it `inside` has, asked at sixteen points of it.
    fn cover(&mut self, inside: impl Fn(f32, f32) -> bool) {
        for y in 0..self.h {
            for x in 0..self.w {
                let points = (0..16).filter(|i| {
                    let (dx, dy) = ((i % 4) as f32, (i / 4) as f32);
                    inside(x as f32 + (dx + 0.5) / 4.0, y as f32 + (dy + 0.5) / 4.0)
                });
                let alpha = (points.count() * 255 / 16) as u8;
                let pixel = &mut self.mask[(y * self.w + x) as usize];
                *pixel = alpha.max(*pixel);
            }
        }
    }

    fn line(&mut self, c: char) {
        match c {
            '┄' => self.dashes(3, false, false),
            '┅' => self.dashes(3, true, false),
            '┆' => self.dashes(3, false, true),
            '┇' => self.dashes(3, true, true),
            '┈' => self.dashes(4, false, false),
            '┉' => self.dashes(4, true, false),
            '┊' => self.dashes(4, false, true),
            '┋' => self.dashes(4, true, true),
            '╌' => self.dashes(2, false, false),
            '╍' => self.dashes(2, true, false),
            '╎' => self.dashes(2, false, true),
            '╏' => self.dashes(2, true, true),
            '╭' => self.arc(1.0, 1.0),
            '╮' => self.arc(-1.0, 1.0),
            '╯' => self.arc(-1.0, -1.0),
            '╰' => self.arc(1.0, -1.0),
            '╱' => self.diagonal(true),
            '╲' => self.diagonal(false),
            '╳' => {
                self.diagonal(true);
                self.diagonal(false);
            }
            _ => self.arms(ARMS[c as usize - 0x2500]),
        }
    }

    /// How thick a line of weight 1 or 2 is.
    fn thickness(&self, weight: u8) -> i32 {
        if weight == 2 { self.light * 2 + 1 } else { self.light }
    }

    fn dashes(&mut self, count: i32, heavy: bool, upright: bool) {
        let thick = self.thickness(1 + u8::from(heavy));
        let (along, across) = if upright { (self.h, self.w) } else { (self.w, self.h) };
        let side = (across - thick) / 2;
        for i in 0..count {
            let (from, to) = (along * i / count, along * (i + 1) / count);
            // The gap is split on both sides, so that the next cell goes on in step.
            let gap = ((to - from) / 3).max(1);
            let (from, to) = (from + gap / 2, to - (gap - gap / 2));
            if upright {
                self.fill((side, from), (side + thick, to));
            } else {
                self.fill((from, side), (to, side + thick));
            }
        }
    }

    /// A quarter of a circle between the middle of the edge at `right` (1 or -1) and that at `down`.
    fn arc(&mut self, right: f32, down: f32) {
        let thick = self.light as f32;
        // The middle of the straight lines that it joins, which lie on whole pixels.
        let cx = ((self.w - self.light) / 2) as f32 + thick / 2.0;
        let cy = ((self.h - self.light) / 2) as f32 + thick / 2.0;
        let r = (self.w as f32 - cx).min(cx).min(cy);
        self.cover(|x, y| {
            // As if it went to the right and down.
            let (x, y) = ((x - cx) * right, (y - cy) * down);
            let off = if x > r && y < r {
                y.abs()
            } else if y > r && x < r {
                x.abs()
            } else if x <= r && y <= r {
                ((x - r).hypot(y - r) - r).abs()
            } else {
                f32::MAX
            };
            off <= thick / 2.0
        });
    }

    fn diagonal(&mut self, rising: bool) {
        let (w, h, thick) = (self.w as f32, self.h as f32, self.light as f32);
        self.cover(|x, y| {
            let x = if rising { w - x } else { x };
            (x * h - y * w).abs() / w.hypot(h) <= thick / 2.0
        });
    }

    fn arms(&mut self, arms: u8) {
        let arm = |i: u8| arms >> (2 * i) & 3;
        for side in 0..4 {
            let weight = arm(side);
            if weight == 0 {
                continue;
            }
            // The two arms at its sides, the one towards the top or the left first, and the one it goes on in.
            let (first, second) = if side % 2 == 0 {
                (arm(3), arm(1))
            } else {
                (arm(0), arm(2))
            };
            let ahead = arm((side + 2) % 4);
            if weight == 3 {
                let gap = self.light + 1;
                self.stroke(side, -gap, self.light, self.start(first, second, ahead));
                self.stroke(side, gap, self.light, self.start(second, first, ahead));
            } else {
                let start = match (first, second) {
                    (3, 3) if ahead == 0 => self.light + 1 - self.light / 2,
                    (3, _) | (_, 3) if ahead == 0 => -(self.light + 1) - self.light / 2,
                    _ => -self.thickness(first.max(second).clamp(1, 2)) / 2,
                };
                self.stroke(side, 0, self.thickness(weight), start);
            }
        }
    }

    /// Where one of the two strokes of a double arm begins, from the middle towards its edge: `near` is the arm
    /// on the side of that stroke, `far` the one across.
    fn start(&self, near: u8, far: u8, ahead: u8) -> i32 {
        let gap = self.light + 1;
        let from = match (near, far) {
            (3, _) => gap,
            (0, 3) if ahead == 0 => -gap,
            _ => 0,
        };
        from - self.light / 2
    }

    /// One stroke of the arm towards `side` (0 up, 1 right, 2 down, 3 left), `aside` pixels from the middle of
    /// the cell and `thick` wide, from `start` pixels past the middle to the edge.
    fn stroke(&mut self, side: u8, aside: i32, thick: i32, start: i32) {
        let upright = side.is_multiple_of(2);
        let (along, across) = if upright { (self.h, self.w) } else { (self.w, self.h) };
        let from = (across - thick) / 2 + aside;
        // The light line's own pixels are the middle, for every weight.
        let middle = (along - self.light) / 2 + self.light / 2;
        let (a, b) = if side == 1 || side == 2 {
            (middle + start, along)
        } else {
            (0, middle - start + self.light % 2)
        };
        if upright {
            self.fill((from, a), (from + thick, b));
        } else {
            self.fill((a, from), (b, from + thick));
        }
    }

    fn block(&mut self, c: char) {
        let (w, h) = (self.w, self.h);
        let (fw, fh) = (w as f32, h as f32);
        let eighths = |n: u32| n as f32 / 8.0;
        match c {
            '▀' => self.fill((0, 0), (w, h / 2)),
            '▁'..='█' => {
                // The fraction of a pixel stays: a bar of eighths would jump on a small cell.
                let top = fh * (1.0 - eighths(c as u32 - 0x2580));
                let top = if c == '▄' { (h / 2) as f32 } else { top };
                self.cover(|_, y| y >= top);
            }
            '▉'..='▏' => {
                let right = fw * eighths(0x2590 - c as u32);
                let right = if c == '▌' { (w / 2) as f32 } else { right };
                self.cover(|x, _| x < right);
            }
            '▐' => self.fill((w / 2, 0), (w, h)),
            '░' => self.mask.fill(64),
            '▒' => self.mask.fill(128),
            '▓' => self.mask.fill(191),
            '▔' => self.cover(|_, y| y < fh / 8.0),
            '▕' => self.cover(|x, _| x >= fw * 7.0 / 8.0),
            _ => {
                // The quarters: upper left, upper right, lower left, lower right from the lowest bit.
                const QUARTERS: [u8; 10] = [4, 8, 1, 13, 9, 7, 11, 2, 6, 14];
                let quarters = QUARTERS[c as usize - 0x2596];
                for i in 0..4 {
                    if quarters >> i & 1 == 1 {
                        let (x, y) = (i % 2, i / 2);
                        let edge = |i: i32, size: i32| [0, size / 2, size][i as usize];
                        self.fill((edge(x, w), edge(y, h)), (edge(x + 1, w), edge(y + 1, h)));
                    }
                }
            }
        }
    }

    /// A stroke down from the top, and from its end to the right.
    fn bracket(&mut self) {
        let (left, bottom) = (self.w * 3 / 8, self.h * 5 / 8);
        self.fill((left, 0), (left + self.light, bottom));
        self.fill((left, bottom - self.light), (self.w - self.w / 8, bottom));
    }

    /// The eight dots of a braille pattern.
    fn dots(&mut self, pattern: u32) {
        // Column and row of the dot of each bit.
        const PLACES: [(i32, i32); 8] = [(0, 0), (0, 1), (0, 2), (1, 0), (1, 1), (1, 2), (0, 3), (1, 3)];
        let size = (self.w / 4).min(self.h / 8).max(1);
        for (bit, (column, row)) in PLACES.into_iter().enumerate() {
            if pattern >> bit & 1 == 1 {
                let x = (self.w * (2 * column + 1) - 2 * size + 2) / 4;
                let y = (self.h * (2 * row + 1) - 4 * size + 4) / 8;
                self.fill((x, y), (x + size, y + size));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mask in letters: `#` for full, `+` for part and `.` for none.
    fn seen(c: char, w: u32, h: u32) -> Vec<String> {
        let mask = draw(c, w, h, 1).unwrap();
        let letter = |a: &u8| match a {
            0 => '.',
            255 => '#',
            _ => '+',
        };
        mask.chunks(w as usize)
            .map(|row| row.iter().map(letter).collect())
            .collect()
    }

    fn on(c: char, x: u32, y: u32) -> bool {
        draw(c, 9, 18, 1).unwrap()[(y * 9 + x) as usize] == 255
    }

    #[test]
    fn a_corner_is_two_strokes_that_meet() {
        assert_eq!(seen('┌', 5, 5), [".....", ".....", "..###", "..#..", "..#.."]);
        assert_eq!(seen('┘', 5, 5), ["..#..", "..#..", "###..", ".....", "....."]);
        assert_eq!(seen('┼', 5, 5), ["..#..", "..#..", "#####", "..#..", "..#.."]);
    }

    #[test]
    fn lines_reach_the_edges_where_the_next_cell_goes_on() {
        // The strokes of all that has an arm to a side cross that edge at the same place.
        for (at, &arms) in ARMS.iter().enumerate().filter(|(_, a)| **a != 0) {
            let c = char::from_u32(0x2500 + at as u32).unwrap();
            for (side, (x, y)) in [(4, 0), (8, 8), (4, 17), (0, 8)].into_iter().enumerate() {
                match arms >> (2 * side) & 3 {
                    0 => assert!(!on(c, x, y), "{c} has no arm to {side}"),
                    3 => {
                        let twin = |by: u32| {
                            if side % 2 == 0 {
                                on(c, x + by - 2, y)
                            } else {
                                on(c, x, y + by - 2)
                            }
                        };
                        assert!(twin(0) && !twin(2) && twin(4), "{c} has two strokes to {side}");
                    }
                    _ => assert!(on(c, x, y), "{c} reaches {side}"),
                }
            }
        }
        for c in "╭╮╰╯".chars() {
            let down = matches!(c, '╭' | '╮');
            let right = matches!(c, '╭' | '╰');
            assert_eq!((on(c, 4, 17), on(c, 4, 0)), (down, !down), "{c}");
            assert_eq!((on(c, 8, 8), on(c, 0, 8)), (right, !right), "{c}");
        }
    }

    #[test]
    fn a_double_corner_is_one_corner_in_another() {
        let seen = seen('╔', 9, 9);
        assert_eq!(seen[2], "..#######");
        assert_eq!(seen[6], "..#...###");
        assert_eq!(seen[8], "..#...#..");
    }

    #[test]
    fn blocks_fill_what_their_name_says() {
        assert_eq!(seen('█', 2, 2), ["##", "##"]);
        assert_eq!(seen('▀', 2, 4), ["##", "##", "..", ".."]);
        assert_eq!(seen('▄', 2, 4), ["..", "..", "##", "##"]);
        assert_eq!(seen('▌', 4, 1), ["##.."]);
        assert_eq!(seen('▐', 4, 1), ["..##"]);
        assert_eq!(seen('▂', 1, 8), [".", ".", ".", ".", ".", ".", "#", "#"]);
        assert_eq!(seen('▎', 8, 1), ["##......"]);
        assert_eq!(seen('▚', 2, 2), ["#.", ".#"]);
        assert_eq!(seen('▙', 2, 2), ["#.", "##"]);
        assert_eq!(seen('▟', 2, 2), [".#", "##"]);
    }

    #[test]
    fn a_braille_dot_is_where_its_bit_says() {
        let dots = |c| seen(c, 8, 16).concat().matches('#').count();
        assert_eq!(dots('⠀'), 0);
        assert_eq!(dots('⣿'), 8 * dots('⠁'));
        let first = seen('⠁', 8, 16);
        assert!(
            first[..4].concat().contains('#') && !first[4..].concat().contains('#'),
            "{first:?}"
        );
        assert!(seen('⢀', 8, 16)[12..].iter().any(|row| row[4..].contains('#')));
    }

    #[test]
    fn text_is_left_to_the_fonts() {
        assert!(draw('a', 8, 16, 1).is_none());
        assert!(draw('●', 8, 16, 1).is_none());
    }
}
