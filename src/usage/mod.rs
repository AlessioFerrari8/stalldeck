//! What the agents used (spec §6): every billed message with its time, project, model, tokens
//! and price, as the transcripts on the disk tell it. Built only with stalltop, whose price
//! table is the one thing asked of it.

pub mod claude_reader;

use crate::model::{Agent, TokenUsage};
use chrono::{DateTime, Utc};

/// One billed message.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageRecord {
    pub at: DateTime<Utc>,
    pub agent: Agent,
    pub project: String,
    /// The model's full id, as the transcript names it.
    pub model: String,
    pub tokens: TokenUsage,
    /// What the message would have cost through the API. `None` for a model without a known price.
    pub cost_usd: Option<f64>,
    /// The id of the session it was billed in; a subagent's messages count in its parent's.
    pub session: String,
}

/// The API price of `tokens`, in dollars. `None` when the price of `model` is not known.
fn cost_usd(model: &str, tokens: &TokenUsage) -> Option<f64> {
    let tokens = stalltop::model::TokenUsage {
        input: tokens.input,
        output: tokens.output,
        cache_write_5m: tokens.cache_write_5m,
        cache_write_1h: tokens.cache_write_1h,
        cache_read: tokens.cache_read,
    };
    stalltop::pricing::cost_usd(model, &tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_of_token_has_its_own_price() {
        let one = TokenUsage::default();
        let kinds = [
            TokenUsage {
                input: 1_000_000,
                ..one
            },
            TokenUsage {
                output: 1_000_000,
                ..one
            },
            TokenUsage {
                cache_write_5m: 1_000_000,
                ..one
            },
            TokenUsage {
                cache_write_1h: 1_000_000,
                ..one
            },
            TokenUsage {
                cache_read: 1_000_000,
                ..one
            },
        ];
        // Sonnet 4: 3 and 15 dollars, 1.25 and 2 times the input to write the cache, 0.1 to read it.
        let prices = kinds.map(|tokens| cost_usd("claude-sonnet-4-5", &tokens).unwrap());
        for (price, expected) in prices.into_iter().zip([3.0, 15.0, 3.75, 6.0, 0.3]) {
            assert!((price - expected).abs() < 1e-9, "{prices:?}");
        }
        assert_eq!(cost_usd("a-model-nobody-knows", &kinds[0]), None);
    }
}
