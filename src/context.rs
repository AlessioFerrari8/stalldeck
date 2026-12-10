//! How full an agent's context window is, and when that deserves a warning. Pure: no drawing
//! and no state, so the deck and the UI share one answer.

use crate::pty::Kind;
use stalltop::model::Session;

/// From this fraction of the window the deck warns once (level 1)...
pub const WARN_AT: f64 = 0.85;
/// ...and from this one again, louder (level 2).
pub const CRITICAL_AT: f64 = 0.95;
/// A level stays armed down to this fraction, so a context that wobbles around a threshold
/// does not warn on every poll. Below it (usually after `/compact`) the warnings re-arm.
pub const REARM_BELOW: f64 = 0.75;

/// Context window of a model, in tokens: Claude 200k, Gemini 1M, Codex 272k, and 1M when the
/// model name carries `[1m]` or `-1m`. A shell has none.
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

/// Fraction of the window the latest prompt filled, when both are known.
pub fn fraction(kind: Kind, s: &Session) -> Option<f64> {
    let window = context_window(kind, s.model.as_deref());
    (window > 0 && s.context_tokens > 0).then(|| s.context_tokens as f64 / window as f64)
}

/// The warning level for `frac`, given the level of the previous poll: 2 from `CRITICAL_AT`,
/// 1 from `WARN_AT`, 0 below. A level that was reached stays while `frac` is at least
/// `REARM_BELOW` (hysteresis), and never steps down above that line, so the deck warns once
/// per climb and again only after the context has really shrunk.
pub fn level(prev: u8, frac: f64) -> u8 {
    let now = if frac >= CRITICAL_AT {
        2
    } else if frac >= WARN_AT {
        1
    } else {
        0
    };
    if prev > 0 && frac >= REARM_BELOW {
        now.max(prev)
    } else {
        now
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_climb_and_rearm_below_75_percent() {
        assert_eq!(level(0, 0.5), 0);
        assert_eq!(level(0, 0.86), 1);
        assert_eq!(level(1, 0.90), 1);
        assert_eq!(level(1, 0.96), 2);
        assert_eq!(level(2, 0.80), 2, "hysteresis");
        assert_eq!(level(2, 0.90), 2, "no step down above the re-arm line");
        assert_eq!(level(2, 0.70), 0);
        assert_eq!(level(0, 0.80), 0);
    }

    #[test]
    fn windows() {
        assert_eq!(context_window(Kind::Claude, Some("claude-opus-5-5")), 200_000);
        assert_eq!(context_window(Kind::Claude, Some("claude-opus-5-5[1m]")), 1_000_000);
        assert_eq!(context_window(Kind::Gemini, None), 1_000_000);
        assert_eq!(context_window(Kind::Shell, None), 0);
    }
}
