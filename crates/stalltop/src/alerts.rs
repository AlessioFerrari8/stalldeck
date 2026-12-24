//! Turns status changes into alerts. Each alert fires once per transition.

use crate::model::{Session, Status};
use chrono::{DateTime, Local, TimeDelta, Utc};
use std::collections::{HashMap, HashSet};

/// A limit cleared this close to its reset time counts as reset (clocks and polls drift).
const RESUME_GRACE_SECS: i64 = 5;

/// `session` is the [`Session::key`] of the one that raised it: several sessions can work in one project.
#[derive(Debug, Clone, PartialEq)]
pub enum Alert {
    NeedsYou {
        session: String,
        project: String,
        what: String,
    },
    Limited {
        session: String,
        project: String,
        kind: String,
        reset_at: Option<DateTime<Utc>>,
    },
    CanResume {
        session: String,
        project: String,
    },
}

impl Alert {
    /// The key of the session it is about.
    pub fn session(&self) -> &str {
        match self {
            Alert::NeedsYou { session, .. } | Alert::Limited { session, .. } | Alert::CanResume { session, .. } => {
                session
            }
        }
    }

    /// The project that session works in.
    pub fn project(&self) -> &str {
        match self {
            Alert::NeedsYou { project, .. } | Alert::Limited { project, .. } | Alert::CanResume { project, .. } => {
                project
            }
        }
    }

    /// What has happened to it, to go after a name.
    pub fn event(&self) -> &'static str {
        match self {
            Alert::NeedsYou { .. } => "needs you",
            Alert::Limited { .. } => "hit a limit",
            Alert::CanResume { .. } => "can resume",
        }
    }

    /// (title, body) for a desktop notification.
    pub fn message(&self) -> (String, String) {
        let body = match self {
            Alert::NeedsYou { what, .. } => what.clone(),
            Alert::Limited { kind, reset_at, .. } => {
                let when = reset_at
                    .map(|t| format!("resets {}", t.with_timezone(&Local).format("%H:%M")))
                    .unwrap_or_else(|| "reset time unknown".into());
                format!("{kind} limit · {when}")
            }
            Alert::CanResume { .. } => "The usage limit has reset.".into(),
        };
        (format!("{} {}", self.project(), self.event()), body)
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Seen {
    NeedsYou(String),
    Limited,
    Other,
}

#[derive(Default)]
pub struct Alerter {
    primed: bool,
    prev: HashMap<String, Seen>,
    /// Limited sessions whose reset is still in the future: key -> reset time.
    waiting_reset: HashMap<String, DateTime<Utc>>,
}

impl Alerter {
    /// Call once per poll with every visible session. The first call only records
    /// state, so sessions already stuck when stalltop starts do not alert.
    pub fn update(&mut self, sessions: &[Session], now: DateTime<Utc>) -> Vec<Alert> {
        let mut out = Vec::new();
        let mut present = HashSet::new();
        for s in sessions {
            let key = s.key();
            present.insert(key.clone());
            let seen = match &s.status {
                Status::NeedsYou { what, .. } => Seen::NeedsYou(what.clone()),
                Status::RateLimited { .. } => Seen::Limited,
                _ => Seen::Other,
            };
            let changed = self.prev.get(&key) != Some(&seen);
            if self.primed && changed {
                match &s.status {
                    Status::NeedsYou { what, .. } => out.push(Alert::NeedsYou {
                        session: key.clone(),
                        project: s.project.clone(),
                        what: what.clone(),
                    }),
                    // A limit that already reset (e.g. an old transcript resumed) is not news.
                    Status::RateLimited { kind, reset_at } if reset_at.is_none_or(|r| r > now) => {
                        out.push(Alert::Limited {
                            session: key.clone(),
                            project: s.project.clone(),
                            kind: kind.clone(),
                            reset_at: *reset_at,
                        })
                    }
                    _ => {}
                }
            }
            match &s.status {
                Status::RateLimited { reset_at: Some(r), .. } if *r > now => {
                    self.waiting_reset.insert(key.clone(), *r);
                }
                Status::RateLimited { reset_at: Some(r), .. } => {
                    if self.waiting_reset.remove(&key) == Some(*r) {
                        out.push(Alert::CanResume {
                            session: key.clone(),
                            project: s.project.clone(),
                        });
                    }
                }
                Status::RateLimited { reset_at: None, .. } | Status::Dead { .. } => {
                    self.waiting_reset.remove(&key);
                }
                // The limit was cleared (e.g. "Usage limit reset" line) before a poll saw
                // the reset time pass: still announce it when the reset time has come.
                _ => {
                    if self
                        .waiting_reset
                        .remove(&key)
                        .is_some_and(|r| r <= now + TimeDelta::seconds(RESUME_GRACE_SECS))
                    {
                        out.push(Alert::CanResume {
                            session: key.clone(),
                            project: s.project.clone(),
                        });
                    }
                }
            }
            self.prev.insert(key, seen);
        }
        self.prev.retain(|k, _| present.contains(k));
        self.waiting_reset.retain(|k, _| present.contains(k));
        self.primed = true;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Activity, Agent, Session, Status, into_session};
    use chrono::{DateTime, Utc};

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    fn session(id: &str, status: Status) -> Session {
        let t = utc("2026-09-26T12:00:00Z");
        into_session(
            Agent::Claude,
            id,
            Some(1),
            format!("/p/{id}").as_ref(),
            t,
            status,
            &Activity::default(),
            t,
        )
    }

    fn needs(what: &str) -> Status {
        Status::NeedsYou {
            what: what.into(),
            since: utc("2026-09-26T12:00:00Z"),
        }
    }

    fn limited(reset: &str) -> Status {
        Status::RateLimited {
            kind: "session".into(),
            reset_at: Some(utc(reset)),
        }
    }

    #[test]
    fn first_poll_is_silent() {
        let mut a = Alerter::default();
        assert!(
            a.update(&[session("a", needs("Bash"))], utc("2026-09-26T12:00:00Z"))
                .is_empty()
        );
    }

    #[test]
    fn transition_alerts_once() {
        let mut a = Alerter::default();
        let now = utc("2026-09-26T12:00:00Z");
        a.update(&[session("a", Status::Idle)], now);
        let out = a.update(&[session("a", needs("Bash(ls)"))], now);
        assert_eq!(
            out,
            vec![Alert::NeedsYou {
                session: "claude:a".into(),
                project: "a".into(),
                what: "Bash(ls)".into()
            }]
        );
        assert!(a.update(&[session("a", needs("Bash(ls)"))], now).is_empty());
        // A different prompt is a new reason to call the human.
        assert_eq!(a.update(&[session("a", needs("Edit(x)"))], now).len(), 1);
    }

    #[test]
    fn limit_then_resume() {
        let mut a = Alerter::default();
        a.update(&[session("a", Status::Idle)], utc("2026-09-26T12:00:00Z"));
        let out = a.update(
            &[session("a", limited("2026-09-26T13:00:00Z"))],
            utc("2026-09-26T12:01:00Z"),
        );
        assert!(matches!(out[..], [Alert::Limited { .. }]));
        assert!(
            a.update(
                &[session("a", limited("2026-09-26T13:00:00Z"))],
                utc("2026-09-26T12:30:00Z")
            )
            .is_empty()
        );
        let out = a.update(
            &[session("a", limited("2026-09-26T13:00:00Z"))],
            utc("2026-09-26T13:00:01Z"),
        );
        assert_eq!(
            out,
            vec![Alert::CanResume {
                session: "claude:a".into(),
                project: "a".into()
            }]
        );
        assert!(
            a.update(
                &[session("a", limited("2026-09-26T13:00:00Z"))],
                utc("2026-09-26T13:00:02Z")
            )
            .is_empty()
        );
    }

    #[test]
    fn limit_seen_at_startup_still_announces_resume() {
        let mut a = Alerter::default();
        assert!(
            a.update(
                &[session("a", limited("2026-09-26T13:00:00Z"))],
                utc("2026-09-26T12:00:00Z")
            )
            .is_empty()
        );
        let out = a.update(
            &[session("a", limited("2026-09-26T13:00:00Z"))],
            utc("2026-09-26T13:00:01Z"),
        );
        assert_eq!(
            out,
            vec![Alert::CanResume {
                session: "claude:a".into(),
                project: "a".into()
            }]
        );
    }

    #[test]
    fn limit_already_past_at_startup_is_silent() {
        let mut a = Alerter::default();
        assert!(
            a.update(
                &[session("a", limited("2026-09-26T11:00:00Z"))],
                utc("2026-09-26T12:00:00Z")
            )
            .is_empty()
        );
        assert!(
            a.update(
                &[session("a", limited("2026-09-26T11:00:00Z"))],
                utc("2026-09-26T12:00:01Z")
            )
            .is_empty()
        );
    }

    #[test]
    fn leaving_the_limit_at_reset_time_still_announces_resume() {
        // The automatic "Usage limit reset" line cleared the limit before any poll
        // saw the reset time pass.
        let mut a = Alerter::default();
        a.update(
            &[session("a", limited("2026-09-26T13:00:00Z"))],
            utc("2026-09-26T12:00:00Z"),
        );
        let out = a.update(&[session("a", Status::Idle)], utc("2026-09-26T12:59:57Z"));
        assert_eq!(
            out,
            vec![Alert::CanResume {
                session: "claude:a".into(),
                project: "a".into()
            }]
        );
    }

    #[test]
    fn leaving_the_limit_early_is_not_a_resume() {
        let mut a = Alerter::default();
        a.update(
            &[session("a", limited("2026-09-26T13:00:00Z"))],
            utc("2026-09-26T12:00:00Z"),
        );
        assert!(
            a.update(&[session("a", Status::Idle)], utc("2026-09-26T12:30:00Z"))
                .is_empty()
        );
        let dead = Status::Dead {
            since: utc("2026-09-26T13:00:00Z"),
        };
        a.update(
            &[session("b", limited("2026-09-26T13:00:00Z"))],
            utc("2026-09-26T12:00:00Z"),
        );
        assert!(a.update(&[session("b", dead)], utc("2026-09-26T13:00:01Z")).is_empty());
    }

    #[test]
    fn a_limit_that_already_reset_does_not_alert() {
        // e.g. `claude --resume` of an old transcript that ends with a limit error.
        let mut a = Alerter::default();
        a.update(&[session("a", Status::Idle)], utc("2026-09-26T12:00:00Z"));
        assert!(
            a.update(
                &[session("a", limited("2026-09-26T11:00:00Z"))],
                utc("2026-09-26T12:00:01Z")
            )
            .is_empty()
        );
    }
}
