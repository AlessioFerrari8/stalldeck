//! Built-in price table (USD per million tokens) and cost estimation.
//! Costs are API-equivalent: on a subscription plan they are not money actually spent.

use chrono::{DateTime, Datelike, Utc};

use crate::model::TokenUsage;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
    pub cache_read: f64,
}

/// Standard Anthropic multipliers: cache writes 1.25x (5 min) and 2x (1 h), reads 0.1x.
const fn anthropic(input: f64, output: f64) -> Price {
    Price {
        input,
        output,
        cache_write_5m: input * 1.25,
        cache_write_1h: input * 2.0,
        cache_read: input * 0.1,
    }
}

const fn with_read(p: Price, cache_read: f64) -> Price {
    Price { cache_read, ..p }
}

/// Gemini bills cached input at a discount and has no separate cache-write price.
const fn gemini(input: f64, output: f64) -> Price {
    Price {
        input,
        output,
        cache_write_5m: input,
        cache_write_1h: input,
        cache_read: input * 0.1,
    }
}

/// OpenAI: cached input has its own price, cache writes cost like input.
const fn openai(input: f64, cached: f64, output: f64) -> Price {
    Price {
        input,
        output,
        cache_write_5m: input,
        cache_write_1h: input,
        cache_read: cached,
    }
}

/// From GPT-5.6 on, writing OpenAI's cache costs a quarter more than plain input.
const fn openai_writes(input: f64, cached: f64, output: f64) -> Price {
    Price {
        cache_write_5m: input * 1.25,
        cache_write_1h: input * 1.25,
        ..openai(input, cached, output)
    }
}

/// Matched by prefix, first match wins: more specific ids must come first.
/// Read on 24 December 2026 from platform.claude.com/docs/en/about-claude/pricing,
/// developers.openai.com/api/docs/pricing and ai.google.dev/gemini-api/docs/pricing, standard
/// tier, at the short-prompt rate where OpenAI's or Google's depends on the length. The Gemini
/// 3.6 and 3.8 Flash rows are the launch price (see [`cost_usd_at`]). The Google page no longer
/// lists Gemini 2.5 Pro and Flash, 3 Pro, 3.5 and 3.7 Flash, nor OpenAI's GPT-5, 5-mini, 5-nano
/// and 5.1-codex-mini, and neither page Claude 3.5 Haiku: those rows are the last prices known.
/// A `-codex` variant costs like its base model.
const TABLE: &[(&str, Price)] = &[
    ("claude-fable-5-2", with_read(anthropic(8.0, 40.0), 0.20)),
    ("claude-mythos-5-2", with_read(anthropic(8.0, 40.0), 0.20)),
    ("claude-fable-5-1", with_read(anthropic(10.0, 50.0), 0.25)),
    ("claude-mythos-5-1", with_read(anthropic(10.0, 50.0), 0.25)),
    ("claude-fable-5", anthropic(10.0, 50.0)),
    ("claude-mythos-5", anthropic(10.0, 50.0)),
    ("claude-opus-5-6", with_read(anthropic(4.0, 20.0), 0.20)),
    ("claude-opus-5-5", with_read(anthropic(4.0, 20.0), 0.20)),
    ("claude-opus-5", anthropic(5.0, 25.0)),
    ("claude-opus-4-8", anthropic(5.0, 25.0)),
    ("claude-opus-4-7", anthropic(5.0, 25.0)),
    ("claude-opus-4-6", anthropic(5.0, 25.0)),
    ("claude-opus-4-5", anthropic(5.0, 25.0)),
    ("claude-opus-4-1", anthropic(15.0, 75.0)),
    ("claude-opus-4", anthropic(15.0, 75.0)),
    ("claude-sonnet-5-6", with_read(anthropic(2.0, 10.0), 0.10)),
    ("claude-sonnet-5-5", with_read(anthropic(2.0, 10.0), 0.10)),
    ("claude-sonnet-5", anthropic(2.0, 10.0)),
    ("claude-sonnet-4-6", anthropic(3.0, 15.0)),
    ("claude-sonnet-4-5", anthropic(3.0, 15.0)),
    ("claude-sonnet-4", anthropic(3.0, 15.0)),
    ("claude-haiku-5-5", anthropic(0.10, 0.50)),
    ("claude-haiku-4-5", anthropic(1.0, 5.0)),
    ("claude-3-5-haiku", anthropic(0.8, 4.0)),
    ("gemini-4-carbon", with_read(gemini(4.0, 20.0), 0.20)),
    ("gemini-4-neon", with_read(gemini(3.0, 15.0), 0.15)),
    ("gemini-4-hydrogen", with_read(gemini(1.5, 7.5), 0.075)),
    ("gemini-3.8-flash", gemini(0.75, 3.75)),
    ("gemini-3.7-flash", gemini(0.75, 3.75)),
    ("gemini-3.6-flash", gemini(0.75, 3.75)),
    ("gemini-3.5-flash-lite", gemini(0.30, 2.50)),
    ("gemini-3.5-flash", gemini(1.50, 9.0)),
    ("gemini-3.1-flash-lite", gemini(0.25, 1.50)),
    ("gemini-3.1-pro", gemini(2.0, 12.0)),
    ("gemini-3-pro", gemini(2.0, 12.0)),
    ("gemini-3-flash", gemini(0.50, 3.0)),
    ("gemini-2.5-flash-lite", gemini(0.10, 0.40)),
    ("gemini-2.5-flash", gemini(0.30, 2.50)),
    ("gemini-2.5-pro", gemini(1.25, 10.0)),
    ("gpt-6.3-astra", openai_writes(8.0, 0.40, 40.0)),
    ("gpt-6.2-astra", openai_writes(8.0, 0.40, 40.0)),
    ("gpt-6.2-sol", openai_writes(2.0, 0.10, 10.0)),
    ("gpt-6.1-sol", openai_writes(2.0, 0.10, 10.0)),
    ("gpt-6.1-terra", openai_writes(1.0, 0.05, 5.0)),
    ("gpt-6-astra", openai_writes(10.0, 1.0, 50.0)),
    ("gpt-6-sol", openai_writes(2.0, 0.20, 10.0)),
    ("gpt-6-luna", openai_writes(0.10, 0.01, 0.50)),
    ("gpt-5.6-sol", openai_writes(5.0, 0.50, 30.0)),
    ("gpt-5.6-terra", openai_writes(2.0, 0.20, 12.0)),
    ("gpt-5.6-luna", openai_writes(0.20, 0.02, 1.20)),
    ("gpt-5.5-pro", openai(30.0, 30.0, 180.0)),
    ("gpt-5.5", openai(5.0, 0.50, 30.0)),
    ("gpt-5.4-pro", openai(30.0, 30.0, 180.0)),
    ("gpt-5.4-mini", openai(0.75, 0.075, 4.50)),
    ("gpt-5.4-nano", openai(0.20, 0.02, 1.25)),
    ("gpt-5.4", openai(2.50, 0.25, 15.0)),
    ("gpt-5.3-codex", openai(1.75, 0.175, 14.0)),
    ("gpt-5.2-pro", openai(21.0, 21.0, 168.0)),
    ("gpt-5.2", openai(1.75, 0.175, 14.0)),
    ("gpt-5.1-codex-mini", openai(0.25, 0.025, 2.0)),
    ("gpt-5.1", openai(1.25, 0.125, 10.0)),
    ("gpt-5-mini", openai(0.25, 0.025, 2.0)),
    ("gpt-5-nano", openai(0.05, 0.005, 0.40)),
    ("gpt-5", openai(1.25, 0.125, 10.0)),
];

/// Claude Haiku 5.5 bills a request whose prompt, cached tokens included, is longer than this
/// at [`HAIKU_LONG_FACTOR`] times every rate.
const HAIKU_LONG_PROMPT: u64 = 100_000;
const HAIKU_LONG_FACTOR: f64 = 5.0;

/// The models whose price doubles from 2027 on.
const LAUNCH_PRICED: [&str; 2] = ["gemini-3.8-flash", "gemini-3.6-flash"];

/// A prefix matches the whole id or the id up to a `-`: `gpt-5` matches `gpt-5-codex` but not
/// `gpt-5.9`, a newer model with a price we do not know. A Claude version is itself set off by
/// `-`, so only a date may follow a Claude prefix: `claude-opus-5-7` has no price either.
fn names(prefix: &str, model: &str) -> bool {
    let Some(rest) = model.strip_prefix(prefix) else {
        return false;
    };
    match rest.strip_prefix('-') {
        None => rest.is_empty(),
        Some(date) => !prefix.starts_with("claude-") || (date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit())),
    }
}

pub fn price_for(model: &str) -> Option<Price> {
    TABLE.iter().find(|(prefix, _)| names(prefix, model)).map(|(_, p)| *p)
}

/// The price of one request's tokens. None when the model is unknown.
pub fn cost_usd(model: &str, u: &TokenUsage) -> Option<f64> {
    let p = price_for(model)?;
    let m = 1_000_000.0;
    let prompt = u.input + u.cache_write_5m + u.cache_write_1h + u.cache_read;
    let factor = if names("claude-haiku-5-5", model) && prompt > HAIKU_LONG_PROMPT {
        HAIKU_LONG_FACTOR
    } else {
        1.0
    };
    Some(
        factor
            * (u.input as f64 * p.input / m
                + u.output as f64 * p.output / m
                + u.cache_write_5m as f64 * p.cache_write_5m / m
                + u.cache_write_1h as f64 * p.cache_write_1h / m
                + u.cache_read as f64 * p.cache_read / m),
    )
}

/// [`cost_usd`] of a request made at `at`: the Gemini 3.6 and 3.8 Flash launch prices end with
/// 2026.
pub fn cost_usd_at(model: &str, u: &TokenUsage, at: DateTime<Utc>) -> Option<f64> {
    let cost = cost_usd(model, u)?;
    let doubled = at.year() >= 2027 && LAUNCH_PRICED.iter().any(|launch| names(launch, model));
    Some(if doubled { 2.0 * cost } else { cost })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn specific_prefix_wins() {
        assert_eq!(price_for("claude-opus-5-5").unwrap().input, 4.0);
        assert_eq!(price_for("claude-opus-5").unwrap().input, 5.0);
        assert_eq!(price_for("claude-opus-4-1-20250805").unwrap().input, 15.0);
        assert_eq!(price_for("claude-sonnet-4-5-20250929").unwrap().input, 3.0);
        assert_eq!(price_for("gemini-2.5-flash-lite").unwrap().input, 0.10);
        assert_eq!(price_for("gemini-3.5-flash-lite").unwrap().input, 0.30);
        assert_eq!(price_for("gemini-3.5-flash").unwrap().input, 1.50);
        assert_eq!(price_for("gemini-3.1-pro-preview").unwrap().output, 12.0);
        assert_eq!(price_for("gpt-5-codex").unwrap().input, 1.25);
        assert_eq!(price_for("gpt-5.1-codex-max").unwrap().input, 1.25);
        assert_eq!(price_for("gpt-5.2-codex").unwrap().input, 1.75);
        assert_eq!(price_for("gpt-5.4-mini").unwrap().cache_read, 0.075);
        assert_eq!(price_for("gpt-5.9"), None);
        assert_eq!(price_for("claude-opus-4-1-20250805").unwrap().input, 15.0);
    }

    #[test]
    fn cost_uses_every_counter() {
        let u = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            cache_write_5m: 1_000_000,
            cache_write_1h: 1_000_000,
            cache_read: 1_000_000,
        };
        // Opus 5.5: 4 + 20 + 5 + 8 + 0.20
        assert!(close(cost_usd("claude-opus-5-5", &u).unwrap(), 37.2));
        // Fable 5.1: 10 + 50 + 12.5 + 20 + 0.25
        assert!(close(cost_usd("claude-fable-5-1", &u).unwrap(), 92.75));
    }

    #[test]
    fn the_models_of_today_are_not_priced_as_older_ones() {
        for (model, input, cache_read, output) in [
            ("claude-opus-5-6", 4.0, 0.20, 20.0),
            ("claude-sonnet-5-6", 2.0, 0.10, 10.0),
            ("claude-sonnet-5-5", 2.0, 0.10, 10.0),
            ("claude-sonnet-5", 2.0, 0.20, 10.0),
            ("claude-fable-5-2", 8.0, 0.20, 40.0),
            ("claude-mythos-5-2", 8.0, 0.20, 40.0),
            ("claude-haiku-5-5", 0.10, 0.01, 0.50),
            ("claude-opus-4-1-20250805", 15.0, 1.50, 75.0),
            ("claude-sonnet-4-6", 3.0, 0.30, 15.0),
            ("claude-sonnet-4-5-20250929", 3.0, 0.30, 15.0),
            ("claude-haiku-4-5-20251001", 1.0, 0.10, 5.0),
            ("gpt-6.3-astra", 8.0, 0.40, 40.0),
            ("gpt-6.2-astra", 8.0, 0.40, 40.0),
            ("gpt-6.2-sol", 2.0, 0.10, 10.0),
            ("gpt-6.1-terra", 1.0, 0.05, 5.0),
            ("gpt-5.6-sol", 5.0, 0.50, 30.0),
            ("gpt-5.5-pro", 30.0, 30.0, 180.0),
            ("gpt-5.4-pro", 30.0, 30.0, 180.0),
            ("gpt-5.2-pro", 21.0, 21.0, 168.0),
            ("gemini-4-carbon", 4.0, 0.20, 20.0),
            ("gemini-4-neon", 3.0, 0.15, 15.0),
            ("gemini-4-hydrogen", 1.5, 0.075, 7.5),
        ] {
            let price = price_for(model).unwrap_or_else(|| panic!("{model} has no price"));
            assert!(
                close(price.input, input) && close(price.cache_read, cache_read) && close(price.output, output),
                "{model}: {price:?}"
            );
        }
        // OpenAI charges a quarter more than the input price to write the cache, from 5.6 on.
        assert_eq!(price_for("gpt-6.2-sol").unwrap().cache_write_5m, 2.5);
        assert_eq!(price_for("gpt-5.6-sol").unwrap().cache_write_5m, 6.25);
        assert_eq!(price_for("gpt-5.5").unwrap().cache_write_5m, 5.0);
    }

    #[test]
    fn a_claude_version_nobody_priced_has_no_price() {
        for model in [
            "claude-opus-5-7",
            "claude-opus-4-9",
            "claude-sonnet-5-7",
            "claude-fable-5-3",
            "claude-haiku-5-6",
        ] {
            assert_eq!(price_for(model), None, "{model}");
        }
        assert!(price_for("claude-opus-5-20260301").is_some(), "a dated id");
    }

    #[test]
    fn haiku_5_5_costs_five_times_as_much_past_100k_of_prompt() {
        let prompt = |cache_read| TokenUsage {
            input: 40_000,
            output: 10_000,
            cache_read,
            ..Default::default()
        };
        assert!(close(cost_usd("claude-haiku-5-5", &prompt(60_000)).unwrap(), 0.0096));
        assert!(close(
            cost_usd("claude-haiku-5-5", &prompt(60_001)).unwrap(),
            0.04800005
        ));
    }

    #[test]
    fn the_flash_launch_prices_end_with_2026() {
        let u = TokenUsage {
            input: 1_000_000,
            output: 1_000_000,
            ..Default::default()
        };
        let cost = |model, at: &str| cost_usd_at(model, &u, at.parse().unwrap()).unwrap();
        for model in ["gemini-3.8-flash", "gemini-3.6-flash"] {
            assert!(close(cost(model, "2026-12-31T23:59:59Z"), 4.5), "{model}");
            assert!(close(cost(model, "2027-01-01T00:00:00Z"), 9.0), "{model}");
        }
        assert!(close(cost("gemini-3.1-pro-preview", "2027-01-01T00:00:00Z"), 14.0));
    }

    #[test]
    fn unknown_model_has_no_cost() {
        assert_eq!(cost_usd("<synthetic>", &TokenUsage::default()), None);
        assert_eq!(
            cost_usd(
                "gpt-9",
                &TokenUsage {
                    input: 5,
                    ..Default::default()
                }
            ),
            None
        );
    }
}
