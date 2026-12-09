//! Colors and small glyph helpers. One place, so the look can change at once.

use crate::pty::Kind;
use ratatui::style::{Color, Modifier, Style};
use stalltop::model::Status;

pub const INK: Color = Color::Rgb(0xe6, 0xe6, 0xe6);
pub const MUTED: Color = Color::Rgb(0x8a, 0x8f, 0x98);
pub const FAINT: Color = Color::Rgb(0x4a, 0x4f, 0x58);
pub const GOOD: Color = Color::Rgb(0x7e, 0xe0, 0xa1);
pub const WARN: Color = Color::Rgb(0xff, 0xb4, 0x54);
pub const BAD: Color = Color::Rgb(0xff, 0x6b, 0x6b);

pub fn accent(kind: Kind) -> Color {
    match kind {
        Kind::Claude => Color::Rgb(0xd9, 0x77, 0x57),
        Kind::Gemini => Color::Rgb(0x8a, 0xb4, 0xf8),
        Kind::Codex => Color::Rgb(0x7e, 0xe0, 0xa1),
        Kind::Shell => Color::Rgb(0x9a, 0xa0, 0xa6),
    }
}

pub fn muted() -> Style {
    Style::new().fg(MUTED)
}

pub fn faint() -> Style {
    Style::new().fg(FAINT)
}

pub fn bold() -> Style {
    Style::new().fg(INK).add_modifier(Modifier::BOLD)
}

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// Dot or spinner for a status, plus its color.
pub fn status_mark(status: &Status, tick: u64) -> (&'static str, Style) {
    match status {
        Status::NeedsYou { .. } => (
            if tick % 10 < 5 { "▲" } else { "△" },
            Style::new().fg(WARN).add_modifier(Modifier::BOLD),
        ),
        Status::RateLimited { .. } => ("◼", Style::new().fg(BAD).add_modifier(Modifier::BOLD)),
        Status::Working { .. } if status.is_quiet() => ("◐", Style::new().fg(WARN)),
        Status::Working { .. } => (SPINNER[(tick % 10) as usize], Style::new().fg(GOOD)),
        Status::Idle => ("●", Style::new().fg(MUTED)),
        Status::Dead { .. } => ("○", Style::new().fg(FAINT)),
    }
}

/// Gauge color by how full the context is.
pub fn fill(frac: f64) -> Color {
    if frac < 0.6 {
        GOOD
    } else if frac < 0.85 {
        WARN
    } else {
        BAD
    }
}

/// `▰▰▰▱▱▱` with `frac` of `width` cells filled.
pub fn gauge(frac: f64, width: usize) -> (String, String) {
    let frac = frac.clamp(0.0, 1.0);
    let on = ((frac * width as f64).round() as usize).min(width);
    ("▰".repeat(on), "▱".repeat(width - on))
}

/// One bar glyph per value, scaled to the largest.
pub fn spark(values: &[u64]) -> String {
    const BARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let max = values.iter().copied().max().unwrap_or(0);
    values
        .iter()
        .map(|&v| {
            if max == 0 || v == 0 {
                ' '
            } else {
                BARS[((v as f64 / max as f64) * 7.0).round() as usize]
            }
        })
        .collect()
}

/// Context window of a model, in tokens.
pub fn context_window(kind: Kind, model: Option<&str>) -> u64 {
    let m = model.unwrap_or("").to_ascii_lowercase();
    if m.contains("[1m]") || m.contains("-1m") {
        return 1_000_000;
    }
    match kind {
        Kind::Claude => 200_000,
        Kind::Gemini => 1_000_000,
        Kind::Codex => 272_000,
        Kind::Shell => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gauge_fills_proportionally() {
        assert_eq!(gauge(0.5, 8), ("▰▰▰▰".into(), "▱▱▱▱".into()));
        assert_eq!(gauge(2.0, 4), ("▰▰▰▰".into(), String::new()));
        assert_eq!(gauge(0.0, 3), (String::new(), "▱▱▱".into()));
    }

    #[test]
    fn spark_scales_to_the_peak() {
        assert_eq!(spark(&[0, 4, 8]), " ▅█");
        assert_eq!(spark(&[0, 0]), "  ");
    }

    #[test]
    fn windows() {
        assert_eq!(context_window(Kind::Claude, Some("claude-opus-5-5")), 200_000);
        assert_eq!(context_window(Kind::Claude, Some("claude-opus-5-5[1m]")), 1_000_000);
        assert_eq!(context_window(Kind::Gemini, None), 1_000_000);
        assert_eq!(context_window(Kind::Shell, None), 0);
    }

    #[test]
    fn fill_colors_warn_late() {
        assert_eq!(fill(0.3), GOOD);
        assert_eq!(fill(0.7), WARN);
        assert_eq!(fill(0.95), BAD);
    }
}
