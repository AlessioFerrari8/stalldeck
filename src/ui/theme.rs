//! Colours and small glyph helpers. One place, so the look can change at once.
//!
//! The palette is chosen once at start (`init`) and read everywhere through `t()`. Colours are
//! converted to what the terminal can show (24-bit, the 256-colour cube, or the 16 named
//! colours) when the theme is built, so drawing never has to think about it.

use crate::model::Status;
use crate::pty::Kind;
use ratatui::style::{Color, Modifier, Style};
use std::sync::OnceLock;

/// Kept here so drawing code finds it with the other helpers; it lives in `crate::context`.
pub use crate::context::context_window;

/// Every colour the deck draws with. The panes' own content keeps the program's colours.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    pub ink: Color,
    pub muted: Color,
    pub faint: Color,
    /// Background-like tone: shadows.
    pub surface: Color,
    /// One step above the background: borders at rest, key chips.
    pub surface_hi: Color,
    pub good: Color,
    pub warn: Color,
    pub bad: Color,
    /// Dark text on top of a coloured label.
    pub on_accent: Color,
    /// The ◆ of the name.
    pub brand: Color,
    pub claude: Color,
    pub gemini: Color,
    pub codex: Color,
    pub agy: Color,
    pub opencode: Color,
    pub shell: Color,
    /// No colours at all: styles lean on bold, dim and reverse video instead.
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
    /// No colour: bold, dim and reverse video only.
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
    ink: Rgb,
    muted: Rgb,
    faint: Rgb,
    surface: Rgb,
    surface_hi: Rgb,
    good: Rgb,
    warn: Rgb,
    bad: Rgb,
    on_accent: Rgb,
    brand: Rgb,
    claude: Rgb,
    gemini: Rgb,
    codex: Rgb,
    agy: Rgb,
    opencode: Rgb,
    shell: Rgb,
    /// The brand colour among the 16 named ones.
    brand16: Color,
}

const EMBER: Spec = Spec {
    ink: (0xe6, 0xe6, 0xe6),
    muted: (0x8a, 0x8f, 0x98),
    faint: (0x4a, 0x4f, 0x58),
    surface: (0x1c, 0x1f, 0x24),
    surface_hi: (0x2a, 0x2e, 0x35),
    good: (0x7e, 0xe0, 0xa1),
    warn: (0xff, 0xb4, 0x54),
    bad: (0xff, 0x6b, 0x6b),
    on_accent: (0x11, 0x13, 0x17),
    brand: (0xd9, 0x77, 0x57),
    claude: (0xd9, 0x77, 0x57),
    gemini: (0x8a, 0xb4, 0xf8),
    codex: (0x7e, 0xe0, 0xa1),
    agy: (0xc5, 0x8a, 0xf9),
    opencode: (0x5e, 0xd4, 0xd4),
    shell: (0x9a, 0xa0, 0xa6),
    brand16: Color::LightRed,
};

/// Catppuccin Mocha: text, overlay1, surface2, mantle, surface0, green, peach, red, crust,
/// mauve, peach, blue, green, pink, teal, overlay2.
const MOCHA: Spec = Spec {
    ink: (0xcd, 0xd6, 0xf4),
    muted: (0x7f, 0x84, 0x9c),
    faint: (0x58, 0x5b, 0x70),
    surface: (0x18, 0x18, 0x25),
    surface_hi: (0x31, 0x32, 0x44),
    good: (0xa6, 0xe3, 0xa1),
    warn: (0xfa, 0xb3, 0x87),
    bad: (0xf3, 0x8b, 0xa8),
    on_accent: (0x11, 0x11, 0x1b),
    brand: (0xcb, 0xa6, 0xf7),
    claude: (0xfa, 0xb3, 0x87),
    gemini: (0x89, 0xb4, 0xfa),
    codex: (0xa6, 0xe3, 0xa1),
    agy: (0xf5, 0xc2, 0xe7),
    opencode: (0x94, 0xe2, 0xd5),
    shell: (0x93, 0x99, 0xb2),
    brand16: Color::LightMagenta,
};

/// Nord: nord4, a lighter nord3 for muted text, nord3, nord0, nord1, aurora for the states,
/// nord8 (frost) for the brand, nord12, nord9, nord7,
/// nord15, nord8 for the agents.
const NORD: Spec = Spec {
    ink: (0xd8, 0xde, 0xe9),
    muted: (0x81, 0x8b, 0x9f),
    faint: (0x4c, 0x56, 0x6a),
    surface: (0x2e, 0x34, 0x40),
    surface_hi: (0x3b, 0x42, 0x52),
    good: (0xa3, 0xbe, 0x8c),
    warn: (0xeb, 0xcb, 0x8b),
    bad: (0xbf, 0x61, 0x6a),
    on_accent: (0x2e, 0x34, 0x40),
    brand: (0x88, 0xc0, 0xd0),
    claude: (0xd0, 0x87, 0x70),
    gemini: (0x81, 0xa1, 0xc1),
    codex: (0x8f, 0xbc, 0xbb),
    agy: (0xb4, 0x8e, 0xad),
    opencode: (0x88, 0xc0, 0xd0),
    shell: (0xa0, 0xa8, 0xb7),
    brand16: Color::LightCyan,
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
            return Theme::named(spec.brand16);
        }
        Theme {
            ink: c(spec.ink, d),
            muted: c(spec.muted, d),
            faint: c(spec.faint, d),
            surface: c(spec.surface, d),
            surface_hi: c(spec.surface_hi, d),
            good: c(spec.good, d),
            warn: c(spec.warn, d),
            bad: c(spec.bad, d),
            on_accent: c(spec.on_accent, d),
            brand: c(spec.brand, d),
            claude: c(spec.claude, d),
            gemini: c(spec.gemini, d),
            codex: c(spec.codex, d),
            agy: c(spec.agy, d),
            opencode: c(spec.opencode, d),
            shell: c(spec.shell, d),
            mono: false,
        }
    }

    /// The 16 named colours, by role: the terminal's own palette decides what they look like.
    fn named(brand: Color) -> Theme {
        Theme {
            ink: Color::White,
            muted: Color::Gray,
            faint: Color::DarkGray,
            surface: Color::Reset,
            surface_hi: Color::DarkGray,
            good: Color::Green,
            warn: Color::Yellow,
            bad: Color::Red,
            on_accent: Color::Black,
            brand,
            claude: Color::LightRed,
            gemini: Color::LightBlue,
            codex: Color::LightGreen,
            agy: Color::LightMagenta,
            opencode: Color::LightCyan,
            shell: Color::Gray,
            mono: false,
        }
    }

    fn mono() -> Theme {
        Theme {
            ink: Color::Reset,
            muted: Color::Reset,
            faint: Color::DarkGray,
            surface: Color::Reset,
            surface_hi: Color::DarkGray,
            good: Color::Reset,
            warn: Color::Reset,
            bad: Color::Reset,
            on_accent: Color::Reset,
            brand: Color::Reset,
            claude: Color::Reset,
            gemini: Color::Reset,
            codex: Color::Reset,
            agy: Color::Reset,
            opencode: Color::Reset,
            shell: Color::Reset,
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

pub fn accent(kind: Kind) -> Color {
    let t = t();
    match kind {
        Kind::Claude => t.claude,
        Kind::Gemini => t.gemini,
        Kind::Codex => t.codex,
        Kind::Agy => t.agy,
        Kind::Opencode => t.opencode,
        Kind::Shell => t.shell,
    }
}

pub fn muted() -> Style {
    Style::new().fg(t().muted)
}

pub fn faint() -> Style {
    Style::new().fg(t().faint)
}

pub fn bold() -> Style {
    Style::new().fg(t().ink).add_modifier(Modifier::BOLD)
}

/// Text on a coloured tag, like a focused pane's title. In mono, reverse video.
pub fn label(bg: Color) -> Style {
    if t().mono {
        Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
    } else {
        Style::new().fg(t().on_accent).bg(bg).add_modifier(Modifier::BOLD)
    }
}

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Whether something that pulses is in its bright half. Shared so every pulse is in step.
pub fn pulse_on(tick: u64) -> bool {
    tick % 10 < 5
}

/// Dot or spinner for a status, plus its colour.
pub fn status_mark(status: &Status, tick: u64) -> (&'static str, Style) {
    let t = t();
    match status {
        Status::NeedsYou { .. } => (
            if pulse_on(tick) { "▲" } else { "△" },
            Style::new().fg(t.warn).add_modifier(Modifier::BOLD),
        ),
        Status::RateLimited { .. } => ("◼", Style::new().fg(t.bad).add_modifier(Modifier::BOLD)),
        Status::Working { .. } if status.is_quiet() => ("◐", Style::new().fg(t.warn)),
        Status::Working { .. } => (SPINNER[(tick % 10) as usize], Style::new().fg(t.good)),
        Status::Idle => ("●", Style::new().fg(t.muted)),
        Status::Dead { .. } => ("○", Style::new().fg(t.faint)),
    }
}

/// Where the context gauge changes colour.
pub const MARKS: [f64; 2] = [0.6, 0.85];

/// Gauge colour by how full the context is, in the theme in use.
pub fn fill(frac: f64) -> Color {
    fill_in(t(), frac)
}

/// Gauge colour by how full something is, in `t`: good below 60 %, warn below 85 %, else bad.
pub fn fill_in(t: &Theme, frac: f64) -> Color {
    if frac < MARKS[0] {
        t.good
    } else if frac < MARKS[1] {
        t.warn
    } else {
        t.bad
    }
}

/// A bar `width` cells wide with `frac` of it filled, in eighths of a cell. Each filled cell
/// takes the colour of where it sits, so a full gauge runs green, amber, red. Empty cells are
/// a faint line, with `┊` where a threshold of `marks` falls. Neighbouring cells of one
/// colour come as one span.
pub fn gauge(frac: f64, width: usize, marks: &[f64]) -> Vec<(String, Color)> {
    const PARTS: [char; 8] = [' ', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];
    let t = t();
    let frac = if frac.is_nan() { 0.0 } else { frac.clamp(0.0, 1.0) };
    let (full_ch, empty_ch, mark_ch) = if t.mono { ('#', '-', '|') } else { ('█', '─', '┊') };
    let eighths = (frac * width as f64 * 8.0).round() as usize;
    let (full, part) = if t.mono {
        // No partial glyphs in mono: whole cells only.
        (((eighths + 4) / 8).min(width), 0)
    } else {
        (
            (eighths / 8).min(width),
            if eighths / 8 < width { eighths % 8 } else { 0 },
        )
    };
    let mark_cells: Vec<usize> = marks.iter().map(|m| (m * width as f64).floor() as usize).collect();
    // The colour of a cell is the gauge colour at its right edge.
    let cell_color = |i: usize| fill((i + 1) as f64 / width as f64 - 1e-9);

    let mut out: Vec<(String, Color)> = Vec::new();
    let mut push = |ch: char, color: Color| match out.last_mut() {
        Some((s, c)) if *c == color => s.push(ch),
        _ => out.push((ch.to_string(), color)),
    };
    for i in 0..width {
        if i < full {
            push(full_ch, cell_color(i));
        } else if i == full && part > 0 {
            push(PARTS[part], cell_color(i));
        } else if mark_cells.contains(&i) {
            push(mark_ch, t.faint);
        } else {
            push(empty_ch, t.faint);
        }
    }
    out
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

/// A glyph for a tool, by its name (case is ignored): `✎` for edits, `$` for a shell, `◔` for
/// reading, `⌕` for searching, `•` for anything else, which covers the tool names of Gemini CLI
/// and Codex.
pub fn tool_glyph(name: &str) -> &'static str {
    match name.to_ascii_lowercase().as_str() {
        "edit" | "write" | "multiedit" => "✎",
        "bash" | "shell" => "$",
        "read" => "◔",
        "grep" | "glob" => "⌕",
        _ => "•",
    }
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

    fn text(g: &[(String, Color)]) -> String {
        g.iter().map(|(s, _)| s.as_str()).collect()
    }

    #[test]
    fn gauge_fills_in_eighths() {
        let half = text(&gauge(0.5, 8, &MARKS));
        assert_eq!(half.chars().filter(|&c| c == '█').count(), 4);
        assert!(!half.chars().any(|c| "▏▎▍▌▋▊▉".contains(c)), "{half}");

        let more = text(&gauge(0.53, 8, &MARKS));
        assert_eq!(more.chars().filter(|&c| c == '█').count(), 4);
        assert_eq!(more.chars().filter(|&c| "▏▎▍▌▋▊▉".contains(c)).count(), 1, "{more}");
        assert_eq!(more.chars().count(), 8);
    }

    #[test]
    fn gauge_marks_the_thresholds_in_the_empty_part() {
        let g: Vec<char> = text(&gauge(0.25, 8, &MARKS)).chars().collect();
        // 0.6 of 8 cells falls in cell 4, 0.85 in cell 6.
        assert_eq!(g[4], '┊');
        assert_eq!(g[6], '┊');
        assert_eq!(g[5], '─');
    }

    #[test]
    fn gauge_cells_take_the_colour_of_their_place() {
        let g = gauge(0.9, 8, &MARKS);
        assert_eq!(g.first().unwrap().1, t().good);
        let last_full = g.iter().rev().find(|(s, _)| s.contains('█')).unwrap();
        assert_eq!(last_full.1, t().bad);
    }

    #[test]
    fn gauge_clamps() {
        assert_eq!(text(&gauge(2.0, 4, &MARKS)), "████");
        assert_eq!(text(&gauge(-1.0, 3, &[])), "───");
    }

    #[test]
    fn spark_scales_to_the_peak() {
        assert_eq!(spark(&[0, 4, 8], 5), ("▁▁▁▅█".into(), 2));
        assert_eq!(spark(&[], 3), ("▁▁▁".into(), 3));
        assert_eq!(spark(&[1, 2, 3, 4], 2).0.chars().count(), 2);
    }

    #[test]
    fn tools_have_a_glyph_whatever_their_case() {
        assert_eq!(tool_glyph("Edit"), "✎");
        assert_eq!(tool_glyph("bash"), "$");
        assert_eq!(tool_glyph("Grep"), "⌕");
        assert_eq!(tool_glyph("run_shell_command"), "•");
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
        assert_eq!(fill(0.3), t().good);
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
        assert_eq!(t.claude, Color::LightRed);
    }

    #[test]
    fn mono_has_one_accent() {
        let m = Theme::build(Palette::Mono, Depth::Truecolor);
        assert!(m.mono);
        assert!(
            [m.gemini, m.codex, m.agy, m.opencode, m.shell]
                .iter()
                .all(|&a| a == m.claude)
        );
    }

    #[test]
    fn every_kind_has_a_colour_of_its_own() {
        for palette in [Palette::Ember, Palette::Mocha, Palette::Nord] {
            for depth in [Depth::Truecolor, Depth::Ansi256] {
                let t = Theme::build(palette, depth);
                let all = [t.claude, t.gemini, t.codex, t.agy, t.opencode, t.shell];
                for new in [t.agy, t.opencode] {
                    assert_eq!(
                        all.iter().filter(|&&a| a == new).count(),
                        1,
                        "{palette:?} {depth:?} {all:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_default_theme_is_ember_in_truecolor() {
        assert_eq!(*t(), Theme::build(Palette::Ember, Depth::Truecolor));
    }
}
