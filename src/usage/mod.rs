//! What the agents used (spec §6): every billed message with its time, project, model, tokens
//! and price, as the transcripts on the disk tell it. Built only with stalltop, whose price
//! table is the one thing asked of it.

pub mod claude_reader;

use crate::limits::{Shown, Window};
use crate::model::{Agent, TokenUsage};
use chrono::{DateTime, Datelike, Days, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta, Utc, Weekday};
use std::collections::{BTreeMap, HashMap};
use std::ops::RangeInclusive;

/// The estimated Claude window is five hours; the week seven days.
const BLOCK: TimeDelta = TimeDelta::hours(5);
const WEEK: TimeDelta = TimeDelta::days(7);
/// Two reset times this close name the same window, as in the limits dock (spec §6.5.4).
const SAME_WINDOW: TimeDelta = TimeDelta::minutes(2);
/// A reported reading with no reset is the current window for this long.
const NO_RESET_TTL: TimeDelta = TimeDelta::minutes(30);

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

/// A limit message as the estimates use it: which window it names, when it was seen and when it
/// says the window resets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LimitHit {
    pub window: Window,
    pub at: DateTime<Utc>,
    pub reset_at: Option<DateTime<Utc>>,
}

/// A window of time with the Claude usage inside it.
#[derive(Debug, Clone, PartialEq)]
pub struct Estimate {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub totals: UsageTotals,
}

/// Adds the Claude records of `records` inside `[start, end)` and no later than `now`.
fn totals_in<'a>(
    records: impl IntoIterator<Item = &'a UsageRecord>,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    now: DateTime<Utc>,
) -> UsageTotals {
    let mut bucket = Bucket::default();
    for record in records {
        if record.agent == Agent::Claude && record.at >= start && record.at < end && record.at <= now {
            bucket.add(record);
        }
    }
    bucket.finish()
}

/// The Claude records up to `now`, in time order.
fn claude_records(records: &[UsageRecord], now: DateTime<Utc>) -> Vec<&UsageRecord> {
    let mut found: Vec<&UsageRecord> = records
        .iter()
        .filter(|record| record.agent == Agent::Claude && record.at <= now)
        .collect();
    found.sort_by_key(|record| record.at);
    found
}

/// The start of the UTC hour that `at` falls in. Windows are UTC hours because a window is an
/// instant, not a local thing.
fn floor_hour(at: DateTime<Utc>) -> DateTime<Utc> {
    let hour = 3600;
    let seconds = at.timestamp().div_euclid(hour) * hour;
    DateTime::from_timestamp(seconds, 0).unwrap_or(at)
}

/// The current Claude five-hour window, if one is open at `now`. Without a hint a window starts at
/// the first Claude message after the previous one ended, floored to the UTC hour, and lasts five
/// hours. A five-hour `LimitHit` whose reset time is in the future and no more than five hours
/// ahead anchors the window ending at that reset (it starts five hours before it) and sets the
/// boundary for the windows after it; an old hint does not move a later window. There is no window
/// after a gap: the answer is `None`, never a window made up from `now`.
pub fn block_5h(records: &[UsageRecord], now: DateTime<Utc>, hint: Option<&LimitHit>) -> Option<Estimate> {
    let claude = claude_records(records, now);
    let anchor = hint
        .filter(|hit| hit.window == Window::FiveHour && hit.at <= now)
        .and_then(|hit| hit.reset_at)
        .map(|reset| (reset - BLOCK, reset))
        // A reset in the past has a start before now too: it is kept as a boundary for later
        // windows. A reset more than five hours ahead starts after now and is no anchor.
        .filter(|(start, _end)| now >= *start);
    if let Some((start, end)) = anchor {
        if now < end {
            let totals = totals_in(claude.iter().copied(), start, end, now);
            return Some(Estimate { start, end, totals });
        }
        let after: Vec<&UsageRecord> = claude.into_iter().filter(|record| record.at >= end).collect();
        return current_block(&after, now, Some(end));
    }
    current_block(&claude, now, None)
}

/// The window opened by `records` (already only Claude, in time order and no later than `now`)
/// that is open at `now`, if any. `not_before` is the end of an anchored window, so a window
/// after it never starts earlier than that boundary even when the hour floor would.
fn current_block(records: &[&UsageRecord], now: DateTime<Utc>, not_before: Option<DateTime<Utc>>) -> Option<Estimate> {
    let mut block: Option<(DateTime<Utc>, DateTime<Utc>)> = None;
    let mut boundary = not_before;
    for record in records {
        if record.at > now {
            break;
        }
        let opens = block.is_none_or(|(_, end)| record.at >= end);
        if opens {
            let mut start = floor_hour(record.at);
            if let Some(bound) = boundary
                && start < bound
            {
                start = bound;
            }
            let end = start + BLOCK;
            block = Some((start, end));
            boundary = Some(end);
        }
    }
    let (start, end) = block?;
    if now < start || now >= end {
        return None;
    }
    let totals = totals_in(records.iter().copied(), start, end, now);
    Some(Estimate { start, end, totals })
}

/// The Claude week at `now`: seven days back from `now` by default; anchored by a reported weekly
/// reset (`Shown` of the weekly window) when one survives, else by the configured weekday and
/// local time, else rolling. The configured reset is a local wall-clock time converted with
/// `local_day` and `local_instant` (closures rather than the process zone, so a clock change is
/// just a rule the caller supplies and no timezone is read here); over a change of the clock the
/// week still starts at that local time. `reported` beats `configured` when both are known.
pub fn week(
    records: &[UsageRecord],
    now: DateTime<Utc>,
    reported: Option<&Shown>,
    configured: Option<(Weekday, NaiveTime)>,
    local_day: impl Fn(DateTime<Utc>) -> NaiveDate,
    local_instant: impl Fn(NaiveDateTime) -> Option<DateTime<Utc>>,
) -> Estimate {
    let anchored = reported
        .and_then(|shown| shown.resets_at)
        .filter(|reset| *reset > now && *reset - now <= Window::Weekly.max_ahead())
        .map(|reset| (reset - WEEK, reset));
    let (start, end) = anchored
        .or_else(|| {
            configured.and_then(|(weekday, time)| configured_week(now, weekday, time, &local_day, &local_instant))
        })
        .unwrap_or((now - WEEK, now));
    let totals = totals_in(records.iter(), start, end, now);
    Estimate { start, end, totals }
}

/// The local week containing `now` that resets on `weekday` at `time`.
fn configured_week(
    now: DateTime<Utc>,
    weekday: Weekday,
    time: NaiveTime,
    local_day: impl Fn(DateTime<Utc>) -> NaiveDate,
    local_instant: impl Fn(NaiveDateTime) -> Option<DateTime<Utc>>,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let today = local_day(now);
    let days_back = (today.weekday().num_days_from_monday() + 7 - weekday.num_days_from_monday()) % 7;
    let mut date = today.checked_sub_days(Days::new(u64::from(days_back)))?;
    let mut start = local_instant(date.and_time(time))?;
    if start > now {
        date = date.checked_sub_days(Days::new(7))?;
        start = local_instant(date.and_time(time))?;
    }
    let next = local_instant(date.checked_add_days(Days::new(7))?.and_time(time))?;
    Some((start, next))
}

/// `used / threshold`, or `None` when there is no threshold or it is not a positive finite
/// number. Without a threshold the UI shows the amount used and no percentage.
pub fn fraction(used: f64, threshold: Option<f64>) -> Option<f64> {
    let threshold = threshold?;
    if !threshold.is_finite() || threshold <= 0.0 || !used.is_finite() {
        return None;
    }
    Some(used / threshold)
}

/// What the window named by `hit` had used at the moment of the limit message: dollars and tokens
/// of the priced and unpriced records alike, in a [`UsageTotals`]. `None` for a window that has
/// no such estimate (`Quota`, `Daily`). Nothing is stored; the caller offers this as a threshold.
pub fn calibration(hit: &LimitHit, records: &[UsageRecord]) -> Option<UsageTotals> {
    match hit.window {
        Window::FiveHour => block_5h(records, hit.at, Some(hit)).map(|estimate| estimate.totals),
        Window::Weekly => {
            let (start, end) = hit
                .reset_at
                .filter(|reset| *reset > hit.at && *reset - hit.at <= Window::Weekly.max_ahead())
                .map(|reset| (reset - WEEK, reset))
                .unwrap_or((hit.at - WEEK, hit.at + TimeDelta::nanoseconds(1)));
            Some(totals_in(records.iter(), start, end, hit.at))
        }
        Window::Quota | Window::Daily => None,
    }
}

/// Whether the estimate for the window ending at `estimate_end` may be shown, or the reported
/// reading covering it hides it (spec §6.5.4: a reported reading replaces the estimate for the
/// same window). One function decides, so the header, the dialog and the alerts cannot disagree.
/// A reported reset within two minutes of the estimate's end covers it; a reading with no reset
/// covers the current window for 30 minutes; a reading whose reset is past does not.
pub fn estimate_offered(reported: Option<&Shown>, estimate_end: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    let Some(shown) = reported else {
        return true;
    };
    match shown.resets_at {
        Some(reset) => reset <= now || (reset - estimate_end).abs() > SAME_WINDOW,
        None => now - shown.observed_at > NO_RESET_TTL,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::Source;
    use chrono::{NaiveDateTime, NaiveTime, TimeDelta, TimeZone, Weekday};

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

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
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

    fn msg(text: &str, output: u64, cost: Option<f64>) -> UsageRecord {
        let mut record = rec(0, "api", "m", output, cost);
        record.at = text.parse().unwrap();
        record
    }

    type DayOf = Box<dyn Fn(DateTime<Utc>) -> NaiveDate>;
    type InstantOf = Box<dyn Fn(NaiveDateTime) -> Option<DateTime<Utc>>>;

    fn fixed_zone(hours: i32) -> (DayOf, InstantOf) {
        let one = chrono::FixedOffset::east_opt(hours * 3600).unwrap();
        let two = chrono::FixedOffset::east_opt(hours * 3600).unwrap();
        (
            Box::new(move |at: DateTime<Utc>| at.with_timezone(&one).date_naive()),
            Box::new(move |local: NaiveDateTime| {
                two.from_local_datetime(&local)
                    .single()
                    .map(|at| at.with_timezone(&Utc))
            }),
        )
    }

    fn shown(resets_at: Option<DateTime<Utc>>, observed_at: DateTime<Utc>) -> Shown {
        Shown {
            used_pct: 62.0,
            resets_at,
            source: Source::StatusLine,
            observed_at,
        }
    }

    #[test]
    fn block_starts_at_first_message_floored_to_the_hour() {
        let records = [
            msg("2026-12-15T10:15:00Z", 10, Some(1.0)),
            msg("2026-12-15T10:45:00Z", 20, Some(2.0)),
            UsageRecord {
                agent: Agent::Codex,
                ..msg("2026-12-15T10:05:00Z", 40, Some(4.0))
            },
        ];
        let block = block_5h(&records, utc("2026-12-15T11:00:00Z"), None).unwrap();
        assert_eq!(block.start, utc("2026-12-15T10:00:00Z"));
        assert_eq!(block.end, utc("2026-12-15T15:00:00Z"));
        assert_eq!(block.totals, totals(3.0, 2, 0, 30));
    }

    #[test]
    fn block_ends_after_five_hours() {
        let records = [msg("2026-12-15T10:15:00Z", 10, Some(1.0))];
        let open = block_5h(&records, utc("2026-12-15T14:59:59Z"), None).unwrap();
        assert_eq!(open.start, utc("2026-12-15T10:00:00Z"));
        assert_eq!(open.end, utc("2026-12-15T15:00:00Z"));
        assert!(block_5h(&records, utc("2026-12-15T15:00:00Z"), None).is_none());
        assert!(block_5h(&records, utc("2026-12-15T17:00:00Z"), None).is_none());
    }

    #[test]
    fn a_gap_starts_a_new_block() {
        let records = [
            msg("2026-12-15T10:15:00Z", 10, Some(1.0)),
            msg("2026-12-15T20:20:00Z", 5, Some(0.5)),
        ];
        assert!(block_5h(&records, utc("2026-12-15T17:00:00Z"), None).is_none());
        let block = block_5h(&records, utc("2026-12-15T20:30:00Z"), None).unwrap();
        assert_eq!(block.start, utc("2026-12-15T20:00:00Z"));
        assert_eq!(block.end, utc("2026-12-16T01:00:00Z"));
        assert_eq!(block.totals, totals(0.5, 1, 0, 5));

        // A message exactly at the end of a block starts the next one, and is not in the old one.
        let boundary = [
            msg("2026-12-15T10:15:00Z", 10, Some(1.0)),
            msg("2026-12-15T15:00:00Z", 8, None),
        ];
        let next = block_5h(&boundary, utc("2026-12-15T15:30:00Z"), None).unwrap();
        assert_eq!(next.start, utc("2026-12-15T15:00:00Z"));
        assert_eq!(next.end, utc("2026-12-15T20:00:00Z"));
        assert_eq!(next.totals, totals(0.0, 1, 1, 8));
    }

    #[test]
    fn limit_hit_reanchors_the_block() {
        // Without the hint the first message at 08:30 would open 08:00–13:00.
        let records = [
            msg("2026-12-15T08:30:00Z", 1, Some(1.0)),
            msg("2026-12-15T09:00:00Z", 1, Some(1.0)),
            msg("2026-12-15T09:30:00Z", 2, Some(2.0)),
            msg("2026-12-15T10:30:00Z", 4, Some(4.0)),
            msg("2026-12-15T13:00:00Z", 8, Some(8.0)),
            msg("2026-12-15T14:00:00Z", 16, Some(16.0)),
        ];
        let hit = LimitHit {
            window: Window::FiveHour,
            at: utc("2026-12-15T10:00:00Z"),
            reset_at: Some(utc("2026-12-15T14:00:00Z")),
        };
        let block = block_5h(&records, utc("2026-12-15T13:30:00Z"), Some(&hit)).unwrap();
        assert_eq!(block.start, utc("2026-12-15T09:00:00Z"));
        assert_eq!(block.end, utc("2026-12-15T14:00:00Z"));
        // 08:30 is before the anchored window; 14:00 is its end and does not belong.
        assert_eq!(block.totals, totals(15.0, 4, 0, 15));

        // A weekly reset days ahead is no anchor for the five-hour window.
        let weekly = LimitHit {
            window: Window::Weekly,
            at: utc("2026-12-15T10:00:00Z"),
            reset_at: Some(utc("2026-12-18T14:00:00Z")),
        };
        let natural = block_5h(&records, utc("2026-12-15T12:00:00Z"), Some(&weekly)).unwrap();
        assert_eq!(natural.start, utc("2026-12-15T08:00:00Z"));
        assert_eq!(natural.end, utc("2026-12-15T13:00:00Z"));

        // A reset more than five hours ahead is no anchor either.
        let far = LimitHit {
            reset_at: Some(utc("2026-12-15T19:00:00Z")),
            ..hit
        };
        let natural = block_5h(&records, utc("2026-12-15T12:00:00Z"), Some(&far)).unwrap();
        assert_eq!(natural.start, utc("2026-12-15T08:00:00Z"));

        // The anchor holds for the windows after the one it names.
        let past = LimitHit {
            reset_at: Some(utc("2026-12-15T10:00:00Z")),
            ..hit
        };
        let after = block_5h(&records, utc("2026-12-15T13:30:00Z"), Some(&past)).unwrap();
        assert_eq!(after.start, utc("2026-12-15T10:00:00Z"));
        assert_eq!(after.end, utc("2026-12-15T15:00:00Z"));
        assert_eq!(after.totals, totals(12.0, 2, 0, 12));

        // An old hint does not move a later window.
        let today = [
            msg("2026-12-15T10:15:00Z", 10, Some(1.0)),
            msg("2026-12-15T10:45:00Z", 20, Some(2.0)),
        ];
        let old = LimitHit {
            window: Window::FiveHour,
            at: utc("2026-12-14T12:00:00Z"),
            reset_at: Some(utc("2026-12-14T14:00:00Z")),
        };
        let block = block_5h(&today, utc("2026-12-15T11:00:00Z"), Some(&old)).unwrap();
        assert_eq!(block.start, utc("2026-12-15T10:00:00Z"));
        assert_eq!(block.end, utc("2026-12-15T15:00:00Z"));

        // A reset at a quarter of the hour holds that boundary for the window after it too.
        let quarter = LimitHit {
            reset_at: Some(utc("2026-12-15T10:15:00Z")),
            ..hit
        };
        let later = [
            msg("2026-12-15T08:00:00Z", 1, Some(1.0)),
            msg("2026-12-15T10:30:00Z", 2, Some(2.0)),
        ];
        let after = block_5h(&later, utc("2026-12-15T12:00:00Z"), Some(&quarter)).unwrap();
        assert_eq!(after.start, utc("2026-12-15T10:15:00Z"));
        assert_eq!(after.end, utc("2026-12-15T15:15:00Z"));
        assert_eq!(after.totals, totals(2.0, 1, 0, 2));
    }

    #[test]
    fn week_is_rolling_without_anchor() {
        let now = utc("2026-12-15T12:00:00Z");
        let records = [
            msg("2026-12-08T11:59:59Z", 1, Some(1.0)),
            msg("2026-12-08T12:00:00Z", 2, Some(2.0)),
            msg("2026-12-14T12:00:00Z", 4, Some(4.0)),
            msg("2026-12-15T12:00:00Z", 8, Some(8.0)),
            UsageRecord {
                agent: Agent::Codex,
                ..msg("2026-12-14T12:00:00Z", 100, Some(100.0))
            },
        ];
        let (day_of, instant_of) = fixed_zone(0);
        let rolling = week(&records, now, None, None, day_of, instant_of);
        assert_eq!(rolling.start, utc("2026-12-08T12:00:00Z"));
        assert_eq!(rolling.end, now);
        // The start belongs, the end does not.
        assert_eq!(rolling.totals, totals(6.0, 2, 0, 6));
    }

    #[test]
    fn week_follows_the_configured_reset() {
        let monday = NaiveTime::from_hms_opt(9, 0, 0).unwrap();
        let (day_of, instant_of) = fixed_zone(1);
        let now = utc("2026-12-16T12:00:00Z"); // Wednesday 13:00 local
        let records = [
            msg("2026-12-13T23:00:00Z", 1, Some(1.0)),
            msg("2026-12-14T08:00:00Z", 2, Some(2.0)), // Monday 09:00 local exactly
            msg("2026-12-16T10:00:00Z", 4, Some(4.0)),
            msg("2026-12-21T08:00:00Z", 8, Some(8.0)),
        ];
        let current = week(&records, now, None, Some((Weekday::Mon, monday)), &day_of, &instant_of);
        assert_eq!(current.start, utc("2026-12-14T08:00:00Z"));
        assert_eq!(current.end, utc("2026-12-21T08:00:00Z"));
        assert_eq!(current.totals, totals(6.0, 2, 0, 6));

        // Before Monday 09:00 local the week still starts at the Monday before.
        let earlier = week(
            &[],
            utc("2026-12-14T07:30:00Z"),
            None,
            Some((Weekday::Mon, monday)),
            &day_of,
            &instant_of,
        );
        assert_eq!(earlier.start, utc("2026-12-07T08:00:00Z"));
        assert_eq!(earlier.end, utc("2026-12-14T08:00:00Z"));
    }

    #[test]
    fn week_follows_the_clock_change() {
        // +2 before 01:00Z on 25 October, +1 after it: the local clock falls back from 03:00 to 02:00.
        let switch = utc("2026-10-25T01:00:00Z");
        let day_of = move |at: DateTime<Utc>| {
            let offset = if at < switch { 2 } else { 1 };
            (at + TimeDelta::hours(offset)).date_naive()
        };
        let instant_of = |local: NaiveDateTime| {
            let local_switch = NaiveDate::from_ymd_opt(2026, 10, 25)
                .unwrap()
                .and_hms_opt(3, 0, 0)
                .unwrap();
            let offset = if local < local_switch { 2 } else { 1 };
            Some(Utc.from_utc_datetime(&local) - TimeDelta::hours(offset))
        };
        let sunday = NaiveTime::from_hms_opt(1, 0, 0).unwrap();
        let now = utc("2026-10-25T11:00:00Z"); // Sunday 12:00 local, after the jump
        let records = [
            msg("2026-10-24T22:59:59Z", 1, Some(1.0)),
            msg("2026-10-24T23:00:00Z", 2, Some(2.0)), // Sunday 01:00 local, before the jump (+2)
            msg("2026-10-25T10:00:00Z", 4, Some(4.0)),
        ];
        let current = week(&records, now, None, Some((Weekday::Sun, sunday)), day_of, instant_of);
        // Using the offset of now (+1) would wrongly put the start at 00:00Z.
        assert_eq!(current.start, utc("2026-10-24T23:00:00Z"));
        assert_eq!(current.end, utc("2026-11-01T00:00:00Z"));
        assert_eq!(current.totals, totals(6.0, 2, 0, 6));
    }

    #[test]
    fn no_threshold_means_no_fraction() {
        assert_eq!(fraction(12.3, None), None);
        assert_eq!(fraction(12.3, Some(0.0)), None);
        assert_eq!(fraction(12.3, Some(-5.0)), None);
        assert_eq!(fraction(12.3, Some(f64::NAN)), None);
        assert_eq!(fraction(12.3, Some(f64::INFINITY)), None);
        assert_eq!(fraction(f64::NAN, Some(40.0)), None);
        assert_eq!(fraction(20.0, Some(40.0)), Some(0.5));
    }

    #[test]
    fn calibration_offers_the_usage_at_the_hit() {
        let records = [
            msg("2026-12-15T08:59:59Z", 1, Some(1.0)),
            msg("2026-12-15T09:00:00Z", 2, Some(2.0)),
            msg("2026-12-15T10:00:00Z", 4, Some(4.0)),
            msg("2026-12-15T12:00:00Z", 8, Some(8.0)),
            msg("2026-12-15T12:00:00Z", 16, None),
            msg("2026-12-15T13:00:00Z", 32, Some(32.0)),
            msg("2026-12-15T14:00:00Z", 64, Some(64.0)),
        ];
        let five = LimitHit {
            window: Window::FiveHour,
            at: utc("2026-12-15T12:00:00Z"),
            reset_at: Some(utc("2026-12-15T14:00:00Z")),
        };
        assert_eq!(calibration(&five, &records), Some(totals(14.0, 4, 1, 30)));

        let weekly_records = [
            msg("2026-12-11T07:59:59Z", 1, Some(1.0)),
            msg("2026-12-11T08:00:00Z", 1, Some(1.0)),
            msg("2026-12-12T10:00:00Z", 2, Some(2.0)),
            msg("2026-12-15T12:00:00Z", 4, Some(4.0)),
            msg("2026-12-16T10:00:00Z", 8, Some(8.0)),
            msg("2026-12-18T08:00:00Z", 16, Some(16.0)),
        ];
        let weekly = LimitHit {
            window: Window::Weekly,
            at: utc("2026-12-15T12:00:00Z"),
            reset_at: Some(utc("2026-12-18T08:00:00Z")),
        };
        assert_eq!(calibration(&weekly, &weekly_records), Some(totals(7.0, 3, 0, 7)));
        let quota = LimitHit {
            window: Window::Quota,
            ..five
        };
        assert_eq!(calibration(&quota, &records), None);
    }

    #[test]
    fn a_reported_weekly_reset_anchors_the_week() {
        let reset = utc("2026-12-18T08:00:00Z");
        let now = utc("2026-12-15T12:00:00Z");
        let reported = shown(Some(reset), now - TimeDelta::minutes(1));
        let monday = NaiveTime::from_hms_opt(9, 0, 0).unwrap();
        let (day_of, instant_of) = fixed_zone(1);
        let records = [
            msg("2026-12-11T07:59:59Z", 1, Some(1.0)),
            msg("2026-12-11T08:00:00Z", 2, Some(2.0)),
            msg("2026-12-15T10:00:00Z", 4, Some(4.0)),
            msg("2026-12-18T08:00:00Z", 8, Some(8.0)),
        ];
        let anchored = week(
            &records,
            now,
            Some(&reported),
            Some((Weekday::Mon, monday)),
            &day_of,
            &instant_of,
        );
        assert_eq!(anchored.start, utc("2026-12-11T08:00:00Z"));
        assert_eq!(anchored.end, reset);
        assert_eq!(anchored.totals, totals(6.0, 2, 0, 6));

        // A reported reset in the past does not anchor; the configured reset does.
        let past = shown(Some(utc("2026-12-14T08:00:00Z")), now);
        let configured = week(
            &records,
            now,
            Some(&past),
            Some((Weekday::Mon, monday)),
            &day_of,
            &instant_of,
        );
        assert_eq!(configured.start, utc("2026-12-14T08:00:00Z"));
        assert_eq!(configured.end, utc("2026-12-21T08:00:00Z"));
    }

    #[test]
    fn an_estimate_is_offered_only_without_a_reported_reading() {
        let now = utc("2026-12-15T12:00:00Z");
        let end = utc("2026-12-15T15:00:00Z");
        assert!(estimate_offered(None, end, now));
        let same = shown(Some(end + TimeDelta::minutes(1)), now);
        assert!(!estimate_offered(Some(&same), end, now));
        let too_far = shown(Some(end + TimeDelta::minutes(3)), now);
        assert!(estimate_offered(Some(&too_far), end, now));
        let other = shown(Some(now + TimeDelta::hours(8)), now);
        assert!(estimate_offered(Some(&other), end, now));
        let past = shown(Some(now - TimeDelta::minutes(1)), now);
        assert!(estimate_offered(Some(&past), end, now));
        let no_reset = shown(None, now - TimeDelta::minutes(5));
        assert!(!estimate_offered(Some(&no_reset), end, now));
        let old_no_reset = shown(None, now - TimeDelta::minutes(45));
        assert!(estimate_offered(Some(&old_no_reset), end, now));
    }

    #[test]
    fn records_out_of_order_and_two_in_a_second_are_summed() {
        let records = [
            msg("2026-12-15T10:10:00Z", 4, Some(4.0)),
            msg("2026-12-15T09:30:00Z", 1, Some(1.0)),
            msg("2026-12-15T10:10:00Z", 2, Some(2.0)),
        ];
        let block = block_5h(&records, utc("2026-12-15T10:30:00Z"), None).unwrap();
        assert_eq!(block.start, utc("2026-12-15T09:00:00Z"));
        assert_eq!(block.end, utc("2026-12-15T14:00:00Z"));
        assert_eq!(block.totals, totals(7.0, 3, 0, 7));
    }
}
