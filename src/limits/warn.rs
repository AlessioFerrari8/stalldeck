//! When a usage limit is to be warned of (spec §6.3): at 80 % and at 95 %, or at the shares that the
//! configuration file names, once for each window and level, and only from a figure that is new. Pure: the clock
//! is passed in.

use super::snapshot::same_window;
use super::{LimitAgent, LimitsView, Shown, Source, Window};
use chrono::{DateTime, Utc};
use std::collections::HashMap;

/// The shares of a limit that are warned of when the file names none, the lower one first.
const LEVELS: [u8; 2] = [80, 95];
/// Of a window whose end is not known, use this far below the lowest share says that it is another one.
const ANOTHER_UNDER: f32 = 5.0;

/// One warning that is due.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Warning {
    pub agent: LimitAgent,
    pub window: Window,
    /// 1 at the lowest of the shares that are warned of, 2 at the next, and so on.
    pub level: u8,
    pub used_pct: f32,
    pub resets_at: Option<DateTime<Utc>>,
}

/// What has been warned of already.
#[derive(Debug)]
pub struct Warnings {
    /// The shares that are warned of, the lowest first.
    shares: Vec<u8>,
    said: HashMap<(LimitAgent, Window), Said>,
}

impl Default for Warnings {
    fn default() -> Warnings {
        Warnings::at(LEVELS.into())
    }
}

#[derive(Debug, Clone, Copy)]
struct Said {
    level: u8,
    resets_at: Option<DateTime<Utc>>,
    at: DateTime<Utc>,
}

impl Warnings {
    /// Warnings at these shares, the lowest first; none of an empty list.
    pub fn at(shares: Vec<u8>) -> Warnings {
        Warnings {
            shares,
            said: HashMap::new(),
        }
    }

    /// The shares that are warned of.
    pub fn shares(&self) -> &[u8] {
        &self.shares
    }

    /// Whether a warning of this level is of the last share there is, above others.
    pub fn is_last(&self, level: u8) -> bool {
        level > 1 && usize::from(level) == self.shares.len()
    }

    /// The warnings that the figures in `view` call for at `now`.
    pub fn check(&mut self, view: &LimitsView, now: DateTime<Utc>) -> Vec<Warning> {
        let windows = view.agents.iter().flat_map(|a| {
            [
                (Window::FiveHour, a.five_hour),
                (Window::Weekly, a.weekly),
                (Window::Quota, a.quota),
                (Window::Daily, a.daily),
            ]
            .map(|(window, shown)| (a.agent, window, shown))
        });
        let due = windows.filter_map(|(agent, window, shown)| self.due(agent, window, shown?, now));
        due.collect()
    }

    fn due(&mut self, agent: LimitAgent, window: Window, shown: Shown, now: DateTime<Utc>) -> Option<Warning> {
        if shown.stale(now) {
            return None;
        }
        let key = (agent, window);
        let used = shown.used_pct;
        let another = self
            .shares
            .first()
            .map_or(0.0, |&lowest| f32::from(lowest) - ANOTHER_UNDER);
        let over = self
            .said
            .get(&key)
            .is_some_and(|said| match (said.resets_at, shown.resets_at) {
                (Some(before), Some(after)) => !same_window(before, after),
                // Of a window whose end has not been told.
                _ => {
                    said.resets_at.is_some_and(|end| end <= now) || used < another || now - said.at > window.max_ahead()
                }
            });
        if over {
            self.said.remove(&key);
        }
        let level = self.shares.iter().filter(|&&share| used >= f32::from(share)).count() as u8;
        if level <= self.said.get(&key).map_or(0, |said| said.level) {
            return None;
        }
        let said = Said {
            level,
            resets_at: shown.resets_at,
            at: now,
        };
        self.said.insert(key, said);
        // That a session has hit its limit is what stalltop alerts already.
        if used >= 100.0 && shown.source == Source::Session {
            return None;
        }
        Some(Warning {
            agent,
            window,
            level,
            used_pct: used,
            resets_at: shown.resets_at,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::AgentLimits;
    use chrono::TimeDelta;

    fn none(agent: LimitAgent) -> AgentLimits {
        AgentLimits {
            agent,
            five_hour: None,
            weekly: None,
            quota: None,
            daily: None,
        }
    }

    fn now() -> DateTime<Utc> {
        "2026-12-24T12:00:00Z".parse().unwrap()
    }

    fn later(minutes: i64) -> DateTime<Utc> {
        now() + TimeDelta::minutes(minutes)
    }

    /// Claude's five hours at `used`, seen at `at`, ending at `resets`.
    fn view(used: f32, at: DateTime<Utc>, resets: Option<DateTime<Utc>>) -> LimitsView {
        let shown = Shown {
            used_pct: used,
            resets_at: resets,
            source: Source::StatusLine,
            observed_at: at,
        };
        let mut claude = none(LimitAgent::Claude);
        claude.five_hour = Some(shown);
        LimitsView { agents: vec![claude] }
    }

    fn levels(warnings: &mut Warnings, used: f32, minutes: i64, resets: Option<DateTime<Utc>>) -> Vec<u8> {
        let at = later(minutes);
        let due = warnings.check(&view(used, at, resets), at);
        due.iter().map(|w| w.level).collect()
    }

    #[test]
    fn each_share_is_warned_of_once_in_a_window() {
        let mut w = Warnings::default();
        let end = Some(later(300));
        let said: Vec<Vec<u8>> = [50.0, 79.9, 80.0, 82.0, 94.9, 95.0, 99.0, 60.0, 96.0]
            .into_iter()
            .enumerate()
            .map(|(i, used)| levels(&mut w, used, i as i64, end))
            .collect();
        let want: [&[u8]; 9] = [&[], &[], &[1], &[], &[], &[2], &[], &[], &[]];
        assert_eq!(said, want);
        // Rounded a little differently by another source, it is the same window still.
        assert_eq!(levels(&mut w, 99.0, 10, Some(later(301))), Vec::<u8>::new());
    }

    #[test]
    fn the_next_window_is_warned_of_anew() {
        let mut w = Warnings::default();
        assert_eq!(
            levels(&mut w, 99.0, 0, Some(later(60))),
            [2],
            "both at once are one warning"
        );
        assert_eq!(levels(&mut w, 85.0, 70, Some(later(360))), [1]);
        // Without an end, what says so is that the use has gone down, or that the window cannot be that long.
        let mut w = Warnings::default();
        assert_eq!(levels(&mut w, 85.0, 0, None), [1]);
        assert_eq!(levels(&mut w, 78.0, 1, None), Vec::<u8>::new());
        assert_eq!(levels(&mut w, 85.0, 2, None), Vec::<u8>::new());
        assert_eq!(levels(&mut w, 10.0, 3, None), Vec::<u8>::new());
        assert_eq!(levels(&mut w, 85.0, 4, None), [1]);
        assert_eq!(levels(&mut w, 85.0, 6 * 60, None), [1]);
    }

    #[test]
    fn an_old_figure_warns_of_nothing() {
        let mut w = Warnings::default();
        assert!(w.check(&view(99.0, now(), None), later(6)).is_empty());
        assert_eq!(w.check(&view(99.0, later(6), None), later(7)).len(), 1);
    }

    #[test]
    fn a_limit_that_the_session_says_was_hit_is_not_said_twice() {
        let mut hit = view(100.0, now(), Some(later(60)));
        hit.agents[0].five_hour.as_mut().unwrap().source = Source::Session;
        let mut w = Warnings::default();
        assert!(
            w.check(&hit, now()).is_empty(),
            "that it was hit is an alert of its own"
        );
        assert_eq!(levels(&mut w, 99.0, 1, Some(later(60))), Vec::<u8>::new());
    }

    #[test]
    fn every_window_of_every_agent_is_its_own() {
        let mut both = view(85.0, now(), None);
        both.agents[0].weekly = both.agents[0].five_hour;
        let mut codex = none(LimitAgent::Codex);
        codex.weekly = both.agents[0].five_hour;
        both.agents.push(codex);
        let mut w = Warnings::default();
        let due: Vec<_> = w.check(&both, now()).iter().map(|w| (w.agent, w.window)).collect();
        assert_eq!(
            due,
            [
                (LimitAgent::Claude, Window::FiveHour),
                (LimitAgent::Claude, Window::Weekly),
                (LimitAgent::Codex, Window::Weekly)
            ]
        );
    }

    #[test]
    fn the_shares_that_are_warned_of_can_be_chosen() {
        let now = Utc::now();
        let shown = |used_pct| Shown {
            used_pct,
            resets_at: None,
            observed_at: now,
            source: Source::StatusLine,
        };
        let mut warnings = Warnings::at(vec![30, 60, 90]);
        let mut said = |used| {
            let warning = warnings.due(LimitAgent::Claude, Window::Weekly, shown(used), now);
            warning.map(|w| (w.level, warnings.is_last(w.level)))
        };
        assert_eq!(said(29.0), None);
        assert_eq!(said(30.0), Some((1, false)));
        // Five under the lowest share is still the same window, so nothing is said twice.
        assert_eq!(said(26.0), None);
        assert_eq!(said(61.0), Some((2, false)));
        assert_eq!(said(95.0), Some((3, true)));
        assert_eq!(said(24.0), None);
        assert_eq!(said(30.0), Some((1, false)), "another window");
        let mut none = Warnings::at(Vec::new());
        assert_eq!(none.due(LimitAgent::Claude, Window::Weekly, shown(100.0), now), None);
        assert!(
            !Warnings::at(vec![50]).is_last(1),
            "a single share is a warning, no more"
        );
    }
}
