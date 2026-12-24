//! What the daemon keeps of each pane to say what its agent does and when somebody is to be told (spec §3.4).
//! Pure: the clock is passed in.

use crate::model::Status;
use crate::reported::{Need, State, Told};
use chrono::{DateTime, Utc};
use std::time::{Duration, Instant};

/// How many alerts a program can cause at once, and how long one of them takes to be allowed again.
const BURST: u8 = 3;
const REFILL: Duration = Duration::from_secs(10);
/// How often a program can set the clipboard.
const COPY_EVERY: Duration = Duration::from_secs(1);
/// How close to an alert for what a program reports a notification of its own is taken to be about the same.
const SAME_WITHIN: Duration = Duration::from_secs(2);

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

    /// When the next one comes back, while one is missing.
    fn due(&self) -> Option<Instant> {
        self.since.map(|since| since + REFILL)
    }
}

/// What a change that was heard calls for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Heard {
    /// It asks for something new: the text of the alert.
    Asks(String),
    /// It has finished while nobody looked at it.
    Finished { failed: bool, body: String },
}

/// What an agent was last heard to do, by whoever says such things: its program, or the files of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Working,
    Blocked,
    Idle,
    Done,
    Failed,
    /// Nothing that a finish can come from or be.
    Other,
}

impl From<State> for Phase {
    fn from(state: State) -> Phase {
        match state {
            State::Idle => Phase::Idle,
            State::Working => Phase::Working,
            State::Done => Phase::Done,
            State::Blocked => Phase::Blocked,
            State::Error => Phase::Failed,
        }
    }
}

/// One pane, as far as it is watched.
#[derive(Debug, Default)]
pub struct Watch {
    /// What its program says of itself.
    told: Option<Told>,
    /// Since when it has been asking, for one that is.
    since: Option<DateTime<Utc>>,
    /// The session whose files were last asked; `None` while the program says it itself.
    source: Option<String>,
    last: Option<Phase>,
    /// The finish there has been since its work was last under way: whether that was a failure. Whatever says
    /// it again, it is no news.
    ended: Option<bool>,
    /// Set while it has finished and nobody has looked: whether it failed.
    unseen: Option<bool>,
    asks: Budget,
    /// Set while the question it asks now has not been raised: the budget had none left.
    owed: bool,
    notes: Budget,
    finishes: Budget,
    /// When an alert for what its program reports was last raised.
    raised: Option<Instant>,
    /// When a request for the clipboard last went through.
    copied: Option<Instant>,
    /// Requests that did not, since that was last told, and when it was.
    dropped: u32,
    told_dropped: Option<Instant>,
}

impl Watch {
    /// Takes a change of what the program says of itself. `looked` says whether somebody has the pane before
    /// them. Returns what to alert, when something is to be and may be.
    pub fn hear(&mut self, told: Option<Told>, looked: bool, now: Instant, utc: DateTime<Utc>) -> Option<Heard> {
        let heard = self.change(told, looked, now, utc);
        if heard.is_some() {
            self.raised = Some(now);
        }
        heard
    }

    fn change(&mut self, told: Option<Told>, looked: bool, now: Instant, utc: DateTime<Utc>) -> Option<Heard> {
        let blocked = |told: &Option<Told>| told.as_ref().filter(|t| t.state == State::Blocked).cloned();
        let (before, asked) = (blocked(&self.told), blocked(&told));
        if self.source.take().is_some() {
            self.last = None;
        }
        let phase = told.as_ref().map(|t| Phase::from(t.state));
        let said = told.as_ref().map(|t| t.msg.clone()).unwrap_or_default();
        self.told = told;
        let finished = match phase {
            Some(phase) => self.enter(phase, &said, looked, now),
            None => {
                (self.last, self.ended) = (None, None);
                None
            }
        };
        let Some(asked) = asked else {
            (self.since, self.owed) = (None, false);
            return finished;
        };
        self.since.get_or_insert(utc);
        let new = before.is_none_or(|before| (before.need, &before.msg) != (asked.need, &asked.msg));
        if !new {
            return None;
        }
        self.owed = !self.asks.take(now);
        (!self.owed).then(|| question(asked))
    }

    /// The question it asks now, when that could not be raised as it came and can be at `now`: whoever has
    /// left by then has no other way to learn that the agent waits.
    pub fn owed_question(&mut self, now: Instant) -> Option<Heard> {
        let asked = self.told.clone().filter(|_| self.owed)?;
        if !self.asks.take(now) {
            return None;
        }
        (self.owed, self.raised) = (false, Some(now));
        Some(question(asked))
    }

    /// When [`Watch::owed_question`] has something to give, for who does not look all the time.
    pub fn question_due(&self) -> Option<Instant> {
        self.asks.due().filter(|_| self.owed)
    }

    /// Takes what the files of the session `key` say, for a pane whose program says nothing.
    pub fn logged(&mut self, key: &str, status: &Status, looked: bool, now: Instant) -> Option<Heard> {
        if self.reports() {
            return None;
        }
        if self.source.as_deref() != Some(key) {
            self.source = Some(key.into());
            self.last = None;
        }
        let phase = match status {
            Status::Working { .. } => Phase::Working,
            Status::NeedsYou { .. } => Phase::Blocked,
            Status::Idle => Phase::Idle,
            Status::RateLimited { .. } | Status::Dead { .. } => Phase::Other,
        };
        self.enter(phase, "", looked, now)
    }

    /// The finish, if `phase` is one after what came before.
    fn enter(&mut self, phase: Phase, said: &str, looked: bool, now: Instant) -> Option<Heard> {
        let before = self.last.replace(phase);
        let failed = match phase {
            Phase::Working => {
                (self.unseen, self.ended) = (None, None);
                return None;
            }
            Phase::Done => false,
            Phase::Failed => true,
            Phase::Idle if before == Some(Phase::Working) => false,
            _ => return None,
        };
        // A failure is still news after it was said to be done.
        if self.ended.is_some_and(|was_failure| was_failure || !failed) {
            return None;
        }
        self.ended = Some(failed);
        if looked {
            return None;
        }
        self.unseen = Some(failed);
        let body = match (said, failed) {
            ("", false) => "finished",
            ("", true) => "failed",
            (said, _) => said,
        };
        self.finishes.take(now).then(|| Heard::Finished {
            failed,
            body: body.into(),
        })
    }

    /// Somebody has the pane before them. Returns whether there was something they had not seen.
    pub fn seen(&mut self) -> bool {
        self.unseen.take().is_some()
    }

    /// Of a pane that has finished unseen, whether it failed. Not while it asks, which is shown instead.
    pub fn finished(&self) -> Option<bool> {
        self.unseen.filter(|_| self.last != Some(Phase::Blocked))
    }

    /// Whether a request of the program to set the clipboard goes through at `now`: one a second (spec §3.3).
    /// One that does not is counted.
    pub fn copy(&mut self, now: Instant) -> bool {
        let soon = self
            .copied
            .is_some_and(|at| now.saturating_duration_since(at) < COPY_EVERY);
        if soon {
            self.dropped(1);
        } else {
            self.copied = Some(now);
        }
        !soon
    }

    /// Counts `n` requests for the clipboard that were not passed on.
    pub fn dropped(&mut self, n: u32) {
        self.dropped = self.dropped.saturating_add(n);
    }

    /// How many have been dropped since this was last told, when it is time to tell again.
    pub fn tell_dropped(&mut self, now: Instant) -> Option<u32> {
        let soon = self
            .told_dropped
            .is_some_and(|at| now.saturating_duration_since(at) < REFILL);
        if self.dropped == 0 || soon {
            return None;
        }
        self.told_dropped = Some(now);
        Some(std::mem::take(&mut self.dropped))
    }

    /// Whether a notification of the program at `now` is of what it has just reported, and was told with that:
    /// one that reports can be set to notify as well.
    pub fn told_already(&self, now: Instant) -> bool {
        self.reports()
            && self
                .raised
                .is_some_and(|at| now.saturating_duration_since(at) < SAME_WITHIN)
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

/// The alert for what a blocked program asks.
fn question(asked: Told) -> Heard {
    Heard::Asks(match asked.msg.is_empty() {
        true => wants(&asked).into(),
        false => asked.msg,
    })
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
        match watch.hear(told, false, now, utc) {
            Some(Heard::Asks(body)) => Some(body),
            _ => None,
        }
    }

    /// Says `state` while nobody looks, and gives what is raised for having finished.
    fn says(watch: &mut Watch, state: State, secs: u64) -> Option<Heard> {
        let (now, utc) = at(secs);
        watch.hear(told(state, None, ""), false, now, utc)
    }

    fn done(body: &str) -> Option<Heard> {
        Some(Heard::Finished {
            failed: false,
            body: body.into(),
        })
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
    fn a_question_that_met_an_empty_budget_is_raised_once_there_is_one_again() {
        let mut watch = Watch::default();
        for secs in 0..3 {
            let asked = told(State::Blocked, None, "Again?");
            assert!(hear(&mut watch, asked, secs).is_some());
            hear(&mut watch, told(State::Working, None, ""), secs);
        }
        assert_eq!(watch.question_due(), None, "nothing is owed");
        assert_eq!(hear(&mut watch, told(State::Blocked, None, "Last one?"), 6), None);
        assert_eq!(watch.question_due(), Some(at(10).0));
        assert_eq!(watch.owed_question(at(9).0), None);
        assert_eq!(watch.owed_question(at(10).0), Some(Heard::Asks("Last one?".into())));
        assert_eq!((watch.owed_question(at(600).0), watch.question_due()), (None, None));
    }

    #[test]
    fn a_question_that_is_answered_before_the_budget_is_back_is_not_raised_after() {
        let mut watch = Watch::default();
        for secs in 0..4 {
            hear(
                &mut watch,
                told(State::Blocked, None, &format!("question {secs}")),
                secs,
            );
        }
        assert!(watch.question_due().is_some());
        hear(&mut watch, told(State::Working, None, ""), 5);
        assert_eq!((watch.question_due(), watch.owed_question(at(60).0)), (None, None));
    }

    #[test]
    fn a_budget_saves_up_no_more_than_its_burst() {
        let mut budget = Budget::default();
        let taken = |budget: &mut Budget, secs| (0..10).filter(|_| budget.take(at(secs).0)).count();
        assert_eq!(taken(&mut budget, 0), 3);
        assert_eq!(taken(&mut budget, 25), 2);
        assert_eq!(taken(&mut budget, 3600), 3);
    }

    #[test]
    fn going_from_work_to_rest_unseen_is_to_have_finished() {
        let mut watch = Watch::default();
        assert_eq!(says(&mut watch, State::Idle, 0), None, "it has not worked");
        assert_eq!(watch.finished(), None);
        assert_eq!(says(&mut watch, State::Working, 1), None);
        assert_eq!(says(&mut watch, State::Idle, 2), done("finished"));
        assert_eq!(watch.finished(), Some(false));
        // Said again in other words it is the same finish.
        assert_eq!(says(&mut watch, State::Done, 3), None);
        assert_eq!(says(&mut watch, State::Idle, 4), None);
        assert_eq!(says(&mut watch, State::Done, 5), None);
        assert_eq!(watch.finished(), Some(false), "until it is looked at");
        assert!(watch.seen() && !watch.seen());
        assert_eq!(watch.finished(), None);
    }

    #[test]
    fn done_and_failed_are_finishes_of_their_own() {
        let mut watch = Watch::default();
        let (now, utc) = at(0);
        let heard = watch.hear(told(State::Done, None, "3 files changed"), false, now, utc);
        assert_eq!(heard, done("3 files changed"));
        assert_eq!(says(&mut watch, State::Working, 1), None);
        assert_eq!(watch.finished(), None, "it is at it again");
        let failed = Some(Heard::Finished {
            failed: true,
            body: "failed".into(),
        });
        assert_eq!(says(&mut watch, State::Error, 2), failed);
        assert_eq!(watch.finished(), Some(true));
        let asks = Some(Heard::Asks("input".into()));
        assert_eq!(
            says(&mut watch, State::Blocked, 3),
            asks,
            "a question has its own alert"
        );
        assert_eq!(watch.finished(), None);
        assert_eq!(
            says(&mut watch, State::Idle, 4),
            None,
            "an answer that ends it is no finish"
        );
    }

    #[test]
    fn a_done_that_comes_back_after_a_question_is_no_new_finish() {
        // As when a part of the program asks something after the whole was done, and is then gone.
        let mut watch = Watch::default();
        let (now, utc) = at(0);
        says(&mut watch, State::Working, 0);
        watch.hear(told(State::Done, None, ""), true, now, utc);
        says(&mut watch, State::Blocked, 1);
        assert_eq!(says(&mut watch, State::Done, 2), None);
        assert_eq!(watch.finished(), None, "it was looked at");
        // One that nobody saw is still there to be seen once the question is gone.
        says(&mut watch, State::Working, 3);
        assert_eq!(says(&mut watch, State::Done, 4), done("finished"));
        says(&mut watch, State::Blocked, 5);
        assert_eq!(watch.finished(), None, "it asks");
        assert_eq!(says(&mut watch, State::Done, 6), None);
        assert_eq!(watch.finished(), Some(false));
        // That it failed after all is news.
        assert!(says(&mut watch, State::Error, 7).is_some());
        assert_eq!(says(&mut watch, State::Done, 8), None);
        assert_eq!(says(&mut watch, State::Error, 9), None);
    }

    #[test]
    fn what_is_looked_at_and_what_merely_stops_reporting_is_not_marked() {
        let mut watch = Watch::default();
        let (now, utc) = at(0);
        watch.hear(told(State::Working, None, ""), true, now, utc);
        assert_eq!(watch.hear(told(State::Done, None, ""), true, now, utc), None);
        assert_eq!(watch.finished(), None);
        says(&mut watch, State::Working, 1);
        assert_eq!(watch.hear(None, false, now, utc), None, "gone, not done");
        assert_eq!(watch.finished(), None);
    }

    #[test]
    fn the_files_of_a_session_say_it_too_unless_its_program_does() {
        let working = Status::Working { quiet_secs: 0 };
        let asks = Status::NeedsYou {
            what: "x".into(),
            since: at(0).1,
        };
        let logged = |watch: &mut Watch, key: &str, status: &Status| watch.logged(key, status, false, at(0).0);
        let mut watch = Watch::default();
        assert_eq!(logged(&mut watch, "claude:a", &working), None);
        assert_eq!(logged(&mut watch, "claude:b", &Status::Idle), None, "another session");
        assert_eq!(logged(&mut watch, "claude:b", &asks), None);
        assert_eq!(
            logged(&mut watch, "claude:b", &Status::Idle),
            None,
            "it was not working"
        );
        logged(&mut watch, "claude:b", &working);
        assert_eq!(logged(&mut watch, "claude:b", &Status::Idle), done("finished"));
        assert_eq!(logged(&mut watch, "claude:b", &Status::Idle), None);
        assert_eq!(watch.finished(), Some(false));
        logged(&mut watch, "claude:b", &working);
        assert_eq!(watch.finished(), None);
        // From when the program says it itself, the files are not asked.
        says(&mut watch, State::Working, 1);
        assert_eq!(logged(&mut watch, "claude:b", &Status::Idle), None);
        assert_eq!(watch.finished(), None);
    }

    #[test]
    fn a_program_that_finishes_without_pause_raises_an_alert_now_and_then() {
        let mut watch = Watch::default();
        let finishes = (0..30)
            .filter(|&secs| {
                says(&mut watch, State::Working, secs);
                says(&mut watch, State::Done, secs).is_some()
            })
            .count();
        assert_eq!(finishes, 5);
        assert_eq!(watch.finished(), Some(false), "marked all the same");
    }

    #[test]
    fn the_clipboard_is_set_once_a_second_and_the_rest_is_counted() {
        let mut watch = Watch::default();
        let start = at(0).0;
        let after = |ms| start + Duration::from_millis(ms);
        assert!(watch.copy(after(0)));
        assert!(!watch.copy(after(10)) && !watch.copy(after(999)));
        assert!(watch.copy(after(1000)));
        // Told at once, and then what has gathered every ten seconds.
        assert_eq!(watch.tell_dropped(after(1000)), Some(2));
        assert_eq!(watch.tell_dropped(after(1001)), None, "nothing new");
        watch.dropped(3);
        assert_eq!(watch.tell_dropped(after(5000)), None, "too soon");
        watch.dropped(1);
        assert_eq!(watch.tell_dropped(after(11_000)), Some(4));
    }
}
