//! What the daemon keeps of each pane to say what its agent does and when somebody is to be told (spec §3.4).
//! Pure: the clock is passed in.

use crate::model::Status;
use crate::reported::{Need, State, Told};
use chrono::{DateTime, Utc};
use std::time::{Duration, Instant};

/// How many alerts a program can cause at once, and how long one of them takes to be allowed again.
const BURST: u8 = 3;
const REFILL: Duration = Duration::from_secs(10);

/// The rate at which what a program prints may become alerts.
#[derive(Debug)]
pub struct Budget {
    left: u8,
    /// When the last one came back, or the first was taken.
    since: Option<Instant>,
}

impl Default for Budget {
    fn default() -> Budget {
        Budget {
            left: BURST,
            since: None,
        }
    }
}

impl Budget {
    /// Whether one more alert is allowed at `now`, which it then is taken as.
    pub fn take(&mut self, now: Instant) -> bool {
        if let Some(since) = self.since {
            let back = now.saturating_duration_since(since).as_secs() / REFILL.as_secs();
            if back > 0 {
                self.left = self.left.saturating_add(back.min(BURST.into()) as u8).min(BURST);
                self.since = Some(since + REFILL * u32::try_from(back).unwrap_or(u32::MAX));
            }
        }
        if self.left == 0 {
            return false;
        }
        // Counted from the first one that is missing.
        if self.left == BURST {
            self.since = Some(now);
        }
        self.left -= 1;
        true
    }
}

/// One pane, as far as it is watched.
#[derive(Debug, Default)]
pub struct Watch {
    /// What its program says of itself.
    told: Option<Told>,
    /// Since when it has been asking, for one that is.
    since: Option<DateTime<Utc>>,
    asks: Budget,
    notes: Budget,
}

impl Watch {
    /// Takes a change of what the program says of itself. Returns the text of an alert when it now asks for
    /// something new and one is allowed.
    pub fn hear(&mut self, told: Option<Told>, now: Instant, utc: DateTime<Utc>) -> Option<String> {
        let blocked = |told: &Option<Told>| told.as_ref().filter(|t| t.state == State::Blocked).cloned();
        let (before, asked) = (blocked(&self.told), blocked(&told));
        self.told = told;
        let Some(asked) = asked else {
            self.since = None;
            return None;
        };
        self.since.get_or_insert(utc);
        let new = before.is_none_or(|before| (before.need, &before.msg) != (asked.need, &asked.msg));
        (new && self.asks.take(now)).then(|| match asked.msg.is_empty() {
            true => wants(&asked).into(),
            false => asked.msg,
        })
    }

    /// Whether a notification of the program may be an alert, which it then is taken as.
    pub fn notify(&mut self, now: Instant) -> bool {
        self.notes.take(now)
    }

    /// Whether the program says what it does: what is read of it elsewhere is then a guess.
    pub fn reports(&self) -> bool {
        self.told.is_some()
    }

    /// What the program says it does, as a status.
    pub fn status(&self) -> Option<Status> {
        let told = self.told.as_ref()?;
        Some(match told.state {
            State::Blocked => Status::NeedsYou {
                what: match (told.need, told.msg.as_str()) {
                    (_, "") => wants(told).into(),
                    // As Claude's own files put it.
                    (Some(Need::Permission), msg) => format!("permission: {msg}"),
                    (_, msg) => msg.into(),
                },
                since: self.since.unwrap_or_default(),
            },
            State::Working => Status::Working { quiet_secs: 0 },
            State::Idle | State::Done | State::Error => Status::Idle,
        })
    }

    /// Whether the program says that it failed.
    pub fn failed(&self) -> bool {
        self.told.as_ref().is_some_and(|told| told.state == State::Error)
    }
}

/// What a program that asks wants, in a few words.
fn wants(told: &Told) -> &'static str {
    match told.need {
        Some(Need::Permission) => "permission",
        Some(Need::Question) => "a question",
        Some(Need::Auth) => "sign-in",
        None => "input",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn told(state: State, need: Option<Need>, msg: &str) -> Option<Told> {
        Some(Told {
            state,
            need,
            msg: msg.into(),
        })
    }

    fn at(secs: u64) -> (Instant, DateTime<Utc>) {
        thread_local!(static START: Instant = Instant::now());
        let utc = "2026-12-24T12:00:00Z".parse::<DateTime<Utc>>().unwrap();
        (
            START.with(|&start| start + Duration::from_secs(secs)),
            utc + chrono::Duration::seconds(secs as i64),
        )
    }

    fn hear(watch: &mut Watch, told: Option<Told>, secs: u64) -> Option<String> {
        let (now, utc) = at(secs);
        watch.hear(told, now, utc)
    }

    #[test]
    fn a_report_is_the_status_and_a_question_keeps_since_when_it_is_asked() {
        let mut watch = Watch::default();
        assert!(!watch.reports());
        assert_eq!(watch.status(), None);
        for (state, status) in [
            (State::Working, Status::Working { quiet_secs: 0 }),
            (State::Idle, Status::Idle),
            (State::Done, Status::Idle),
            (State::Error, Status::Idle),
        ] {
            hear(&mut watch, told(state, None, ""), 0);
            assert!(watch.reports());
            assert_eq!(watch.status(), Some(status), "{state:?}");
            assert_eq!(watch.failed(), state == State::Error);
        }
        let waits = |what: &str, since| Status::NeedsYou {
            what: what.into(),
            since,
        };
        hear(&mut watch, told(State::Blocked, Some(Need::Permission), "Bash(ls)"), 5);
        assert_eq!(watch.status(), Some(waits("permission: Bash(ls)", at(5).1)));
        hear(&mut watch, told(State::Blocked, Some(Need::Question), "Which one?"), 9);
        assert_eq!(
            watch.status(),
            Some(waits("Which one?", at(5).1)),
            "it has waited since"
        );
        hear(&mut watch, told(State::Working, None, ""), 10);
        hear(&mut watch, told(State::Blocked, None, ""), 20);
        assert_eq!(watch.status(), Some(waits("input", at(20).1)));
        hear(&mut watch, None, 30);
        assert!(!watch.reports() && watch.status().is_none());
    }

    #[test]
    fn each_new_question_is_one_alert() {
        let mut watch = Watch::default();
        let asks = |msg: &str| told(State::Blocked, None, msg);
        assert_eq!(hear(&mut watch, told(State::Working, None, "busy"), 0), None);
        assert_eq!(hear(&mut watch, asks("Which one?"), 1).as_deref(), Some("Which one?"));
        assert_eq!(hear(&mut watch, asks("Which one?"), 2), None, "the same one");
        assert_eq!(hear(&mut watch, asks("And now?"), 3).as_deref(), Some("And now?"));
        assert_eq!(hear(&mut watch, told(State::Working, None, ""), 4), None);
        assert_eq!(hear(&mut watch, asks("And now?"), 5).as_deref(), Some("And now?"));
        for (need, words) in [
            (Need::Permission, "permission"),
            (Need::Question, "a question"),
            (Need::Auth, "sign-in"),
        ] {
            let mut watch = Watch::default();
            let got = hear(&mut watch, told(State::Blocked, Some(need), ""), 0);
            assert_eq!(got.as_deref(), Some(words));
        }
    }

    #[test]
    fn a_program_that_asks_without_pause_raises_an_alert_now_and_then() {
        let mut watch = Watch::default();
        let mut alerts = Vec::new();
        for secs in 0..40 {
            let asked = told(State::Blocked, None, &format!("question {secs}"));
            if hear(&mut watch, asked, secs).is_some() {
                alerts.push(secs);
            }
        }
        assert_eq!(alerts, [0, 1, 2, 10, 20, 30]);
        assert!(watch.status().is_some(), "the pane still says that it asks");
    }

    #[test]
    fn a_budget_saves_up_no_more_than_its_burst() {
        let mut budget = Budget::default();
        let taken = |budget: &mut Budget, secs| (0..10).filter(|_| budget.take(at(secs).0)).count();
        assert_eq!(taken(&mut budget, 0), 3);
        assert_eq!(taken(&mut budget, 25), 2);
        assert_eq!(taken(&mut budget, 3600), 3);
    }
}
