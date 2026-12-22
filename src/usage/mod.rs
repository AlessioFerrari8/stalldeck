//! What the agents used (spec §6): every billed message with its time, project, model, tokens
//! and price, as the transcripts on the disk tell it. Built only with stalltop, whose price
//! table is the one thing asked of it.

pub mod claude_reader;

use crate::model::{Agent, TokenUsage};
use chrono::{DateTime, NaiveDate, Utc};
use std::collections::{BTreeMap, HashMap};
use std::ops::RangeInclusive;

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

/// The sums of a group of billed messages: tokens and price of the priced ones, how many
/// messages were counted and how many of them had no price.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageTotals {
    pub tokens: TokenUsage,
    pub cost_usd: f64,
    pub messages: usize,
    pub unpriced: usize,
}

impl UsageTotals {
    /// Adds `record` to the sums. The price goes through a bucket that sorts the costs before
    /// adding them, so that the total does not depend on the order the records arrived in.
    fn add(&mut self, record: &UsageRecord) {
        let tokens = &mut self.tokens;
        tokens.input += record.tokens.input;
        tokens.output += record.tokens.output;
        tokens.cache_write_5m += record.tokens.cache_write_5m;
        tokens.cache_write_1h += record.tokens.cache_write_1h;
        tokens.cache_read += record.tokens.cache_read;
        self.messages += 1;
        if record.cost_usd.is_none() {
            self.unpriced += 1;
        }
    }
}

#[derive(Default)]
struct Bucket {
    totals: UsageTotals,
    costs: Vec<f64>,
}

impl Bucket {
    fn add(&mut self, record: &UsageRecord) {
        self.totals.add(record);
        if let Some(cost) = record.cost_usd {
            self.costs.push(cost);
        }
    }

    fn finish(mut self) -> UsageTotals {
        self.costs.sort_by(f64::total_cmp);
        let mut cost_usd = 0.0;
        for cost in self.costs {
            cost_usd += cost;
        }
        self.totals.cost_usd = cost_usd;
        self.totals
    }
}

/// One local day of usage.
#[derive(Debug, Clone, PartialEq)]
pub struct DayUsage {
    pub day: NaiveDate,
    pub totals: UsageTotals,
}

/// One named group (a project or a model) with its sums.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageGroup {
    pub name: String,
    pub totals: UsageTotals,
}

/// Usage per local day, oldest first. `day_of` gives the local day of an instant: production
/// passes a closure over the machine's zone, tests a fixed offset or a rule that jumps, so no
/// process-wide timezone or clock is read here. With a range, every day of the range is present,
/// empty ones included; without one only the days that have a message are.
pub fn by_day(
    records: &[UsageRecord],
    day_of: impl Fn(DateTime<Utc>) -> NaiveDate,
    range: Option<RangeInclusive<NaiveDate>>,
) -> Vec<DayUsage> {
    let mut days: BTreeMap<NaiveDate, Bucket> = BTreeMap::new();
    if let Some(range) = &range {
        let mut day = *range.start();
        while day <= *range.end() {
            days.entry(day).or_default();
            let Some(next) = day.succ_opt() else { break };
            day = next;
        }
    }
    for record in records {
        let day = day_of(record.at);
        if let Some(range) = &range
            && !range.contains(&day)
        {
            continue;
        }
        days.entry(day).or_default().add(record);
    }
    days.into_iter()
        .map(|(day, bucket)| DayUsage {
            day,
            totals: bucket.finish(),
        })
        .collect()
}

/// Usage per project: the largest price first, then the most tokens, then the name.
/// Groups with no priced message come last, still in that order among themselves.
pub fn by_project(records: &[UsageRecord]) -> Vec<UsageGroup> {
    grouped(records, |record| record.project.clone())
}

/// Usage per model, ordered as [`by_project`].
pub fn by_model(records: &[UsageRecord]) -> Vec<UsageGroup> {
    grouped(records, |record| record.model.clone())
}

fn grouped(records: &[UsageRecord], name_of: impl Fn(&UsageRecord) -> String) -> Vec<UsageGroup> {
    let mut groups: HashMap<String, Bucket> = HashMap::new();
    for record in records {
        groups.entry(name_of(record)).or_default().add(record);
    }
    let mut groups: Vec<UsageGroup> = groups
        .into_iter()
        .map(|(name, bucket)| UsageGroup {
            name,
            totals: bucket.finish(),
        })
        .collect();
    groups.sort_by(|a, b| {
        let a_unpriced = a.totals.unpriced == a.totals.messages;
        let b_unpriced = b.totals.unpriced == b.totals.messages;
        a_unpriced
            .cmp(&b_unpriced)
            .then_with(|| b.totals.cost_usd.total_cmp(&a.totals.cost_usd))
            .then_with(|| b.totals.tokens.total().cmp(&a.totals.tokens.total()))
            .then_with(|| a.name.cmp(&b.name))
    });
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeDelta, TimeZone};

    fn base() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap()
    }

    fn rec(minute: i64, project: &str, model: &str, output: u64, cost: Option<f64>) -> UsageRecord {
        UsageRecord {
            at: base() + TimeDelta::minutes(minute),
            agent: Agent::Claude,
            project: project.to_string(),
            model: model.to_string(),
            tokens: TokenUsage {
                output,
                ..TokenUsage::default()
            },
            cost_usd: cost,
            session: "s1".to_string(),
        }
    }

    fn totals(cost: f64, messages: usize, unpriced: usize, output: u64) -> UsageTotals {
        UsageTotals {
            tokens: TokenUsage {
                output,
                ..TokenUsage::default()
            },
            cost_usd: cost,
            messages,
            unpriced,
        }
    }

    fn date(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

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

    #[test]
    fn by_day_uses_local_dates() {
        let zone = chrono::FixedOffset::east_opt(2 * 3600).unwrap();
        // 23:30Z is 01:30 the next day there; the range also asks for a day with no message.
        let records = [
            UsageRecord {
                at: "2026-12-01T23:30:00Z".parse().unwrap(),
                ..rec(0, "api", "m", 100, Some(1.0))
            },
            UsageRecord {
                at: "2026-12-01T22:30:00Z".parse().unwrap(),
                ..rec(0, "api", "m", 200, Some(2.0))
            },
            UsageRecord {
                at: "2026-12-02T22:30:00Z".parse().unwrap(),
                ..rec(0, "api", "m", 300, Some(3.0))
            },
        ];
        let days = by_day(
            &records,
            |at| at.with_timezone(&zone).date_naive(),
            Some(date(2026, 12, 1)..=date(2026, 12, 3)),
        );
        let keys: Vec<NaiveDate> = days.iter().map(|d| d.day).collect();
        assert_eq!(keys, [date(2026, 12, 1), date(2026, 12, 2), date(2026, 12, 3)]);
        assert_eq!(days[0].totals, UsageTotals::default());
        assert_eq!(days[1].totals, totals(3.0, 2, 0, 300));
        assert_eq!(days[2].totals, totals(3.0, 1, 0, 300));
        // Without a range only the days that have a message are in the answer.
        let only = by_day(&records, |at| at.with_timezone(&zone).date_naive(), None);
        assert_eq!(
            only.iter().map(|d| d.day).collect::<Vec<_>>(),
            [date(2026, 12, 2), date(2026, 12, 3)]
        );
    }

    #[test]
    fn by_day_follows_a_change_of_the_clock() {
        // The offset jumps from +1 to +2 at 01:00Z on 29 March (a rule like a DST change), without
        // touching the process's zone. The day of an instant is asked per instant, not fixed at now.
        let switch: DateTime<Utc> = "2026-03-29T01:00:00Z".parse().unwrap();
        let day_of = move |at: DateTime<Utc>| {
            let offset = if at < switch { 1 } else { 2 };
            (at + TimeDelta::hours(offset)).date_naive()
        };
        let records = [
            UsageRecord {
                at: "2026-03-28T22:30:00Z".parse().unwrap(),
                ..rec(0, "api", "m", 10, Some(1.0))
            },
            UsageRecord {
                at: "2026-03-29T22:30:00Z".parse().unwrap(),
                ..rec(0, "api", "m", 20, Some(2.0))
            },
        ];
        // Before the jump +1 puts 22:30Z on the 28th; after it +2 puts 22:30Z on the 30th.
        let days = by_day(&records, day_of, Some(date(2026, 3, 28)..=date(2026, 3, 30)));
        let keys: Vec<NaiveDate> = days.iter().map(|d| d.day).collect();
        assert_eq!(keys, [date(2026, 3, 28), date(2026, 3, 29), date(2026, 3, 30)]);
        assert_eq!(days[0].totals.messages, 1);
        assert_eq!(days[1].totals, UsageTotals::default());
        assert_eq!(days[2].totals.messages, 1);
    }

    #[test]
    fn by_project_and_by_model_sum() {
        let records = vec![
            rec(0, "api", "opus", 100, Some(1.0)),
            rec(1, "api", "sonnet", 50, Some(0.5)),
            rec(2, "web", "sonnet", 50, Some(2.0)),
            rec(3, "free", "mystery", 10_000, None),
        ];
        let projects = by_project(&records);
        let names: Vec<&str> = projects.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["web", "api", "free"], "unpriced groups last");
        assert_eq!(projects[0].totals, totals(2.0, 1, 0, 50));
        assert_eq!(projects[1].totals, totals(1.5, 2, 0, 150));
        assert_eq!(projects[2].totals, totals(0.0, 1, 1, 10_000));

        let models = by_model(&records);
        let names: Vec<&str> = models.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["sonnet", "opus", "mystery"]);
        assert_eq!(models[0].totals, totals(2.5, 2, 0, 100));
        assert_eq!(models[1].totals, totals(1.0, 1, 0, 100));
        assert_eq!(models[2].totals, totals(0.0, 1, 1, 10_000));

        // The sums do not depend on the order of the records, down to the last bit.
        let mut reversed = records.clone();
        reversed.reverse();
        assert_eq!(by_project(&reversed), projects);
        assert_eq!(by_model(&reversed), models);
    }

    #[test]
    fn unpriced_messages_are_counted_not_summed() {
        let records = [
            rec(0, "api", "opus", 100, Some(1.0)),
            rec(1, "api", "sonnet", 50, None),
            rec(2, "api", "mystery", 70, None),
            rec(3, "free", "mystery", 10_000, None),
        ];
        let projects = by_project(&records);
        assert_eq!(projects[0].name, "api");
        assert_eq!(projects[0].totals, totals(1.0, 3, 2, 220));
        assert_eq!(projects[1].name, "free");
        assert_eq!(projects[1].totals, totals(0.0, 1, 1, 10_000));
        let models = by_model(&records);
        assert_eq!(models[0].name, "opus");
        assert_eq!(models[0].totals, totals(1.0, 1, 0, 100));
        let api = by_project(&records).remove(0);
        assert_eq!(api.totals.messages, api.totals.unpriced + 1);
    }
}
