//! Colours and small glyph helpers. One place, so the look can change at once.
//!
//! The palette is chosen once at start (`init`) and read everywhere through `t()`. Colours are
//! converted to what the terminal can show (24-bit, the 256-colour cube, or the 16 named
//! colours) when the theme is built, so drawing never has to think about it.

use crate::model::Status;
use ratatui::style::{Color, Modifier, Style};
use std::sync::OnceLock;

/// Kept here so drawing code finds it with the other helpers; it lives in `crate::context`.
pub use crate::context::context_window;

/// Every colour the deck draws with, beside the terminal's own text on its own background. The panes'
/// content keeps the program's colours.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    /// What is there to be looked up, not to be seen first.
    pub muted: Color,
    /// Thin rules, and what cannot be chosen.
    pub faint: Color,
    pub good: Color,
    pub warn: Color,
    pub bad: Color,
    /// The one colour that marks: what has the focus, what is chosen.
    pub accent: Color,
    /// No colours at all: the shapes of the marks and bold text say it instead.
    pub mono: bool,
}

/// The palettes `--theme` offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Palette {
    /// Warm greys with Claude's clay (the default).
    Ember,
    /// Catppuccin Mocha.
    Mocha,
    /// Nord.
    Nord,
    /// No colour: shapes and bold text only.
    Mono,
}

/// How many colours the terminal can show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    Truecolor,
    Ansi256,
    Ansi16,
}

type Rgb = (u8, u8, u8);

/// A palette as 24-bit values, in the order of the `Theme` fields.
struct Spec {
    muted: Rgb,
    faint: Rgb,
    good: Rgb,
    warn: Rgb,
    bad: Rgb,
    accent: Rgb,
    /// The accent among the 16 named colours.
    accent16: Color,
}

const EMBER: Spec = Spec {
    muted: (0x8a, 0x8f, 0x98),
    faint: (0x4a, 0x4f, 0x58),
    good: (0x7e, 0xe0, 0xa1),
    warn: (0xff, 0xb4, 0x54),
    bad: (0xff, 0x6b, 0x6b),
    accent: (0xd9, 0x77, 0x57),
    accent16: Color::LightRed,
};

/// Catppuccin Mocha: overlay1, surface2, green, peach, red, mauve.
const MOCHA: Spec = Spec {
    muted: (0x7f, 0x84, 0x9c),
    faint: (0x58, 0x5b, 0x70),
    good: (0xa6, 0xe3, 0xa1),
    warn: (0xfa, 0xb3, 0x87),
    bad: (0xf3, 0x8b, 0xa8),
    accent: (0xcb, 0xa6, 0xf7),
    accent16: Color::LightMagenta,
};

/// Nord: a lighter nord3 for muted text, nord3, aurora for the states, nord8 (frost).
const NORD: Spec = Spec {
    muted: (0x81, 0x8b, 0x9f),
    faint: (0x4c, 0x56, 0x6a),
    good: (0xa3, 0xbe, 0x8c),
    warn: (0xeb, 0xcb, 0x8b),
    bad: (0xbf, 0x61, 0x6a),
    accent: (0x88, 0xc0, 0xd0),
    accent16: Color::LightCyan,
};

impl Theme {
    /// The palette `p`, in colours a terminal of depth `d` can show.
    pub fn build(p: Palette, d: Depth) -> Theme {
        let spec = match p {
            Palette::Ember => &EMBER,
            Palette::Mocha => &MOCHA,
            Palette::Nord => &NORD,
            Palette::Mono => return Theme::mono(),
        };
        if d == Depth::Ansi16 {
            return Theme::named(spec.accent16);
        }
        Theme {
            muted: c(spec.muted, d),
            faint: c(spec.faint, d),
            good: c(spec.good, d),
            warn: c(spec.warn, d),
            bad: c(spec.bad, d),
            accent: c(spec.accent, d),
            mono: false,
        }
    }

    /// The 16 named colours, by role: the terminal's own palette decides what they look like.
    fn named(accent: Color) -> Theme {
        Theme {
            muted: Color::Gray,
            faint: Color::DarkGray,
            good: Color::Green,
            warn: Color::Yellow,
            bad: Color::Red,
            accent,
            mono: false,
        }
    }

    fn mono() -> Theme {
        Theme {
            muted: Color::Reset,
            faint: Color::DarkGray,
            good: Color::Reset,
            warn: Color::Reset,
            bad: Color::Reset,
            accent: Color::Reset,
            mono: true,
        }
    }
}

/// A 24-bit colour as the terminal can show it. At 16 colours `Theme::build` uses names per
/// role instead, so this only degrades to the 256-colour palette.
fn c((r, g, b): Rgb, d: Depth) -> Color {
    match d {
        Depth::Truecolor => Color::Rgb(r, g, b),
        Depth::Ansi256 | Depth::Ansi16 => Color::Indexed(to_256(r, g, b)),
    }
}

/// Nearest entry of the xterm 256-colour palette: the 6×6×6 cube (16–231) or the grey ramp
/// (232–255), by Euclidean distance. A tie goes to the cube.
fn to_256(r: u8, g: u8, b: u8) -> u8 {
    const LEVELS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let nearest = |v: u8| (0..6).min_by_key(|&i| (LEVELS[i] - v as i32).abs()).unwrap_or(0);
    let d2 = |(x, y, z): (i32, i32, i32)| (x - r as i32).pow(2) + (y - g as i32).pow(2) + (z - b as i32).pow(2);

    let (ri, gi, bi) = (nearest(r), nearest(g), nearest(b));
    let cube = (LEVELS[ri], LEVELS[gi], LEVELS[bi]);
    let cube_index = 16 + 36 * ri + 6 * gi + bi;

    let avg = (r as i32 + g as i32 + b as i32) / 3;
    let k = ((avg - 8 + 5) / 10).clamp(0, 23);
    let grey = 8 + 10 * k;
    if d2((grey, grey, grey)) < d2(cube) {
        (232 + k) as u8
    } else {
        cube_index as u8
    }
}

static THEME: OnceLock<Theme> = OnceLock::new();

/// Chooses the theme. Only the first call counts; it has to come before the first frame.
pub fn init(p: Palette, d: Depth) {
    let _ = THEME.set(Theme::build(p, d));
}

/// The theme in use. Without `init` it is ember in 24-bit colour, whatever the environment
/// says, so that tests draw the same everywhere.
pub fn t() -> &'static Theme {
    THEME.get_or_init(|| Theme::build(Palette::Ember, Depth::Truecolor))
}

/// Colour depth from `$COLORTERM` and `$TERM`. Pure, so it can be tested.
pub fn detect_depth(colorterm: Option<&str>, term: Option<&str>) -> Depth {
    let ct = colorterm.unwrap_or("").to_ascii_lowercase();
    if ct == "truecolor" || ct == "24bit" {
        return Depth::Truecolor;
    }
    let term = term.unwrap_or("").to_ascii_lowercase();
    if term.ends_with("-direct") {
        Depth::Truecolor
    } else if term.contains("256color") {
        Depth::Ansi256
    } else if term == "linux" || term.starts_with("vt100") {
        Depth::Ansi16
    } else {
        Depth::Ansi256
    }
}

pub fn muted() -> Style {
    Style::new().fg(t().muted)
}

pub fn faint() -> Style {
    Style::new().fg(t().faint)
}

/// The terminal's own text, in bold.
pub fn bold() -> Style {
    Style::new().add_modifier(Modifier::BOLD)
}

/// Bold in `color`, for a word that is to be seen: without colour, the bold is what is left of it.
pub fn loud(color: Color) -> Style {
    bold().fg(color)
}

/// The mark of a status and its colour. No two have the same shape, for who does not see the colours.
pub fn status_mark(status: &Status) -> (&'static str, Style) {
    let t = t();
    match status {
        Status::NeedsYou { .. } => ("!", loud(t.warn)),
        Status::RateLimited { .. } => ("■", loud(t.bad)),
        Status::Working { .. } if status.is_quiet() => ("◐", Style::new().fg(t.warn)),
        Status::Working { .. } => ("●", Style::new().fg(t.good)),
        Status::Idle => ("○", muted()),
        Status::Dead { .. } => ("×", muted()),
    }
}

/// Where a figure of how full something is changes colour.
const MARKS: [f64; 2] = [0.6, 0.85];

/// The colour of how full something is, in the theme in use.
pub fn fill(frac: f64) -> Color {
    fill_in(t(), frac)
}

/// The colour of how full something is, in `t`: nothing to be seen below 60 %, warn below 85 %, else bad.
pub fn fill_in(t: &Theme, frac: f64) -> Color {
    if frac < MARKS[0] {
        t.muted
    } else if frac < MARKS[1] {
        t.warn
    } else {
        t.bad
    }
}

/// One bar per value over exactly `width` cells, scaled to the largest and aligned right.
/// Missing history on the left and zero values are the baseline `▁`. Also returns how many
/// cells on the left are filler, with no value behind them.
pub fn spark(values: &[u64], width: usize) -> (String, usize) {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let recent = &values[values.len().saturating_sub(width)..];
    let filler = width - recent.len();
    let max = recent.iter().copied().max().unwrap_or(0);
    let mut s: String = std::iter::repeat_n('▁', filler).collect();
    s.extend(recent.iter().map(|&v| {
        if max == 0 || v == 0 {
            '▁'
        } else {
            BARS[((v as f64 / max as f64) * 7.0).round() as usize]
        }
    }));
    (s, filler)
}

/// A horizontal bar of `█` for `v` out of `max`, at most `w` cells: rounded, but never empty
/// for a value above zero.
pub fn hbar(v: u64, max: u64, w: usize) -> String {
    if max == 0 || v == 0 {
        return String::new();
    }
    let n = ((v.min(max) as f64 / max as f64) * w as f64).round() as usize;
    "█".repeat(n.clamp(1, w))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spark_scales_to_the_peak() {
        assert_eq!(spark(&[0, 4, 8], 5), ("▁▁▁▅█".into(), 2));
        assert_eq!(spark(&[], 3), ("▁▁▁".into(), 3));
        assert_eq!(spark(&[1, 2, 3, 4], 2).0.chars().count(), 2);
    }

    #[test]
    fn bars_scale_to_the_largest() {
        assert_eq!(hbar(5, 10, 10).chars().count(), 5);
        assert_eq!(hbar(10, 10, 8).chars().count(), 8);
        assert_eq!(hbar(1, 1000, 10).chars().count(), 1, "a value above zero shows");
        assert_eq!(hbar(0, 10, 10), "");
    }

    #[test]
    fn fill_colors_warn_late() {
        assert_eq!(fill(0.3), t().muted, "nothing to be seen");
        assert_eq!(fill(0.7), t().warn);
        assert_eq!(fill(0.95), t().bad);
    }

    #[test]
    fn depth_is_read_from_the_environment() {
        assert_eq!(detect_depth(Some("truecolor"), None), Depth::Truecolor);
        assert_eq!(detect_depth(None, Some("xterm-256color")), Depth::Ansi256);
        assert_eq!(detect_depth(None, Some("linux")), Depth::Ansi16);
        assert_eq!(detect_depth(None, None), Depth::Ansi256);
    }

    #[test]
    fn colours_fall_back_to_the_256_palette() {
        assert_eq!(c((0xff, 0xb4, 0x54), Depth::Ansi256), Color::Indexed(215));
        assert!(matches!(
            c((0x4a, 0x4f, 0x58), Depth::Ansi256),
            Color::Indexed(232..=255)
        ));
        assert_eq!(c((0, 0, 0), Depth::Ansi256), Color::Indexed(16));
        assert_eq!(c((1, 2, 3), Depth::Truecolor), Color::Rgb(1, 2, 3));
    }

    #[test]
    fn sixteen_colours_use_names() {
        let t = Theme::build(Palette::Ember, Depth::Ansi16);
        assert_eq!(t.warn, Color::Yellow);
        assert_eq!(t.accent, Color::LightRed);
    }

    #[test]
    fn mono_has_no_colour() {
        let m = Theme::build(Palette::Mono, Depth::Truecolor);
        assert!(m.mono);
        assert!(
            [m.muted, m.good, m.warn, m.bad, m.accent]
                .iter()
                .all(|&c| c == Color::Reset)
        );
    }

    #[test]
    fn states_differ_by_their_shape_alone() {
        let now = chrono::Utc::now();
        let mut marks: Vec<_> = [
            Status::NeedsYou {
                what: String::new(),
                since: now,
            },
            Status::RateLimited {
                kind: String::new(),
                reset_at: None,
            },
            Status::Working { quiet_secs: 0 },
            Status::Working { quiet_secs: 3600 },
            Status::Idle,
            Status::Dead { since: now },
        ]
        .iter()
        .map(|status| status_mark(status).0)
        .collect();
        marks.sort_unstable();
        marks.dedup();
        assert_eq!(marks.len(), 6, "{marks:?}");
    }

    #[test]
    fn the_default_theme_is_ember_in_truecolor() {
        assert_eq!(*t(), Theme::build(Palette::Ember, Depth::Truecolor));
    }
}
