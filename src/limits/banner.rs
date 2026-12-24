//! Limit messages on a pane's screen (spec §6.5.7), and the quota in Gemini's footer. Pure: the
//! clock and the local offset are passed in.

use super::LimitAgent;
use super::snapshot::{Reading, Source, Window};
use chrono::{DateTime, Days, FixedOffset, NaiveDate, NaiveTime, TimeZone, Utc};
use unicode_width::UnicodeWidthStr;

/// Claude's hit line: `You've hit your 5-hour limit · resets 9:10pm (Europe/Rome)`.
const CLAUDE_HIT: &str = "You've hit your ";
/// Claude's near-limit banner: `You've used 96% of your 5-hour limit · resets …`.
const CLAUDE_NEAR: &str = "You've used ";
/// Codex's hit, whose time follows `or try again at`.
const CODEX_HIT: &str = "You've hit your usage limit.";
const CODEX_AT: &str = "try again at ";
/// Gemini's dialog, whose time follows `Access resets at`.
const GEMINI_HIT: &str = "Usage limit reached for ";
const GEMINI_AT: &str = "Access resets at ";
/// opencode's message at its free limit, as its session draws it (spec §6.5.16): the hit, the time,
/// and the row under them, which a narrow pane wraps.
const OPENCODE_HIT: &str = "You've used today's free messages.";
const OPENCODE_AT: &str = "They reset at ";
const OPENCODE_NEXT: &str = "Upgrade to OpenCode Go → /connect · Switch model → /models";
/// A row that begins this much further right than opencode's message has nothing but the sidebar on it.
const ASIDE: usize = 30;
/// The header of the quota in Gemini's footer, and two of the others by which a row is known for the
/// footer's.
const QUOTA: &str = "quota";
const FOOTER_HEADERS: [&str; 2] = ["workspace (/directory)", "/model"];
/// Claude's line when a limit is over: a hit before it no longer holds.
const LIMIT_RESET: &str = "Usage limit reset";
/// A message is read from its row and this many rows after it.
const ROWS_AFTER: usize = 3;
/// A match right after one of these is quoted text, not the agent's message.
const QUOTES: [char; 7] = ['"', '\'', '`', '\u{201C}', '\u{201D}', '\u{2018}', '\u{2019}'];

/// The phrases that open the agent's own messages: the pane's agent decides what is read.
fn openings(agent: LimitAgent) -> &'static [&'static str] {
    match agent {
        LimitAgent::Claude => &[CLAUDE_HIT, CLAUDE_NEAR],
        LimitAgent::Codex => &[CODEX_HIT],
        LimitAgent::Gemini => &[GEMINI_HIT],
        LimitAgent::Opencode => &[OPENCODE_HIT],
        LimitAgent::Agy => &[],
    }
}

/// Whether anything is read off the screen of `agent`'s panes.
pub fn reads(agent: LimitAgent) -> bool {
    !openings(agent).is_empty()
}

/// The readings in a pane's text: at most one per window, from its last occurrence. A figure
/// read off the screen is source `Screen`, observed `now`; a time without a zone is in `local`.
/// Gemini's daily quota has no reset time. A time of opencode's that has passed today is returned
/// too, for who remembers what was read: the same words are not tomorrow's time.
pub fn scan(agent: LimitAgent, text: &str, now: DateTime<Utc>, local: FixedOffset) -> Vec<Reading> {
    // Every unquoted occurrence, in order: `Some(phrase)` opens a message, `None` is a reset.
    let mut marks: Vec<(usize, Option<&str>)> = openings(agent)
        .iter()
        .flat_map(|&phrase| text.match_indices(phrase).map(move |(at, _)| (at, Some(phrase))))
        .chain(text.match_indices(LIMIT_RESET).map(|(at, _)| (at, None)))
        .collect();
    marks.sort_by_key(|&(at, _)| at);
    // In text order, each row is found and judged once, so one long row costs its length once.
    let mut rows = Rows::default();
    marks.retain(|&(at, _)| !rows.quoted(text, at));

    let mut readings: Vec<Reading> = Vec::new();
    for (i, &(at, phrase)) in marks.iter().enumerate() {
        let Some(phrase) = phrase else {
            readings.clear();
            continue;
        };
        // The message ends where the next one starts, or after its row and three more.
        let next = marks.get(i + 1).map_or(text.len(), |&(next, _)| next);
        let rows = &text[at..rows_end(text, at, next)];
        let message = collapse(rows);
        let found = match phrase {
            CLAUDE_HIT | CLAUDE_NEAR => claude(&message, now),
            CODEX_HIT => quota(&message, CODEX_AT, false, now, local).map(|t| (Window::Quota, 100.0, t)),
            // Its own message begins its row: behind a border are the user's words or a tool's.
            OPENCODE_HIT => opencode(&message, now, local)
                .filter(|_| begins_row(text, at) && place(&text[at..]) == Some(Place::Last))
                .map(|t| (Window::Quota, 100.0, t)),
            _ => quota(&message, GEMINI_AT, true, now, local).map(|t| (Window::Quota, 100.0, t)),
        };
        let Some((window, used_pct, reset)) = found else {
            continue;
        };
        // A reset in the past (a dated one rolled into next year) or too far ahead is a mis-read.
        if (reset <= now && phrase != OPENCODE_HIT) || reset - now > window.max_ahead() {
            continue;
        }
        if let Some(reading) = Reading::new(agent, window, used_pct, Some(reset), Source::Screen, now) {
            readings.retain(|r| r.window != window);
            readings.push(reading);
        }
    }
    if agent == LimitAgent::Gemini
        && let Some(used) = daily_quota(text)
    {
        readings.extend(Reading::new(agent, Window::Daily, used, None, Source::Screen, now));
    }
    readings
}

/// What Gemini's footer says is used of the day's quota (spec §6.5.15). The footer is two rows, headers
/// over figures, and is the last thing Gemini draws: nothing higher up counts, which keeps out a table in
/// an answer. The quota's figure is told from that of the context, worded alike, by its column.
fn daily_quota(text: &str) -> Option<f64> {
    let mut rows = text.rsplit('\n');
    let (figures, headers) = (rows.next()?, rows.next()?);
    if !cells(headers).any(|(header, ..)| FOOTER_HEADERS.contains(&header)) {
        return None;
    }
    let (_, start, end) = cells(headers).find(|&(header, ..)| header == QUOTA)?;
    // The last column is flush right, so that the two end together, and every other starts where its
    // header does.
    let flush = cells(headers).last().is_some_and(|(header, ..)| header == QUOTA);
    let last = cells(figures).last();
    let under = cells(figures).find(|&cell| cell.1 == start || (flush && cell.2 == end && Some(cell) == last))?;
    quota_used(under.0)
}

/// The cells of a row of the footer, which at least two blanks keep apart, each with the screen columns
/// it starts and ends at.
fn cells(row: &str) -> impl Iterator<Item = (&str, usize, usize)> {
    let parts = row.split("  ").scan(0, |at, part| {
        let from = *at;
        *at += part.len() + 2;
        Some((from, part))
    });
    parts.filter_map(move |(from, part)| {
        let cell = part.trim();
        let start = row[..from + part.len() - part.trim_start().len()].width();
        (!cell.is_empty()).then(|| (cell, start, start + cell.width()))
    })
}

/// `12% used` or `limit reached`, as the footer words them.
fn quota_used(cell: &str) -> Option<f64> {
    if cell == "limit reached" {
        return Some(100.0);
    }
    let digits = cell.strip_suffix("% used")?;
    let used: u8 = digits
        .bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| digits.parse().ok())
        .flatten()?;
    (used <= 100).then(|| used.into())
}

/// The rows of the scanned text, walked forward: where the current one starts and whether it
/// is a quote, so marks in text order never look back past the row's start more than once.
#[derive(Default)]
struct Rows {
    /// Where the current row starts, and how far the text has been searched for row ends.
    start: usize,
    searched: usize,
    /// The current row starts with `>`: known once the first mark in it has been judged.
    quote: Option<bool>,
}

impl Rows {
    /// The match at `at` (not before the last one asked about) is quoted: a quote right before
    /// it, or its row starts with `>`.
    fn quoted(&mut self, text: &str, at: usize) -> bool {
        if let Some(i) = text[self.searched..at].rfind('\n') {
            self.start = self.searched + i + 1;
            self.quote = None;
        }
        self.searched = at;
        if text[..at].ends_with(QUOTES) {
            return true;
        }
        // The row's first other character is at or before this mark, so later marks in the
        // same row get the same answer.
        let (start, quote) = (self.start, &mut self.quote);
        *quote.get_or_insert_with(|| {
            text[start..at]
                .trim_start_matches(|c: char| c.is_whitespace() || c == '│')
                .starts_with('>')
        })
    }
}

/// The end of the row holding `at` and of the `ROWS_AFTER` rows after it, at most `next`.
fn rows_end(text: &str, at: usize, next: usize) -> usize {
    text[at..next]
        .match_indices('\n')
        .nth(ROWS_AFTER)
        .map_or(next, |(i, _)| at + i)
}

/// The rows as one line: dialog borders dropped, whitespace collapsed.
fn collapse(rows: &str) -> String {
    rows.replace('│', " ").split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether only blanks come before `at` on its row.
fn begins_row(text: &str, at: usize) -> bool {
    let before = text[..at].trim_end_matches(|c: char| c != '\n' && c.is_whitespace());
    before.is_empty() || before.ends_with('\n')
}

/// The resets of the limits that opencode's session has gone on from: the message is there, and under it
/// a later answer.
pub fn left_behind(agent: LimitAgent, text: &str, now: DateTime<Utc>, local: FixedOffset) -> Vec<DateTime<Utc>> {
    if agent != LimitAgent::Opencode {
        return Vec::new();
    }
    let hits = text.match_indices(OPENCODE_HIT).map(|(at, _)| at);
    let past = hits.filter(|&at| begins_row(text, at) && place(&text[at..]) == Some(Place::Past));
    past.filter_map(|at| {
        let message = collapse(&text[at..rows_end(text, at, text.len())]);
        opencode(&message, now, local)
    })
    .collect()
}

/// Where opencode's message stands in its session.
#[derive(PartialEq)]
enum Place {
    /// Nothing has come after it.
    Last,
    /// A later answer has.
    Past,
}

/// Where the message that `text` begins with stands; None for one that is not opencode's own: without
/// the whole row that offers more, or with other text under that row, as in an answer that quotes it.
///
/// Under an error opencode leaves a blank row and then says which agent and model it was (spec §6.5.16);
/// under an answer it says so at once. Looked for by rows: a wide pane has the sidebar on the same ones,
/// to the right.
fn place(text: &str) -> Option<Place> {
    let mut rows = text.split('\n').skip(1);
    let offer = OPENCODE_NEXT.split(" → ").next()?;
    let first = rows
        .by_ref()
        .take(ROWS_AFTER)
        .find(|row| row.trim_start().starts_with(offer))?;
    let column = indent(first);
    let aside = |row: &str| row.trim().is_empty() || indent(row) > column + ASIDE;
    let mut said = cell(first).to_string();
    while said != OPENCODE_NEXT {
        if !OPENCODE_NEXT.starts_with(&said) {
            return None;
        }
        let row = rows.find(|row| !aside(row))?;
        said.push(' ');
        said.push_str(cell(row));
    }
    let names_the_model = |row: &str| indent(row) == column && cell(row).contains(" · ");
    let mut blank = false;
    let under = rows.find(|row| {
        let empty = aside(row);
        blank |= empty;
        !empty
    });
    match under {
        None => Some(Place::Last),
        Some(row) if blank && names_the_model(row) => {
            let later = rows.any(names_the_model);
            Some(if later { Place::Past } else { Place::Last })
        }
        Some(_) => None,
    }
}

/// The blanks a row begins with.
fn indent(row: &str) -> usize {
    row.chars().take_while(|c| c.is_whitespace()).count()
}

/// What a row begins with, up to the gap that keeps the sidebar apart.
fn cell(row: &str) -> &str {
    row.trim_start().split("  ").next().unwrap_or_default().trim_end()
}

/// The instant opencode's message names. A time alone is today's, passed or not; one on another day
/// comes with its date, written as the machine's locale writes it.
fn opencode(message: &str, now: DateTime<Utc>, local: FixedOffset) -> Option<DateTime<Utc>> {
    let after = message.strip_prefix(OPENCODE_HIT)?.trim_start();
    let after = after.strip_prefix(OPENCODE_AT)?;
    let (time, rest) = clock(after).or_else(|| clock_24(after))?;
    let dated = match rest.strip_prefix(" · ") {
        Some(rest) => {
            let other = |c: char| !(c.is_ascii_digit() || ['/', '.', '-'].contains(&c));
            let end = rest.find(other).unwrap_or(rest.len());
            Some(dates(rest[..end].strip_suffix('.')?))
        }
        None => {
            rest.strip_prefix('.')?;
            None
        }
    };
    let on = |date: NaiveDate| {
        let at = local.from_local_datetime(&date.and_time(time)).single()?;
        Some(at.with_timezone(&Utc))
    };
    match dated {
        None => on(now.with_timezone(&local).date_naive()),
        // Day and month change places from one locale to another: the two readings are weeks apart,
        // so at most one is within a limit's reach.
        Some(dates) => {
            let ahead = |&at: &DateTime<Utc>| at > now && at - now <= Window::Quota.max_ahead();
            dates.into_iter().flatten().filter_map(on).find(ahead)
        }
    }
}

/// The days that `12/11/2026`, `11.12.2026` or `2026-12-11` can mean.
fn dates(text: &str) -> [Option<NaiveDate>; 2] {
    let parts: Vec<&str> = text.split(['/', '.', '-']).collect();
    let [a, b, c] = parts[..] else { return [None; 2] };
    let date = |year: &str, month: &str, day: &str| {
        let year = year.parse().ok().filter(|_| year.len() == 4)?;
        NaiveDate::from_ymd_opt(year, month.parse().ok()?, day.parse().ok()?)
    };
    if a.len() == 4 {
        [date(a, b, c), None]
    } else {
        [date(c, a, b), date(c, b, a)]
    }
}

/// Claude's hit line or near-limit banner: its window, its use and its reset. The time is read
/// by stalltop's `parse_limit`, given a hit line rebuilt from the message's own words.
#[cfg(stalltop)]
fn claude(message: &str, now: DateTime<Utc>) -> Option<(Window, f64, DateTime<Utc>)> {
    let (used_pct, rest) = match message.strip_prefix(CLAUDE_HIT) {
        Some(rest) => (100.0, rest),
        None => {
            let (pct, rest) = message.strip_prefix(CLAUDE_NEAR)?.split_once("% of your ")?;
            let number = !pct.is_empty() && pct.len() <= 5 && pct.chars().all(|c| c.is_ascii_digit() || c == '.');
            (number.then(|| pct.parse().ok()).flatten()?, rest)
        }
    };
    let (kind, rest) = rest.split_once(" limit")?;
    let window = match kind {
        "5-hour" | "session" => Window::FiveHour,
        "weekly" => Window::Weekly,
        _ => return None,
    };
    // `· resets <when> (<zone>)`, one of the ` · ` parts after the limit's name.
    let when = rest
        .strip_prefix(" · ")?
        .split(" · ")
        .find_map(|part| part.strip_prefix("resets "))?;
    let when = &when[..=when.find(')')?];
    if !when.contains('(') {
        return None;
    }
    let line = format!("{CLAUDE_HIT}{kind} limit · resets {when}");
    let reset = stalltop::limits::parse_limit(&line, now)?.reset_at?;
    Some((window, used_pct, reset))
}

/// Without stalltop there is no parser for Claude's times (spec §4.6.8): nothing is read.
#[cfg(not(stalltop))]
fn claude(_message: &str, _now: DateTime<Utc>) -> Option<(Window, f64, DateTime<Utc>)> {
    None
}

/// Codex's or Gemini's hit: the time after `marker`, ended by a period or the message's end.
/// Gemini's zone abbreviation (`PST`) is skipped and ignored: the time is read as local.
fn quota(message: &str, marker: &str, zone: bool, now: DateTime<Utc>, local: FixedOffset) -> Option<DateTime<Utc>> {
    let (_, after) = message.split_once(marker)?;
    let (time, rest) = clock(after)?;
    let mut rest = rest.trim_start();
    if zone {
        let word = rest.find(|c: char| !c.is_ascii_uppercase()).unwrap_or(rest.len());
        if (2..=5).contains(&word) {
            rest = &rest[word..];
        }
    }
    if !(rest.is_empty() || rest.starts_with('.')) {
        return None;
    }
    next_local(time, now, local)
}

/// The `h:mm` at the start of `s`, and what follows.
fn hour_minute(s: &str) -> Option<(u32, u32, &str)> {
    let (hour, rest) = s.split_once(':')?;
    if hour.is_empty() || hour.len() > 2 || !hour.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let minute = rest.get(..2)?;
    if !minute.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((hour.parse().ok()?, minute.parse().ok()?, &rest[2..]))
}

/// `h:mm` on a 24-hour clock at the start of `s`, and what follows.
fn clock_24(s: &str) -> Option<(NaiveTime, &str)> {
    let (hour, minute, rest) = hour_minute(s)?;
    Some((NaiveTime::from_hms_opt(hour, minute, 0)?, rest))
}

/// `h:mm AM` / `h:mm PM` (either case, the space optional) at the start of `s`, and what follows.
fn clock(s: &str) -> Option<(NaiveTime, &str)> {
    let (hour, minute, rest) = hour_minute(s)?;
    let rest = rest.strip_prefix(' ').unwrap_or(rest);
    let meridiem = rest.get(..2)?;
    let pm = if meridiem.eq_ignore_ascii_case("am") {
        false
    } else if meridiem.eq_ignore_ascii_case("pm") {
        true
    } else {
        return None;
    };
    let rest = &rest[2..];
    if rest.starts_with(|c: char| c.is_alphanumeric()) {
        return None;
    }
    if !(1..=12).contains(&hour) {
        return None;
    }
    let time = NaiveTime::from_hms_opt(hour % 12 + if pm { 12 } else { 0 }, minute, 0)?;
    Some((time, rest))
}

/// The next time the local clock shows `time` after `now`: today, else tomorrow.
fn next_local(time: NaiveTime, now: DateTime<Utc>, local: FixedOffset) -> Option<DateTime<Utc>> {
    let here = now.with_timezone(&local);
    let mut date = here.date_naive();
    let mut at = local.from_local_datetime(&date.and_time(time)).single()?;
    if at <= here {
        date = date.checked_add_days(Days::new(1))?;
        at = local.from_local_datetime(&date.and_time(time)).single()?;
    }
    Some(at.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::snapshot::{Source, Window};
    use crate::platform::testing::thread_cpu_time;

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    /// 16:00 in Rome (CET, UTC+1).
    fn now() -> DateTime<Utc> {
        utc("2026-12-10T15:00:00Z")
    }

    fn local() -> FixedOffset {
        FixedOffset::east_opt(3600).unwrap()
    }

    fn one(readings: Vec<Reading>) -> Reading {
        assert_eq!(readings.len(), 1, "{readings:?}");
        readings[0]
    }

    const CODEX: &str = "You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/codex/settings/usage to purchase more credits or try again at 3:45 PM.";
    const GEMINI: &str = "Usage limit reached for all Pro models.\nAccess resets at 3:42 PM PST.";

    #[cfg(stalltop)]
    #[test]
    fn claude_hit_is_read() {
        let r = one(scan(
            LimitAgent::Claude,
            "You've hit your 5-hour limit · resets 9:10pm (Europe/Rome)",
            now(),
            local(),
        ));
        assert_eq!(r.agent, LimitAgent::Claude);
        assert_eq!(r.window, Window::FiveHour);
        assert_eq!(r.used_pct, 100.0);
        assert_eq!(r.resets_at, Some(utc("2026-12-10T20:10:00Z")));
        assert_eq!(r.source, Source::Screen);
        assert_eq!(r.observed_at, now());
    }

    #[cfg(stalltop)]
    #[test]
    fn weekly_hit_with_a_date() {
        let r = one(scan(
            LimitAgent::Claude,
            "You've hit your weekly limit · resets Dec 11, 3am (Europe/Rome)",
            now(),
            local(),
        ));
        assert_eq!(r.window, Window::Weekly);
        assert_eq!(r.used_pct, 100.0);
        assert_eq!(r.resets_at, Some(utc("2026-12-11T02:00:00Z")));
    }

    #[cfg(stalltop)]
    #[test]
    fn a_hit_with_the_credits_suffix_is_read() {
        let r = one(scan(
            LimitAgent::Claude,
            "You've hit your 5-hour limit · resets 9:10pm (Europe/Rome) · out of usage credits",
            now(),
            local(),
        ));
        assert_eq!(r.window, Window::FiveHour);
        assert_eq!(r.resets_at, Some(utc("2026-12-10T20:10:00Z")));
    }

    #[cfg(stalltop)]
    #[test]
    fn the_near_limit_banner_is_a_reading_of_its_percentage() {
        let r = one(scan(
            LimitAgent::Claude,
            "You've used 96% of your 5-hour limit · resets 3:10pm (Europe/Rome) · /upgrade to keep using Claude Code",
            utc("2026-12-10T12:00:00Z"),
            local(),
        ));
        assert_eq!(r.window, Window::FiveHour);
        assert_eq!(r.used_pct, 96.0);
        assert_eq!(r.resets_at, Some(utc("2026-12-10T14:10:00Z")));
        assert_eq!(r.source, Source::Screen);
    }

    #[test]
    fn codex_hit_is_a_quota_reading() {
        // 16:00 local: 3:45 PM has passed, so it is tomorrow's.
        let r = one(scan(LimitAgent::Codex, CODEX, now(), local()));
        assert_eq!(r.agent, LimitAgent::Codex);
        assert_eq!(r.window, Window::Quota);
        assert_eq!(r.used_pct, 100.0);
        assert_eq!(r.resets_at, Some(utc("2026-12-11T14:45:00Z")));
        assert_eq!(r.source, Source::Screen);
        // 11:00 local: today's.
        let r = one(scan(LimitAgent::Codex, CODEX, utc("2026-12-10T10:00:00Z"), local()));
        assert_eq!(r.resets_at, Some(utc("2026-12-10T14:45:00Z")));
    }

    #[test]
    fn gemini_dialog_is_a_quota_reading() {
        // PST is ignored: the time is the machine's local time.
        let r = one(scan(LimitAgent::Gemini, GEMINI, utc("2026-12-10T10:00:00Z"), local()));
        assert_eq!(r.agent, LimitAgent::Gemini);
        assert_eq!(r.window, Window::Quota);
        assert_eq!(r.used_pct, 100.0);
        assert_eq!(r.resets_at, Some(utc("2026-12-10T14:42:00Z")));
        assert_eq!(r.source, Source::Screen);
    }

    #[test]
    fn a_bordered_dialog_is_read() {
        let text = "\
╭──────────────────────────────────────────╮
│ Usage limit reached for all Pro models.  │
│                                          │
│ Access resets at 3:42 PM PST.            │
╰──────────────────────────────────────────╯";
        let r = one(scan(LimitAgent::Gemini, text, utc("2026-12-10T10:00:00Z"), local()));
        assert_eq!(r.resets_at, Some(utc("2026-12-10T14:42:00Z")));
    }

    #[test]
    fn a_message_split_over_rows_is_read() {
        let text = "You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit\nhttps://chatgpt.com/codex/settings/usage to purchase more credits or try again\nat 3:45 PM.";
        let r = one(scan(LimitAgent::Codex, text, utc("2026-12-10T10:00:00Z"), local()));
        assert_eq!(r.resets_at, Some(utc("2026-12-10T14:45:00Z")));
        #[cfg(stalltop)]
        {
            let text = "You've hit your 5-hour limit · resets\n9:10pm (Europe/Rome)";
            let r = one(scan(LimitAgent::Claude, text, now(), local()));
            assert_eq!(r.resets_at, Some(utc("2026-12-10T20:10:00Z")));
        }
    }

    #[test]
    fn quoted_text_does_not_match() {
        let claude = "> the CLI prints \"You've hit your 5-hour limit\" when the quota ends";
        assert!(scan(LimitAgent::Claude, claude, now(), local()).is_empty());
        let claude = "the CLI prints 'You've hit your 5-hour limit · resets 9:10pm (Europe/Rome)'";
        assert!(scan(LimitAgent::Claude, claude, now(), local()).is_empty());
        let claude = "> You've hit your 5-hour limit · resets 9:10pm (Europe/Rome)";
        assert!(scan(LimitAgent::Claude, claude, now(), local()).is_empty());
        // The same Codex line is read bare, and not quoted or on a `>` row.
        assert_eq!(scan(LimitAgent::Codex, CODEX, now(), local()).len(), 1);
        for quote in ['"', '\'', '`'] {
            let text = format!("it says {quote}{CODEX}{quote}");
            assert!(scan(LimitAgent::Codex, &text, now(), local()).is_empty(), "{quote}");
        }
        assert!(scan(LimitAgent::Codex, &format!("> {CODEX}"), now(), local()).is_empty());
        assert!(scan(LimitAgent::Codex, &format!("  > why {CODEX}"), now(), local()).is_empty());
        let boxed = format!("│ > {}", GEMINI.replace('\n', " │\n│ "));
        assert!(scan(LimitAgent::Gemini, &boxed, now(), local()).is_empty());
    }

    #[test]
    fn wrong_agent_does_not_match() {
        let claude = "You've hit your 5-hour limit · resets 9:10pm (Europe/Rome)";
        assert!(scan(LimitAgent::Codex, claude, now(), local()).is_empty());
        assert!(scan(LimitAgent::Gemini, claude, now(), local()).is_empty());
        assert!(scan(LimitAgent::Claude, CODEX, now(), local()).is_empty());
        assert!(scan(LimitAgent::Gemini, CODEX, now(), local()).is_empty());
        assert!(scan(LimitAgent::Claude, GEMINI, now(), local()).is_empty());
        assert!(scan(LimitAgent::Codex, GEMINI, now(), local()).is_empty());
    }

    #[test]
    fn usage_limit_reset_cancels_a_hit() {
        let text = format!("{CODEX}\nUsage limit reset · continuing automatically");
        assert!(scan(LimitAgent::Codex, &text, now(), local()).is_empty());
        let text = "You've hit your 5-hour limit · resets 9:10pm (Europe/Rome)\n\n\n\n\nUsage limit reset · continuing automatically";
        assert!(scan(LimitAgent::Claude, text, now(), local()).is_empty());
    }

    #[test]
    fn a_hit_after_a_reset_counts() {
        let text = format!("Usage limit reset · continuing automatically\n{GEMINI}");
        let r = one(scan(LimitAgent::Gemini, &text, utc("2026-12-10T10:00:00Z"), local()));
        assert_eq!(r.resets_at, Some(utc("2026-12-10T14:42:00Z")));
    }

    #[test]
    fn the_last_occurrence_wins() {
        let later = CODEX.replace("3:45 PM", "5:05 PM");
        let text = format!("{CODEX}\n{later}");
        let r = one(scan(LimitAgent::Codex, &text, utc("2026-12-10T10:00:00Z"), local()));
        assert_eq!(r.resets_at, Some(utc("2026-12-10T16:05:00Z")));
        let text = format!("{later}\n{CODEX}");
        let r = one(scan(LimitAgent::Codex, &text, utc("2026-12-10T10:00:00Z"), local()));
        assert_eq!(r.resets_at, Some(utc("2026-12-10T14:45:00Z")));
        #[cfg(stalltop)]
        {
            let text = "You've hit your 5-hour limit · resets 9:10pm (Europe/Rome)\nYou've hit your weekly limit · resets Dec 11, 3am (Europe/Rome)\nYou've used 96% of your 5-hour limit · resets 6:10pm (Europe/Rome)";
            let readings = scan(LimitAgent::Claude, text, now(), local());
            assert_eq!(readings.len(), 2, "{readings:?}");
            let five = readings.iter().find(|r| r.window == Window::FiveHour).unwrap();
            assert_eq!(five.used_pct, 96.0);
            assert_eq!(five.resets_at, Some(utc("2026-12-10T17:10:00Z")));
            assert!(readings.iter().any(|r| r.window == Window::Weekly));
        }
    }

    #[test]
    fn a_hit_without_a_reset_time_is_ignored() {
        let codex = CODEX.replace("at 3:45 PM.", "later.");
        assert!(scan(LimitAgent::Codex, &codex, now(), local()).is_empty());
        let gemini = "Usage limit reached for all Pro models.";
        assert!(scan(LimitAgent::Gemini, gemini, now(), local()).is_empty());
        let claude = "You've hit your 5-hour limit · resets soon";
        assert!(scan(LimitAgent::Claude, claude, now(), local()).is_empty());
    }

    #[test]
    fn a_pathological_row_is_scanned_in_bounded_time() {
        // One logical row of ~100 KB made of openings, indented, then a normal hit: the scan
        // runs on the UI thread once a second per pane, so it must stay linear in the text.
        for (agent, phrase) in [(LimitAgent::Claude, CLAUDE_NEAR), (LimitAgent::Codex, CODEX_HIT)] {
            let row = format!("{}{}", " ".repeat(20_000), phrase.repeat(100_000 / phrase.len()));
            let text = format!("{row}\n{CODEX}");
            // Of the processor, not of the clock, which a busy machine stretches. An unoptimised build
            // needs some 20 ms of it, and one that judges the row again for each opening, seconds.
            let before = thread_cpu_time();
            let readings = scan(agent, &text, utc("2026-12-10T10:00:00Z"), local());
            let used = thread_cpu_time() - before;
            assert!(used < std::time::Duration::from_millis(500), "{agent:?}: {used:?}");
            if agent == LimitAgent::Codex {
                assert_eq!(one(readings).resets_at, Some(utc("2026-12-10T14:45:00Z")));
            }
        }
        // And the Claude banner after the same row is still read where its parser is built.
        #[cfg(stalltop)]
        {
            let row = CLAUDE_NEAR.repeat(100_000 / CLAUDE_NEAR.len());
            let text = format!("{row}\nYou've used 96% of your 5-hour limit · resets 3:10pm (Europe/Rome)");
            let r = one(scan(LimitAgent::Claude, &text, utc("2026-12-10T12:00:00Z"), local()));
            assert_eq!(r.used_pct, 96.0);
            assert_eq!(r.resets_at, Some(utc("2026-12-10T14:10:00Z")));
        }
    }

    /// Gemini's footer as it draws it by default: the workspace on the left, the quota last and so flush
    /// right, its header and its figure ending in the same column.
    const FOOTER: &str = " workspace (/directory)      branch      sandbox         /model           quota
 ~/work/api                  main        no sandbox      gemini-3-pro  12% used";

    /// The same with the quota before another item: header and figure then start in the same column.
    const FOOTER_WIDE: &str = " workspace (/directory)    /model          context     quota         session
 ~/work/api                gemini-3-pro    3% used     40% used      1a2b3c4d";

    fn footer(text: &str) -> Option<f32> {
        let readings = scan(LimitAgent::Gemini, text, now(), local());
        assert!(readings.len() <= 1, "{readings:?}");
        let r = readings.first()?;
        assert_eq!((r.window, r.resets_at, r.source), (Window::Daily, None, Source::Screen));
        assert_eq!(r.observed_at, now());
        Some(r.used_pct)
    }

    #[test]
    fn the_quota_of_geminis_footer_is_read_by_its_column() {
        assert_eq!(footer(FOOTER), Some(12.0));
        assert_eq!(footer(&format!("> hello\n\n│ type here │\n{FOOTER}")), Some(12.0));
        assert_eq!(footer(FOOTER_WIDE), Some(40.0));
        assert_eq!(footer(&FOOTER.replace("12% used", " 0% used")), Some(0.0));
        // As wide as what it takes the place of, to stay flush right.
        let reached = FOOTER.replace("gemini-3-pro  12% used", "flash    limit reached");
        assert_eq!(footer(&reached), Some(100.0));
        // A wide character is one in the text and two on the screen.
        let wide = FOOTER.replace("~/work/api ", "~/work/日本");
        assert_eq!(footer(&wide), Some(12.0), "{wide}");
    }

    #[test]
    fn what_only_looks_like_the_quota_is_not_read() {
        // The context column says the same kind of thing.
        let context = " workspace (/directory)      /model           context
 ~/work/api                  gemini-3-pro    45% used";
        assert_eq!(footer(context), None);
        // A figure that is not under the header: further right, and further left.
        for moved in ["  12% used", "             12% used"] {
            assert_eq!(footer(&FOOTER.replace("12% used", moved)), None, "{moved:?}");
        }
        assert_eq!(footer(&FOOTER.replace("gemini-3-pro", "flash")), None);
        assert_eq!(
            footer(&FOOTER_WIDE.replace("3% used     40% used", "40% used            ")),
            None
        );
        // A table in the agent's answer, with the real footer under it, or nothing.
        let table = " /model     quota\n pro        99% used";
        assert_eq!(footer(&format!("{table}\n\n{context}")), None);
        assert_eq!(footer(&format!("{table}\n done")), None);
        assert_eq!(
            footer(&format!("{FOOTER}\n that was the footer")),
            None,
            "not the last rows"
        );
        // A table with the word and none of the footer's other headers.
        assert_eq!(footer("   name      quota\n   pro     99% used"), None);
        for figure in ["101% used", "-1% used", "12.5% used", "% used", "12% left", "12% used!"] {
            let text = FOOTER.replace("12% used", figure);
            assert_eq!(footer(&text), None, "{figure}");
        }
        assert_eq!(footer(&FOOTER.replace("quota", "Quota")), None);
        assert_eq!(footer(&FOOTER.replace("quota", "quotas")), None);
        assert_eq!(footer("quota"), None);
        assert_eq!(footer(""), None);
        // Only Gemini draws it.
        assert!(scan(LimitAgent::Claude, FOOTER, now(), local()).is_empty());
    }

    #[test]
    fn a_footer_and_a_hit_are_both_read() {
        let text = format!("{GEMINI}\n{FOOTER}");
        let readings = scan(LimitAgent::Gemini, &text, utc("2026-12-10T10:00:00Z"), local());
        let windows: Vec<_> = readings.iter().map(|r| r.window).collect();
        assert_eq!(windows, [Window::Quota, Window::Daily]);
    }

    /// opencode 2.5.0's message as its session draws it, indented, with `when` as the time.
    fn opencode(when: &str) -> String {
        format!(
            "   You've used today's free messages. They reset at {when}.
   Upgrade to OpenCode Go → /connect · Switch model → /models"
        )
    }

    fn resets(text: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let readings = scan(LimitAgent::Opencode, text, now, local());
        assert!(readings.len() <= 1, "{readings:?}");
        let r = readings.first()?;
        assert_eq!((r.window, r.used_pct, r.source), (Window::Quota, 100.0, Source::Screen));
        r.resets_at
    }

    #[test]
    fn opencodes_free_limit_is_read_on_either_clock() {
        let evening = Some(utc("2026-12-10T20:44:00Z"));
        // The narrow space is what `toLocaleTimeString` puts before PM.
        for when in ["9:44 PM", "9:44\u{202f}PM", "21:44"] {
            assert_eq!(resets(&opencode(when), now()), evening, "{when}");
        }
        let narrow = "  You've used today's free messages. They
  reset at 9:44 PM.
  Upgrade to OpenCode Go → /connect ·
  Switch model → /models";
        assert_eq!(resets(narrow, now()), evening);
    }

    /// The time is told alone only when it is today's: one that has passed is not tomorrow's. It is
    /// still handed on, so that it is not taken for a new one when the day has changed.
    #[test]
    fn a_time_of_opencodes_that_has_passed_today_stays_passed() {
        let passed = resets(&opencode("3:00 PM"), now());
        assert_eq!(passed, Some(utc("2026-12-10T14:00:00Z")));
        assert_eq!(resets(&opencode("16:00"), now()), Some(now()));
    }

    #[test]
    fn opencodes_reset_on_another_day_is_read_by_its_date() {
        // 23:30 on the 10th in Rome.
        let late = utc("2026-12-10T22:30:00Z");
        let after_midnight = Some(utc("2026-12-10T23:40:00Z"));
        for when in [
            "12:40 AM · 12/11/2026",
            "00:40 · 11/12/2026",
            "00:40 · 11.12.2026",
            "00:40 · 2026-12-11",
        ] {
            assert_eq!(resets(&opencode(when), late), after_midnight, "{when}");
        }
        // Neither reading of these is within a week ahead, or it cannot be read.
        for when in [
            "00:40 · 3/4/2027",
            "00:40 · 12/9/2026",
            "00:40 · 11/12",
            "00:40 · Dec 11, 2026",
            "00:40 · 13/13/2026",
        ] {
            assert_eq!(resets(&opencode(when), late), None, "{when}");
        }
    }

    /// A wide pane has opencode's sidebar to the right of its session, on the same rows.
    #[test]
    fn what_stands_beside_opencodes_message_does_not_hide_it() {
        let beside = "   You've used today's free messages. They reset at 9:44 PM.        Context
                                                                          12,345 tokens
   Upgrade to OpenCode Go → /connect · Switch model → /models             $0.00 spent";
        assert_eq!(resets(beside, now()), Some(utc("2026-12-10T20:44:00Z")));
    }

    #[test]
    fn what_only_looks_like_opencodes_message_is_not_read() {
        let text = opencode("9:44 PM");
        let looks = [
            // The user's own words, behind the border opencode draws them with.
            text.replace("   You", " ┃ You"),
            text.replace("   You", "   It says You"),
            text.replace("   You", "   \"You"),
            text.replace("   You", " > You"),
            // Without the line that follows it.
            text.replace("Upgrade to OpenCode Go", "Something else"),
            text.replace("They reset at", "Resets at"),
            text.replace("free messages. They", "free messages. Then they"),
            opencode("9:44 p.m"),
            opencode("25:00"),
            opencode("soon"),
        ];
        for look in looks {
            assert_eq!(resets(&look, now()), None, "{look}");
        }
        assert!(scan(LimitAgent::Claude, &text, now(), local()).is_empty());
    }

    /// The message as a session shows it: a blank row, the row with the agent and the model, and the prompt.
    fn in_session(message: &str) -> String {
        format!(
            "{message}

   Build · DeepSeek V4.1 Flash Free · 1.2s

  ┃
  ┃  Ask anything
  ┃  Build · DeepSeek V4.1 Flash Free
  ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
                                   tab agents  ctrl+p commands"
        )
    }

    #[test]
    fn opencodes_message_is_read_with_the_rest_of_its_session_under_it() {
        let evening = Some(utc("2026-12-10T20:44:00Z"));
        assert_eq!(resets(&in_session(&opencode("9:44 PM")), now()), evening);
        // The sidebar is on the blank row too.
        let beside = in_session(&opencode("9:44 PM")).replacen("\n\n", &format!("\n{:80}$0.00 spent\n", ""), 1);
        assert_eq!(resets(&beside, now()), evening, "{beside}");
    }

    #[test]
    fn an_answer_that_quotes_opencodes_message_is_not_a_hit() {
        let quote = opencode("9:44 PM");
        let answers = [
            format!("   When the free tier ends opencode prints:\n\n{quote}\n\n   You can switch model then."),
            format!("{quote}\n\n   You can switch model then.\n\n   Build · DeepSeek · 4s"),
            format!("{quote}\n   You can switch model then."),
            // An answer that ends with the quote has the agent's row right under it, with no blank one.
            format!("{quote}\n   Build · DeepSeek · 4s\n\n  ┃\n  ┃  Ask anything"),
            format!("{quote}\n\n  ┃  and then?"),
            // The offer is not the whole of its row.
            quote.replace("/models", "/themes"),
            quote.replace(" · Switch model → /models", ""),
        ];
        for answer in answers {
            assert_eq!(resets(&answer, now()), None, "{answer}");
            assert!(left_behind(LimitAgent::Opencode, &answer, now(), local()).is_empty());
        }
    }

    #[test]
    fn a_message_the_session_went_on_from_is_left_behind() {
        let session = |later: &str| {
            format!(
                "{}\n\n   Build · DeepSeek · 1s\n\n  ┃  and now?\n\n   Here I am.\n{later}",
                opencode("9:44 PM")
            )
        };
        let left = |text: &str| left_behind(LimitAgent::Opencode, text, now(), local());
        // While the next answer is being written the message is not yet known to be behind.
        assert!(left(&session("")).is_empty());
        let answered = session("\n   Build · Another · 2s");
        assert_eq!(resets(&answered, now()), None);
        assert_eq!(left(&answered), [utc("2026-12-10T20:44:00Z")]);
        // A second hit under it is the one that counts.
        let again = format!("{}\n\n{}", session("\n   Build · Another · 2s"), opencode("11:00 PM"));
        assert_eq!(resets(&again, now()), Some(utc("2026-12-10T22:00:00Z")));
        assert!(left_behind(LimitAgent::Claude, &answered, now(), local()).is_empty());
    }

    #[test]
    fn a_reset_in_the_past_is_ignored() {
        let text = "You've hit your weekly limit · resets Dec 11, 3am (Europe/Rome)";
        assert!(scan(LimitAgent::Claude, text, utc("2026-12-12T12:00:00Z"), local()).is_empty());
    }
}
