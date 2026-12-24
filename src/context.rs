//! How full an agent's context window is, and when that deserves a warning. Pure: no drawing
//! and no state, so the deck and the UI share one answer.

use crate::model::Session;
use crate::pty::Kind;

/// From this fraction of the window the deck warns once (level 1)...
pub const WARN_AT: f64 = 0.85;
/// ...and from this one again, louder (level 2).
pub const CRITICAL_AT: f64 = 0.95;
/// A level stays armed down to this fraction, so a context that wobbles around a threshold
/// does not warn on every poll. Below it (usually after `/compact`) the warnings re-arm.
pub const REARM_BELOW: f64 = 0.75;

/// Context window of a model, in tokens: Claude 200k, Gemini 1M, Codex 272k, and 1M when the
/// model name carries `[1m]` or `-1m`. A shell has none, nor has an agent nothing is read of.
pub fn context_window(kind: Kind, model: Option<&str>) -> u64 {
    let m = model.unwrap_or("").to_ascii_lowercase();
    if m.contains("[1m]") || m.contains("-1m") {
        return 1_000_000;
    }
    match kind {
        Kind::Claude => 200_000,
        Kind::Gemini => 1_000_000,
        Kind::Codex => 272_000,
        Kind::Agy | Kind::Opencode | Kind::Shell => 0,
    }
}

/// The largest window any supported model has.
pub const LARGEST_WINDOW: u64 = 1_000_000;

/// The window to measure `tokens` against: the one the model name implies, or the largest
/// one when the context already holds more than that. Claude Code writes the bare model id
/// (`claude-opus-5-5`) to its transcripts even when the session runs with the 1M window, so
/// a context past 200k is the only sign of it; a session cannot hold more than its window.
pub fn effective_window(kind: Kind, model: Option<&str>, tokens: u64) -> u64 {
    match context_window(kind, model) {
        0 => 0,
        w if tokens > w => LARGEST_WINDOW.max(w),
        w => w,
    }
}

/// Fraction of the window the latest prompt filled, when both are known.
pub fn fraction(kind: Kind, s: &Session) -> Option<f64> {
    let window = effective_window(kind, s.model.as_deref(), s.context_tokens);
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

    #[test]
    fn a_context_past_the_named_window_means_the_1m_window() {
        let opus = Some("claude-opus-5-5");
        assert_eq!(effective_window(Kind::Claude, opus, 150_000), 200_000);
        assert_eq!(effective_window(Kind::Claude, opus, 200_000), 200_000);
        assert_eq!(effective_window(Kind::Claude, opus, 366_498), 1_000_000);
        assert_eq!(effective_window(Kind::Codex, None, 300_000), 1_000_000);
        assert_eq!(effective_window(Kind::Shell, None, 300_000), 0);
        // 366k on a 1M window is 37 %: no warning, where 200k would have said 183 %.
        assert_eq!(
            level(0, 366_498.0 / effective_window(Kind::Claude, opus, 366_498) as f64),
            0
        );
    }
}
