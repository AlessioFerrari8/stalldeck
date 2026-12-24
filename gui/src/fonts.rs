//! From a piece of text to the pixels of its cell: which font has it, and how it looks at this size.
//!
//! The fonts come from fontconfig, through its own `fc-match`: it knows what the user has set, and what stands
//! in for a character that the font lacks. It is asked once for each character that no font at hand has, so a
//! screen of ordinary text starts it a few times in all.

use crate::boxes;
use anyhow::{Context, Result};
use memmap2::Mmap;
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use swash::scale::image::Content;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::shape::ShapeContext;
use swash::text::Script;
use swash::zeno::{Angle, Format, Transform, Vector};
use swash::{CacheKey, FontRef, GlyphId, Setting, tag_from_bytes};
use unicode_width::UnicodeWidthChar;

/// How a font is told to be bold, in fontconfig's own numbers.
const BOLD: i32 = 200;
/// How many characters that nothing has are looked for. Past that a screen of junk no longer starts a program
/// for each.
const MISSING_MAX: usize = 64;
/// Glyphs kept at most: far more than a deck shows, unless somebody prints all of Unicode.
const GLYPHS_MAX: usize = 8192;

/// The weight and the slant of a text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
}

/// The pixels of a character, as large as the one or two cells it takes.
#[derive(Debug)]
pub enum Glyph {
    Blank,
    /// How opaque each pixel is, for the colour of the text.
    Mask(Vec<u8>),
    /// Colours of its own, with their opacity in the highest byte.
    Colour(Vec<u32>),
}

/// The size of a cell in pixels and what lies where in it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub w: u32,
    pub h: u32,
    /// Rows above the line the letters stand on.
    pub baseline: u32,
    /// How thick lines are.
    pub stroke: u32,
    /// The first row of an underline.
    pub underline: u32,
    /// The first row of a line through the text.
    pub strike: u32,
}

/// One font of a file, with what is to be added when it has no bold or italic of its own.
struct Face {
    path: PathBuf,
    map: Mmap,
    offset: u32,
    key: CacheKey,
    weight: Option<f32>,
    embolden: bool,
    slant: bool,
}

impl Face {
    /// The font that fontconfig finds for `pattern`, for text in `style`.
    fn find(pattern: &str, style: Style) -> Result<Face> {
        let mut pattern = pattern.to_string();
        for (on, word) in [(style.bold, ":bold"), (style.italic, ":italic")] {
            if on {
                pattern.push_str(word);
            }
        }
        let answer = Command::new("fc-match")
            .args(["-f", "%{file}\n%{index}\n%{weight}\n%{slant}", &pattern])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .context("cannot look for fonts: fc-match, of the package fontconfig, does not run")?;
        let answer = String::from_utf8_lossy(&answer.stdout).into_owned();
        let mut lines = answer.lines();
        let path = lines.next().filter(|path| !path.is_empty());
        let path = path.with_context(|| format!("fontconfig has no font for `{pattern}`"))?;
        let mut number = || lines.next().and_then(|n| n.parse::<f32>().ok()).unwrap_or(0.0) as i32;
        let (index, weight, slant) = (number(), number(), number());
        Face::open(Path::new(path), index, style, weight, slant).with_context(|| format!("cannot use the font {path}"))
    }

    fn open(path: &Path, index: i32, style: Style, weight: i32, slant: i32) -> Result<Face> {
        let file = File::open(path)?;
        // SAFETY: a font that is replaced is a new file, by every package manager. One that is cut short in place
        // would end the window, as it would any program that shows it.
        let map = unsafe { Mmap::map(&file)? };
        // The upper half names a style of a variable font.
        let font = FontRef::from_index(&map, (index & 0xffff) as usize).context("it is not a font")?;
        let (offset, key) = (font.offset, font.key);
        let varies = font.variations().any(|axis| axis.tag() == tag_from_bytes(b"wght"));
        let light = weight < BOLD - 20;
        Ok(Face {
            weight: varies.then_some(if style.bold { 700.0 } else { 400.0 }),
            embolden: style.bold && light && !varies,
            slant: style.italic && slant == 0,
            path: path.into(),
            map,
            offset,
            key,
        })
    }

    fn font(&self) -> FontRef<'_> {
        FontRef {
            data: &self.map,
            offset: self.offset,
            key: self.key,
        }
    }

    fn weights(&self) -> impl Iterator<Item = Setting<f32>> + use<> {
        let tag = tag_from_bytes(b"wght");
        self.weight.map(|value| Setting { tag, value }).into_iter()
    }

    /// Whether it has all of `text`, but for the marks that only join or choose.
    fn has(&self, text: &str) -> bool {
        let map = self.font().charmap();
        let joins = |c: char| matches!(c, '\u{200d}' | '\u{fe0e}' | '\u{fe0f}');
        text.chars().all(|c| joins(c) || map.map(c) != 0)
    }

    fn advance(&self, glyph: GlyphId, size: f32) -> f32 {
        self.font().glyph_metrics(&[]).scale(size).advance_width(glyph)
    }
}

/// The fonts at one size, and the glyphs drawn from them so far.
pub struct Fonts {
    family: String,
    size: f32,
    pub cell: Cell,
    faces: Vec<Face>,
    /// The place in `faces` of the user's font in each of the four styles, once it was needed.
    own: [Option<usize>; 4],
    /// Of those that stand in for it, one list for characters of one cell and one for those of two: the fonts of
    /// the latter have many of the former, drawn as wide.
    others: [Vec<usize>; 2],
    /// Characters that no font has.
    missing: Vec<char>,
    glyphs: [HashMap<Box<str>, Glyph>; 8],
    scale: ScaleContext,
    shape: ShapeContext,
}

impl Fonts {
    /// The fonts of `family`, a name for fontconfig, with letters of `size` pixels.
    pub fn open(family: &str, size: f32) -> Result<Fonts> {
        let face = Face::find(family, Style::default())?;
        let cell = measure(&face, size);
        Ok(Fonts {
            family: family.into(),
            size,
            cell,
            faces: vec![face],
            own: [Some(0), None, None, None],
            others: [Vec::new(), Vec::new()],
            missing: Vec::new(),
            glyphs: Default::default(),
            scale: ScaleContext::new(),
            shape: ShapeContext::new(),
        })
    }

    /// The same fonts at another size.
    pub fn resize(&mut self, size: f32) {
        self.size = size;
        self.cell = measure(&self.faces[0], size);
        self.glyphs = Default::default();
    }

    /// What `text`, the content of a cell, looks like in `style` over one cell or, when it is `wide`, two.
    pub fn glyph(&mut self, text: &str, style: Style, wide: bool) -> &Glyph {
        let place = usize::from(style.bold) + 2 * usize::from(style.italic) + 4 * usize::from(wide);
        if !self.glyphs[place].contains_key(text) {
            if self.glyphs.iter().map(HashMap::len).sum::<usize>() >= GLYPHS_MAX {
                self.glyphs = Default::default();
            }
            let glyph = self.draw(text, style, wide);
            self.glyphs[place].insert(text.into(), glyph);
        }
        &self.glyphs[place][text]
    }

    fn draw(&mut self, text: &str, style: Style, wide: bool) -> Glyph {
        let mut chars = text.chars();
        let Some(first) = chars.next().filter(|c| !c.is_whitespace() && !c.is_control()) else {
            return Glyph::Blank;
        };
        let w = self.cell.w * (1 + u32::from(wide));
        if chars.next().is_none()
            && let Some(mask) = boxes::draw(first, w, self.cell.h, self.cell.stroke)
        {
            return Glyph::Mask(mask);
        }
        match self.face(text, first, style, wide) {
            Some(face) => self.render(face, text, w),
            // Something is there that cannot be shown.
            None => Glyph::Mask(frame(w, self.cell.h, self.cell.stroke)),
        }
    }

    /// The font to draw `text` with: the user's own when it has it.
    fn face(&mut self, text: &str, first: char, style: Style, wide: bool) -> Option<usize> {
        let picture = wide && is_picture(text, first);
        if !picture && let Some(own) = self.own_face(style).filter(|&own| self.faces[own].has(text)) {
            return Some(own);
        }
        let list = usize::from(wide);
        // Of two fonts at hand the one in colour is for pictures alone: many of them are also plain symbols.
        let pictures = picture || u32::from(first) >= 0x1f000;
        let known = |&&i: &&usize| self.faces[i].has(text) && is_coloured(&self.faces[i]) == pictures;
        if let Some(&known) = self.others[list].iter().find(known) {
            return Some(known);
        }
        if self.missing.contains(&first) || self.missing.len() >= MISSING_MAX {
            return None;
        }
        let families: &[&str] = if picture {
            &["emoji", "monospace"]
        } else {
            &["monospace"]
        };
        for family in families {
            let pattern = format!("{family}:charset={:x}", u32::from(first));
            let Ok(face) = Face::find(&pattern, Style::default()) else {
                continue;
            };
            // It answers with the nearest, which need not have it.
            if face.has(&text[..first.len_utf8()]) {
                let same = |&i: &usize| self.faces[i].path == face.path && self.faces[i].offset == face.offset;
                let found = self.others[list].iter().copied().find(same).unwrap_or_else(|| {
                    self.faces.push(face);
                    self.others[list].push(self.faces.len() - 1);
                    self.faces.len() - 1
                });
                return Some(found);
            }
        }
        self.missing.push(first);
        None
    }

    /// The user's font in `style`, or as it is when that is not to be had.
    fn own_face(&mut self, style: Style) -> Option<usize> {
        let place = usize::from(style.bold) + 2 * usize::from(style.italic);
        if self.own[place].is_none() {
            let face = Face::find(&self.family, style).ok();
            self.own[place] = Some(face.map_or(0, |face| {
                self.faces.push(face);
                self.faces.len() - 1
            }));
        }
        self.own[place]
    }

    /// Draws `text` with one font into a box of `w` pixels and the height of the cell.
    fn render(&mut self, face: usize, text: &str, w: u32) -> Glyph {
        let own = self.own.contains(&Some(face));
        let face = &self.faces[face];
        let glyphs = shaped(&mut self.shape, face, text, self.size);
        let advance = glyphs.last().map_or(0.0, |&(id, x, _)| x + face.advance(id, self.size));
        // A font that stands in for another can be wider than the cell: it is made to fit.
        let fits = w as f32 / advance.max(1.0);
        let size = if own || fits >= 1.0 {
            self.size
        } else {
            self.size * fits
        };
        let shrunk = size / self.size;
        let aside = if own {
            0.0
        } else {
            ((w as f32 - advance * shrunk) / 2.0).max(0.0)
        };

        let mut scaler = self
            .scale
            .builder(face.font())
            .size(size)
            .hint(true)
            .variations(face.weights())
            .build();
        let sources = [
            Source::ColorOutline(0),
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Outline,
        ];
        let mut render = Render::new(&sources);
        render.format(Format::Alpha);
        if face.embolden {
            render.embolden(size / 40.0);
        }
        if face.slant {
            render.transform(Some(Transform::skew(Angle::from_degrees(14.0), Angle::ZERO)));
        }
        let h = self.cell.h;
        let mut canvas = Canvas::new(w, h);
        for (id, x, y) in glyphs {
            let at = aside + x * shrunk;
            render.offset(Vector::new(at.fract(), 0.0));
            let Some(image) = render.render(&mut scaler, id) else {
                continue;
            };
            let place = image.placement;
            let (left, top) = (
                at.floor() as i32 + place.left,
                self.cell.baseline as i32 - place.top - y as i32,
            );
            match image.content {
                Content::Color => canvas.picture(&image.data, place.width, place.height),
                _ => canvas.mask(&image.data, place.width, (left, top)),
            }
        }
        canvas.done()
    }
}

/// The glyphs of `text` in `face`, and where each begins.
fn shaped(context: &mut ShapeContext, face: &Face, text: &str, size: f32) -> Vec<(GlyphId, f32, f32)> {
    let mut chars = text.chars();
    if let (Some(only), None) = (chars.next(), chars.next()) {
        return vec![(face.font().charmap().map(only), 0.0, 0.0)];
    }
    let mut shaper = context
        .builder(face.font())
        .script(Script::Latin)
        .size(size)
        .variations(face.weights())
        .build();
    shaper.add_str(text);
    let (mut glyphs, mut pen) = (Vec::new(), 0.0);
    shaper.shape_with(|cluster| {
        for glyph in cluster.glyphs {
            if glyph.id != 0 {
                glyphs.push((glyph.id, pen + glyph.x, glyph.y));
            }
            pen += glyph.advance;
        }
    });
    glyphs
}

/// Whether `text` is one of the pictures that come in colour, and not a character of a script.
fn is_picture(text: &str, first: char) -> bool {
    text.contains('\u{fe0f}') || matches!(u32::from(first), 0x1f000.. | 0x2300..0x2c00) && first.width() == Some(2)
}

fn is_coloured(face: &Face) -> bool {
    face.font().color_strikes().next().is_some() || face.font().table(tag_from_bytes(b"COLR")).is_some()
}

/// The cell of a font: as wide as its digits, so that all lines up, and as high as it wants its lines.
fn measure(face: &Face, size: f32) -> Cell {
    let metrics = face.font().metrics(&[]).scale(size);
    let digit = face.font().charmap().map('0');
    let advance = face.advance(digit, size);
    let w = (advance.round() as u32).max(2);
    let h = ((metrics.ascent + metrics.descent + metrics.leading).ceil() as u32).max(4);
    let baseline = (metrics.ascent + metrics.leading / 2.0).round() as u32;
    let stroke = (metrics.stroke_size.round() as u32).max(1);
    // Old fonts do not say how high their small letters are.
    let x_height = if metrics.x_height > 0.0 {
        metrics.x_height
    } else {
        size / 2.0
    };
    let below = (-metrics.underline_offset).max(1.0).round() as u32;
    Cell {
        w,
        h,
        baseline,
        stroke,
        underline: (baseline + below).min(h - stroke.min(h)),
        strike: baseline.saturating_sub((x_height / 2.0).round() as u32),
    }
}

/// The empty box that stands for what cannot be shown.
fn frame(w: u32, h: u32, stroke: u32) -> Vec<u8> {
    let (left, top) = (w / 8, h / 6);
    let inside = |x: u32, y: u32, by: u32| x >= left + by && x + left + by < w && y >= top + by && y + top + by < h;
    let pixels = (0..w * h).map(|i| (i % w, i / w));
    pixels
        .map(|(x, y)| {
            if inside(x, y, 0) && !inside(x, y, stroke) {
                150
            } else {
                0
            }
        })
        .collect()
}

/// Where the images of a cell's glyphs come together.
struct Canvas {
    w: u32,
    h: u32,
    glyph: Glyph,
}

impl Canvas {
    fn new(w: u32, h: u32) -> Canvas {
        let glyph = Glyph::Blank;
        Canvas { w, h, glyph }
    }

    /// Lays a mask down with its corner at `(left, top)`. What does not fit is cut.
    fn mask(&mut self, data: &[u8], width: u32, (left, top): (i32, i32)) {
        if !matches!(self.glyph, Glyph::Mask(_)) {
            self.glyph = Glyph::Mask(vec![0; (self.w * self.h) as usize]);
        }
        let Glyph::Mask(mask) = &mut self.glyph else {
            return;
        };
        for (row, line) in data.chunks(width.max(1) as usize).enumerate() {
            let y = top + row as i32;
            for (column, &alpha) in line.iter().enumerate() {
                let x = left + column as i32;
                if (0..self.w as i32).contains(&x) && (0..self.h as i32).contains(&y) {
                    let pixel = &mut mask[(y as u32 * self.w + x as u32) as usize];
                    *pixel = alpha.max(*pixel);
                }
            }
        }
    }

    /// Fits a picture of red, green, blue and opacity into the middle of the box.
    fn picture(&mut self, data: &[u8], width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let fit = (self.w as f32 / width as f32).min(self.h as f32 / height as f32);
        let (w, h) = (width as f32 * fit, height as f32 * fit);
        let (left, top) = ((self.w as f32 - w) / 2.0, (self.h as f32 - h) / 2.0);
        // Of the picture's pixels in one of the cell's, from a to b.
        let span = |at: u32, first: f32, max: u32| {
            let from = ((at as f32 - first) / fit).max(0.0);
            let to = ((at as f32 + 1.0 - first) / fit).min(max as f32);
            (from as u32, (to.ceil() as u32).min(max))
        };
        let mut pixels = vec![0; (self.w * self.h) as usize];
        for y in 0..self.h {
            let (y0, y1) = span(y, top, height);
            for x in 0..self.w {
                let (x0, x1) = span(x, left, width);
                let (mut sum, mut count) = ([0u32; 4], 0);
                for (sy, sx) in (y0..y1).flat_map(|sy| (x0..x1).map(move |sx| (sy, sx))) {
                    let at = ((sy * width + sx) * 4) as usize;
                    let alpha = u32::from(data[at + 3]);
                    for (sum, &part) in sum.iter_mut().zip(&data[at..at + 3]) {
                        *sum += u32::from(part) * alpha;
                    }
                    sum[3] += alpha;
                    count += 1;
                }
                if sum[3] > 0 {
                    let part = |i: usize| (sum[i] / sum[3]) as u8;
                    let alpha = (sum[3] / count) as u8;
                    pixels[(y * self.w + x) as usize] = u32::from_be_bytes([alpha, part(0), part(1), part(2)]);
                }
            }
        }
        self.glyph = Glyph::Colour(pixels);
    }

    fn done(self) -> Glyph {
        self.glyph
    }
}

/// What GNOME is set to: the family and the size in points of its monospace font, and how much larger than
/// drawn all text is to be. fontconfig's own choice at 11 points where there is no such setting.
pub fn preferred() -> (String, f32) {
    let ask = |key: &str| {
        let mut command = Command::new("gsettings");
        command.args(["get", "org.gnome.desktop.interface", key]);
        let answer = command.stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        String::from_utf8(answer.stdout).ok()
    };
    let (family, points) = ask("monospace-font-name")
        .as_deref()
        .and_then(family_and_size)
        .unwrap_or_else(fallback);
    let larger = ask("text-scaling-factor").and_then(|factor| factor.trim().parse::<f32>().ok());
    let larger = larger.filter(|factor| (0.5..=3.0).contains(factor)).unwrap_or(1.0);
    (family, points * larger)
}

fn fallback() -> (String, f32) {
    ("monospace".into(), 11.0)
}

/// `'Ubuntu Sans Mono 11'` in its two parts. The name keeps no character that means something to fontconfig.
fn family_and_size(setting: &str) -> Option<(String, f32)> {
    let setting = setting.trim().trim_matches('\'');
    let (family, size) = setting.rsplit_once(' ')?;
    let size = size.parse().ok().filter(|size| (4.0..=72.0).contains(size))?;
    let family: String = family
        .trim_end_matches(',')
        .chars()
        .filter(|c| !":,=\\-".contains(*c))
        .collect();
    (!family.is_empty()).then_some((family, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fonts() -> Fonts {
        Fonts::open("monospace", 15.0).unwrap()
    }

    fn ink(glyph: &Glyph) -> usize {
        match glyph {
            Glyph::Blank => 0,
            Glyph::Mask(mask) => mask.iter().filter(|a| **a > 0).count(),
            Glyph::Colour(pixels) => pixels.iter().filter(|p| **p >> 24 > 0).count(),
        }
    }

    #[test]
    fn the_setting_of_gnome_is_a_family_and_a_size() {
        assert_eq!(
            family_and_size("'Ubuntu Sans Mono 11'\n"),
            Some(("Ubuntu Sans Mono".into(), 11.0))
        );
        assert_eq!(
            family_and_size("'Adwaita Mono, 10.5'"),
            Some(("Adwaita Mono".into(), 10.5))
        );
        assert_eq!(family_and_size("'x:file=/etc 12'"), Some(("xfile/etc".into(), 12.0)));
        for bad in ["", "''", "'Mono'", "'Mono 0'", "'Mono 900'", "' 11'"] {
            assert_eq!(family_and_size(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_cell_has_room_for_the_font_and_grows_with_it() {
        let mut fonts = fonts();
        let small = fonts.cell;
        assert!(
            small.w >= 7 && small.h > small.w && small.baseline < small.h,
            "{small:?}"
        );
        assert!(small.underline >= small.baseline && small.underline + small.stroke <= small.h);
        assert!(small.strike < small.baseline);
        fonts.resize(30.0);
        assert!(fonts.cell.w >= 2 * small.w - 1 && fonts.cell.h > small.h);
        let pixels = (fonts.cell.w * fonts.cell.h) as usize;
        assert!(matches!(fonts.glyph("a", Style::default(), false), Glyph::Mask(mask) if mask.len() == pixels));
    }

    #[test]
    fn styles_look_different() {
        let mut fonts = fonts();
        let mut of = |bold, italic| match fonts.glyph("n", Style { bold, italic }, false) {
            Glyph::Mask(mask) => mask.clone(),
            other => panic!("{other:?}"),
        };
        let (plain, bold, italic) = (of(false, false), of(true, false), of(false, true));
        let sum = |mask: &[u8]| mask.iter().map(|&a| u32::from(a)).sum::<u32>();
        assert!(sum(&bold) > sum(&plain), "bold is darker");
        assert_ne!(plain, italic);
    }

    #[test]
    fn nothing_is_drawn_for_a_space() {
        let mut fonts = fonts();
        for blank in ["", " ", "\u{a0}", "\u{3000}"] {
            assert!(
                matches!(fonts.glyph(blank, Style::default(), false), Glyph::Blank),
                "{blank:?}"
            );
        }
    }

    #[test]
    fn what_no_font_has_is_a_box() {
        let mut fonts = fonts();
        // A private character that no font of a system claims.
        let glyph = fonts.glyph("\u{10fff0}", Style::default(), false);
        assert!(ink(glyph) > 0);
        assert_eq!(fonts.missing, ['\u{10fff0}']);
    }

    #[test]
    fn a_letter_with_a_mark_of_its_own_is_one_glyph() {
        let mut fonts = fonts();
        let plain = ink(fonts.glyph("e", Style::default(), false));
        assert!(ink(fonts.glyph("e\u{301}", Style::default(), false)) > plain);
    }

    #[test]
    fn a_picture_fits_the_box_and_keeps_its_colour() {
        let mut canvas = Canvas::new(4, 2);
        let red = [200, 10, 20, 255].repeat(16 * 16);
        canvas.picture(&red, 16, 16);
        let Glyph::Colour(pixels) = canvas.done() else {
            panic!("it is a picture");
        };
        let red = 0xffc8_0a14;
        assert_eq!(
            pixels,
            [0, red, red, 0, 0, red, red, 0],
            "as high as the box, in the middle"
        );
    }
}
