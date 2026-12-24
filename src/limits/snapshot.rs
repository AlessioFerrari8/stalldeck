//! What one figure is and which one wins (spec §6.5.4). Pure: the clock is passed in.

use crate::model::Agent;
use crate::pty::Kind;
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use std::cmp::Reverse;

/// A reading with no reset time is worth this long.
const NO_RESET_TTL: TimeDelta = TimeDelta::minutes(30);
/// Resets this close are the same window: messages print minutes only.
const SAME_WINDOW: TimeDelta = TimeDelta::minutes(2);
/// A figure older than this is marked stale.
const STALE_AFTER: TimeDelta = TimeDelta::minutes(5);

/// Whose limits a figure is about, in the order they are listed. Not [`Agent`], which is one whose
/// sessions are read: a limit can be known of an agent of which nothing else is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LimitAgent {
    Claude,
    Codex,
    Gemini,
    Agy,
    Opencode,
}

impl LimitAgent {
    /// The agent a pane of `kind` runs; None for a shell, which has no limits.
    pub fn of(kind: Kind) -> Option<LimitAgent> {
        match kind {
            Kind::Claude => Some(LimitAgent::Claude),
            Kind::Codex => Some(LimitAgent::Codex),
            Kind::Gemini => Some(LimitAgent::Gemini),
            Kind::Agy => Some(LimitAgent::Agy),
            Kind::Opencode => Some(LimitAgent::Opencode),
            Kind::Shell | Kind::Command => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            LimitAgent::Claude => Kind::Claude.label(),
            LimitAgent::Codex => Kind::Codex.label(),
            LimitAgent::Gemini => Kind::Gemini.label(),
            LimitAgent::Agy => Kind::Agy.label(),
            LimitAgent::Opencode => Kind::Opencode.label(),
        }
    }
}

impl From<Agent> for LimitAgent {
    fn from(agent: Agent) -> LimitAgent {
        match agent {
            Agent::Claude => LimitAgent::Claude,
            Agent::Codex => LimitAgent::Codex,
            Agent::Gemini => LimitAgent::Gemini,
        }
    }
}

/// The limit a figure is about. `Quota` is a limit that was hit and whose window the message does not
/// name; `Daily` is the one Gemini's footer counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Window {
    FiveHour,
    Weekly,
    Quota,
    Daily,
}

impl Window {
    /// The furthest a reset can plausibly be: the window's length plus slack.
    pub(crate) fn max_ahead(self) -> TimeDelta {
        match self {
            Window::FiveHour => TimeDelta::hours(5) + TimeDelta::minutes(10),
            Window::Weekly | Window::Quota => TimeDelta::days(7) + TimeDelta::hours(1),
            Window::Daily => TimeDelta::days(1) + TimeDelta::hours(1),
        }
    }
}

/// Where a figure came from. The order breaks ties: the first wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Source {
    /// Claude's status line, through the tap.
    StatusLine,
    /// Codex's session log.
    Rollout,
    /// The session's status, as stalltop reads it.
    Session,
    /// A message on a pane's screen.
    Screen,
}

/// One figure from one source.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reading {
    pub agent: LimitAgent,
    pub window: Window,
    pub used_pct: f32,
    pub resets_at: Option<DateTime<Utc>>,
    pub source: Source,
    /// When stalldeck last saw the figure.
    pub observed_at: DateTime<Utc>,
}

impl Reading {
    /// `used_pct` is clamped to 0–100; None when it is not a finite number.
    pub fn new(
        agent: LimitAgent,
        window: Window,
        used_pct: f64,
        resets_at: Option<DateTime<Utc>>,
        source: Source,
        observed_at: DateTime<Utc>,
    ) -> Option<Reading> {
        used_pct.is_finite().then(|| Reading {
            agent,
            window,
            used_pct: used_pct.clamp(0.0, 100.0) as f32,
            resets_at,
            source,
            observed_at,
        })
    }

    /// Its window is not over, and its reset is not further ahead than the window is long; without a
    /// reset, it is not older than `NO_RESET_TTL`.
    pub(crate) fn survives(&self, now: DateTime<Utc>) -> bool {
        match self.resets_at {
            Some(reset) => reset > now && reset - now <= self.window.max_ahead(),
            None => now - self.observed_at <= NO_RESET_TTL,
        }
    }
}

/// The figure to draw for one agent and window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Shown {
    pub used_pct: f32,
    pub resets_at: Option<DateTime<Utc>>,
    pub source: Source,
    pub observed_at: DateTime<Utc>,
}

impl Shown {
    pub fn stale(&self, now: DateTime<Utc>) -> bool {
        now - self.observed_at > STALE_AFTER
    }
}

/// Whether two resets are of one window.
pub(super) fn same_window(a: DateTime<Utc>, b: DateTime<Utc>) -> bool {
    (a - b).abs() <= SAME_WINDOW
}

/// The best of readings that rank alike (all reported, or all from the screen). The newest
/// window is anchored on the latest reset, so chains of close resets cannot stretch it and
/// the result does not depend on the order. A reading without a reset competes only when none
/// has one.
fn pick<'a>(readings: &[&'a Reading]) -> Option<&'a Reading> {
    let latest = readings.iter().filter_map(|r| r.resets_at).max();
    let readings = readings.iter().copied();
    match latest {
        Some(latest) => readings
            .filter(|r| r.resets_at.is_some_and(|reset| same_window(latest, reset)))
            .max_by(|a, b| {
                a.used_pct.total_cmp(&b.used_pct).then_with(|| {
                    (Reverse(a.source), a.observed_at, a.resets_at).cmp(&(
                        Reverse(b.source),
                        b.observed_at,
                        b.resets_at,
                    ))
                })
            }),
        // The percentage only settles a full tie, to keep the order out of it.
        None => readings.max_by(|a, b| {
            (Reverse(a.source), a.observed_at)
                .cmp(&(Reverse(b.source), b.observed_at))
                .then_with(|| a.used_pct.total_cmp(&b.used_pct))
        }),
    }
}

/// The figure that wins for `agent` and `window`, whatever order the readings are in.
/// A screen reading never wins on its own: it is used when no reported one survives, or to
/// raise the use of the chosen one when both are about the same window.
pub fn merge(readings: &[Reading], agent: LimitAgent, window: Window, now: DateTime<Utc>) -> Option<Shown> {
    let (screen, reported): (Vec<&Reading>, Vec<&Reading>) = readings
        .iter()
        .filter(|r| r.agent == agent && r.window == window && r.survives(now))
        .partition(|r| r.source == Source::Screen);
    let chosen = pick(&reported).or_else(|| pick(&screen))?;
    let used_pct = screen
        .iter()
        .filter(|s| matches!((s.resets_at, chosen.resets_at), (Some(a), Some(b)) if same_window(a, b)))
        .map(|s| s.used_pct)
        .fold(chosen.used_pct, f32::max);
    Some(Shown {
        used_pct,
        resets_at: chosen.resets_at,
        source: chosen.source,
        observed_at: chosen.observed_at,
    })
}

/// What the list says of one agent's limits. A window with no surviving reading is None.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AgentLimits {
    pub agent: LimitAgent,
    pub five_hour: Option<Shown>,
    pub weekly: Option<Shown>,
    pub quota: Option<Shown>,
    pub daily: Option<Shown>,
}

/// What is drawn of the limits.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LimitsView {
    pub agents: Vec<AgentLimits>,
}

/// The merged figures of the `present` agents, in the order given.
pub fn view(readings: &[Reading], present: &[LimitAgent], now: DateTime<Utc>) -> LimitsView {
    let agents = present
        .iter()
        .map(|&agent| {
            let of = |window| merge(readings, agent, window, now);
            AgentLimits {
                agent,
                five_hour: of(Window::FiveHour),
                weekly: of(Window::Weekly),
                quota: of(Window::Quota),
                daily: of(Window::Daily),
            }
        })
        .collect();
    LimitsView { agents }
}

/// How old a figure is: "just now", "14m ago", "2h ago", "1d ago".
pub fn age_label(observed_at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let age = now - observed_at;
    match age.num_minutes() {
        ..1 => "just now".into(),
        1..60 => format!("{}m ago", age.num_minutes()),
        60..1440 => format!("{}h ago", age.num_hours()),
        _ => format!("{}d ago", age.num_days()),
    }
}

/// A countdown under a day ("1h40m", "35m", "<1m"), else the weekday and time in `zone`.
pub fn reset_label(resets_at: DateTime<Utc>, now: DateTime<Utc>, zone: FixedOffset) -> String {
    let minutes = (resets_at - now).num_minutes();
    match minutes {
        ..1 => "<1m".into(),
        1..60 => format!("{minutes}m"),
        60..1440 => format!("{}h{:02}m", minutes / 60, minutes % 60),
        _ => resets_at.with_timezone(&zone).format("%a %H:%M").to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn now() -> DateTime<Utc> {
        // A Tuesday.
        "2026-12-15T08:00:00Z".parse().unwrap()
    }

    fn secs(s: i64) -> TimeDelta {
        TimeDelta::seconds(s)
    }

    fn mins(m: i64) -> TimeDelta {
        TimeDelta::minutes(m)
    }

    /// A Claude 5-hour reading, its reset `resets_in` from now, observed `ago`.
    fn reading(source: Source, used: f64, resets_in: Option<TimeDelta>, ago: TimeDelta) -> Reading {
        let resets_at = resets_in.map(|d| now() + d);
        Reading::new(
            LimitAgent::Claude,
            Window::FiveHour,
            used,
            resets_at,
            source,
            now() - ago,
        )
        .unwrap()
    }

    fn five_hour(readings: &[Reading]) -> Option<Shown> {
        merge(readings, LimitAgent::Claude, Window::FiveHour, now())
    }

    #[test]
    fn merge_prefers_the_later_window() {
        let old = reading(Source::StatusLine, 90.0, Some(mins(10)), mins(1));
        let new = reading(Source::Rollout, 3.0, Some(mins(300)), mins(2));
        let shown = five_hour(&[old, new]).unwrap();
        assert_eq!((shown.used_pct, shown.resets_at), (3.0, new.resets_at));
    }

    #[test]
    fn merge_in_the_same_window_prefers_the_higher_use() {
        let high = reading(Source::Session, 80.0, Some(mins(60)), mins(1));
        let close = reading(Source::StatusLine, 70.0, Some(mins(60) + secs(90)), mins(1));
        assert_eq!(five_hour(&[high, close]).unwrap().used_pct, 80.0);
        let apart = reading(Source::StatusLine, 70.0, Some(mins(63)), mins(1));
        assert_eq!(five_hour(&[high, apart]).unwrap().used_pct, 70.0);
    }

    #[test]
    fn ties_go_by_source_then_newest() {
        let at = |source, ago| reading(source, 50.0, Some(mins(60)), ago);
        let line = at(Source::StatusLine, mins(9));
        let rollout = at(Source::Rollout, mins(5));
        let session = at(Source::Session, mins(1));
        assert_eq!(five_hour(&[session, rollout, line]).unwrap().source, Source::StatusLine);
        assert_eq!(five_hour(&[session, rollout]).unwrap().source, Source::Rollout);
        let newer = at(Source::Rollout, mins(2));
        assert_eq!(five_hour(&[newer, rollout]).unwrap().observed_at, newer.observed_at);
        assert_eq!(five_hour(&[rollout, newer]).unwrap().observed_at, newer.observed_at);
    }

    fn permutations(items: &[Reading]) -> Vec<Vec<Reading>> {
        if items.len() <= 1 {
            return vec![items.to_vec()];
        }
        let mut all = Vec::new();
        for i in 0..items.len() {
            let mut rest = items.to_vec();
            let first = rest.remove(i);
            for mut p in permutations(&rest) {
                p.insert(0, first);
                all.push(p);
            }
        }
        all
    }

    #[test]
    fn merge_is_order_independent() {
        let same_window = reading(Source::StatusLine, 95.0, Some(mins(60)), mins(1));
        let later_window = reading(Source::Rollout, 20.0, Some(mins(200)), mins(2));
        let screen = reading(Source::Screen, 100.0, Some(mins(201)), mins(1));
        let no_reset = reading(Source::Session, 99.0, None, mins(1));
        let expired = reading(Source::StatusLine, 98.0, Some(mins(-1)), mins(1));
        let all = permutations(&[same_window, later_window, screen, no_reset, expired]);
        assert_eq!(all.len(), 120);
        for p in all {
            let shown = five_hour(&p).unwrap();
            assert_eq!(
                shown,
                Shown {
                    used_pct: 100.0,
                    resets_at: later_window.resets_at,
                    source: Source::Rollout,
                    observed_at: later_window.observed_at,
                },
                "{p:?}"
            );
        }
    }

    #[test]
    fn same_window_ties_do_not_depend_on_the_order() {
        // Equal in everything the rules rank by, 90 s apart in reset.
        let a = reading(Source::Rollout, 50.0, Some(mins(60)), mins(1));
        let b = reading(Source::Rollout, 50.0, Some(mins(60) + secs(90)), mins(1));
        assert_eq!(five_hour(&[a, b]), five_hour(&[b, a]));
        // Chained "within 2 minutes" must not stretch the window: it is anchored on the latest.
        let first = reading(Source::StatusLine, 90.0, Some(mins(60)), mins(1));
        let middle = reading(Source::StatusLine, 10.0, Some(mins(61) + secs(30)), mins(1));
        let last = reading(Source::StatusLine, 5.0, Some(mins(63)), mins(1));
        for p in permutations(&[first, middle, last]) {
            assert_eq!(five_hour(&p).unwrap().used_pct, 10.0);
        }
    }

    #[test]
    fn expired_window_is_dropped() {
        assert_eq!(
            five_hour(&[reading(Source::StatusLine, 50.0, Some(secs(0)), mins(1))]),
            None
        );
        assert_eq!(
            five_hour(&[reading(Source::StatusLine, 50.0, Some(mins(-5)), mins(10))]),
            None
        );
    }

    #[test]
    fn reading_without_a_reset_expires_after_30_minutes() {
        assert!(five_hour(&[reading(Source::Session, 40.0, None, mins(29))]).is_some());
        assert_eq!(five_hour(&[reading(Source::Session, 40.0, None, mins(31))]), None);
        let without = reading(Source::StatusLine, 90.0, None, mins(0));
        let with = reading(Source::Session, 10.0, Some(mins(60)), mins(20));
        assert_eq!(five_hour(&[without, with]).unwrap().used_pct, 10.0);
    }

    #[test]
    fn readings_without_a_reset_go_by_source_then_newest() {
        let rollout = reading(Source::Rollout, 90.0, None, mins(1));
        let line = reading(Source::StatusLine, 10.0, None, mins(20));
        assert_eq!(five_hour(&[rollout, line]).unwrap().source, Source::StatusLine);
        let newer = reading(Source::StatusLine, 5.0, None, mins(2));
        assert_eq!(five_hour(&[line, newer]).unwrap().used_pct, 5.0);
    }

    #[test]
    fn implausible_reset_is_dropped() {
        let at = |window, resets_in| {
            let r = Reading::new(
                LimitAgent::Claude,
                window,
                50.0,
                Some(now() + resets_in),
                Source::StatusLine,
                now(),
            );
            merge(&[r.unwrap()], LimitAgent::Claude, window, now())
        };
        assert_eq!(at(Window::FiveHour, mins(5 * 60 + 11)), None);
        assert!(at(Window::FiveHour, mins(5 * 60 + 9)).is_some());
        for window in [Window::Weekly, Window::Quota] {
            assert_eq!(at(window, TimeDelta::days(7) + mins(61)), None);
            assert!(at(window, TimeDelta::days(7) + mins(59)).is_some());
        }
    }

    #[test]
    fn screen_reading_never_wins_alone() {
        let reported = reading(Source::Session, 30.0, Some(mins(60)), mins(1));
        let screen = reading(Source::Screen, 100.0, Some(mins(200)), mins(0));
        let shown = five_hour(&[reported, screen]).unwrap();
        assert_eq!((shown.used_pct, shown.source), (30.0, Source::Session));
        assert_eq!(shown.resets_at, reported.resets_at);
    }

    #[test]
    fn screen_is_used_when_nothing_else_survives() {
        let expired = reading(Source::StatusLine, 30.0, Some(mins(-1)), mins(1));
        let screen = reading(Source::Screen, 100.0, Some(mins(200)), mins(0));
        let shown = five_hour(&[expired, screen]).unwrap();
        assert_eq!((shown.used_pct, shown.source), (100.0, Source::Screen));
    }

    #[test]
    fn screen_lifts_the_same_window() {
        let reported = reading(Source::StatusLine, 95.0, Some(mins(60)), mins(3));
        let hit = reading(Source::Screen, 100.0, Some(mins(58) + secs(30)), mins(0));
        assert_eq!(
            five_hour(&[hit, reported]).unwrap(),
            Shown {
                used_pct: 100.0,
                resets_at: reported.resets_at,
                source: Source::StatusLine,
                observed_at: reported.observed_at,
            }
        );
        // A lower figure on screen never lowers the reported one.
        let low = reading(Source::Screen, 50.0, Some(mins(60)), mins(0));
        assert_eq!(five_hour(&[reported, low]).unwrap().used_pct, 95.0);
    }

    #[test]
    fn merge_takes_only_its_agent_and_window() {
        let claude = reading(Source::StatusLine, 40.0, Some(mins(60)), mins(1));
        assert_eq!(merge(&[claude], LimitAgent::Codex, Window::FiveHour, now()), None);
        assert_eq!(merge(&[claude], LimitAgent::Claude, Window::Weekly, now()), None);
    }

    fn made(used: f64) -> Option<Reading> {
        Reading::new(
            LimitAgent::Claude,
            Window::FiveHour,
            used,
            None,
            Source::StatusLine,
            now(),
        )
    }

    #[test]
    fn used_pct_is_clamped() {
        assert_eq!(made(140.0).unwrap().used_pct, 100.0);
        assert_eq!(made(-3.0).unwrap().used_pct, 0.0);
    }

    #[test]
    fn non_finite_is_rejected() {
        assert_eq!(made(f64::NAN), None);
        assert_eq!(made(f64::INFINITY), None);
        assert_eq!(made(f64::NEG_INFINITY), None);
    }

    #[test]
    fn view_lists_only_the_present_agents_in_the_order_given() {
        let of =
            |agent, window| Reading::new(agent, window, 20.0, Some(now() + mins(60)), Source::Rollout, now()).unwrap();
        let readings = [
            of(LimitAgent::Claude, Window::FiveHour),
            of(LimitAgent::Codex, Window::Weekly),
            of(LimitAgent::Gemini, Window::Quota),
        ];
        let got = view(&readings, &[LimitAgent::Gemini, LimitAgent::Claude], now());
        let agents: Vec<LimitAgent> = got.agents.iter().map(|a| a.agent).collect();
        assert_eq!(agents, [LimitAgent::Gemini, LimitAgent::Claude]);
        let (gemini, claude) = (&got.agents[0], &got.agents[1]);
        assert!(gemini.quota.is_some() && gemini.five_hour.is_none() && gemini.weekly.is_none());
        assert!(claude.five_hour.is_some() && claude.weekly.is_none() && claude.quota.is_none());
    }

    #[test]
    fn stale_after_five_minutes() {
        let shown = |ago| five_hour(&[reading(Source::StatusLine, 1.0, Some(mins(60)), ago)]).unwrap();
        assert!(!shown(mins(5)).stale(now()));
        assert!(shown(mins(5) + secs(1)).stale(now()));
    }

    #[test]
    fn age_label_counts_in_the_largest_whole_unit() {
        let label = |ago| age_label(now() - ago, now());
        assert_eq!(label(secs(0)), "just now");
        assert_eq!(label(secs(59)), "just now");
        assert_eq!(label(secs(-30)), "just now");
        assert_eq!(label(mins(14)), "14m ago");
        assert_eq!(label(mins(2 * 60 + 59)), "2h ago");
        assert_eq!(label(TimeDelta::hours(30)), "1d ago");
    }

    fn reset_in(d: TimeDelta) -> String {
        reset_label(now() + d, now(), FixedOffset::east_opt(3600).unwrap())
    }

    #[test]
    fn reset_label_counts_down_under_a_day() {
        assert_eq!(reset_in(mins(100)), "1h40m");
        assert_eq!(reset_in(mins(35)), "35m");
        assert_eq!(reset_in(secs(20)), "<1m");
        assert_eq!(reset_in(TimeDelta::hours(2)), "2h00m");
    }

    #[test]
    fn reset_label_gives_the_weekday_and_time_from_a_day_on() {
        // Tuesday 08:00 UTC + 30 h = Wednesday 14:00 UTC = 15:00 at +01:00.
        assert_eq!(reset_in(TimeDelta::hours(30)), "Wed 15:00");
        assert_eq!(reset_in(TimeDelta::hours(24)), "Wed 09:00");
    }
}
