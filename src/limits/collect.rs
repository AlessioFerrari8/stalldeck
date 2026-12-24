//! The limits collector (spec §6.5.8): run on the stats thread right after each poll, it
//! gathers what the agents report about their limits from the tap files, the Codex logs (where
//! stalltop is built) and the sessions' own status.

use super::agy;
#[cfg(stalltop)]
use super::codex::CodexReader;
use super::snapshot::{Reading, Source, Window};
use super::tap::TapReader;
use crate::model::{Agent, Session, Status};
use chrono::{DateTime, Utc};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

/// Reads every reported figure once per poll. The readers of many files keep what they already
/// parsed, so a poll reads only those that changed.
pub struct Collector {
    /// Claude's tap files; none without a limits directory.
    tap: Option<TapReader>,
    /// The limits directory, for agy's file.
    limits: Option<PathBuf>,
    /// Codex's session logs, read with stalltop's pieces (spec §6.5.6).
    #[cfg(stalltop)]
    codex: CodexReader,
    /// Makes the next `read` panic, to show that a panic costs one update only.
    #[cfg(test)]
    pub(crate) panic_next: bool,
}

impl Collector {
    /// `home` is `--home` (None: the user's own); `limits_dir` is where the tap writes.
    pub fn new(home: Option<&Path>, limits_dir: Option<PathBuf>) -> Collector {
        #[cfg(not(stalltop))]
        let _ = home;
        Collector {
            tap: limits_dir.as_deref().map(TapReader::new),
            limits: limits_dir,
            #[cfg(stalltop)]
            codex: CodexReader::new(&stalltop::providers::Roots::resolve(home), home),
            #[cfg(test)]
            panic_next: false,
        }
    }

    /// The readings of this poll: the tap files, the Codex logs where stalltop is built, and
    /// one from each session stalltop reports as rate-limited.
    pub fn read(&mut self, sessions: &[Session], now: DateTime<Utc>) -> Vec<Reading> {
        #[cfg(test)]
        if std::mem::take(&mut self.panic_next) {
            panic!("the collector panicked, as the test asked");
        }
        let mut out = Vec::new();
        if let Some(tap) = &mut self.tap {
            out.extend(tap.read(now));
        }
        if let Some(limits) = &self.limits {
            out.extend(agy::read_quota(limits, now));
        }
        #[cfg(stalltop)]
        out.extend(self.codex.read(now));
        out.extend(sessions.iter().filter_map(|s| from_session(s, now)));
        out
    }

    /// [`read`](Self::read), with a panic caught: it costs this poll's readings and nothing
    /// else (spec §6.5.8). The readers hold only caches, which the next poll refreshes.
    pub fn read_guarded(&mut self, sessions: &[Session], now: DateTime<Utc>) -> Vec<Reading> {
        catch_unwind(AssertUnwindSafe(|| self.read(sessions, now))).unwrap_or_default()
    }
}

/// A session stalltop reports as rate-limited, as a 100 % reading of the window its limit
/// names: `5-hour` and `session` the 5-hour one, `weekly` the week; any other kind (a spending
/// cap, a plain "usage") names no window the dock shows.
fn from_session(s: &Session, now: DateTime<Utc>) -> Option<Reading> {
    let Status::RateLimited { kind, reset_at } = &s.status else {
        return None;
    };
    let window = match kind.as_str() {
        "5-hour" | "session" => Window::FiveHour,
        "weekly" => Window::Weekly,
        _ => return None,
    };
    let (label, _) = s.key.split_once(':')?;
    let agent = [Agent::Claude, Agent::Codex, Agent::Gemini]
        .into_iter()
        .find(|a| a.label() == label)?;
    Reading::new(agent.into(), window, 100.0, *reset_at, Source::Session, now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::LimitAgent;
    use crate::limits::tap::{parse_payload, write_state};
    use crate::platform::testing::TempDir;
    use chrono::TimeDelta;

    fn limited(agent: Agent, id: &str, kind: &str, reset_at: Option<DateTime<Utc>>) -> Session {
        let status = Status::RateLimited {
            kind: kind.into(),
            reset_at,
        };
        Session::new(agent, id, Path::new("/work/api"), Utc::now(), status)
    }

    /// A collector that sees nothing on disk: its home and limits directory are empty.
    fn empty(dir: &TempDir) -> Collector {
        Collector::new(Some(&dir.path().join("home")), None)
    }

    #[test]
    fn a_rate_limited_session_becomes_a_reading() {
        let dir = TempDir::new("collect-session");
        let now = Utc::now();
        let reset = now + TimeDelta::hours(2);
        let sessions = [
            limited(Agent::Claude, "a", "5-hour", Some(reset)),
            limited(Agent::Claude, "b", "session", Some(reset)),
            limited(Agent::Codex, "c", "weekly", Some(reset)),
            limited(Agent::Claude, "d", "monthly spend", Some(reset)),
            limited(Agent::Gemini, "e", "usage", Some(reset)),
            Session::new(Agent::Claude, "f", Path::new("/w"), now, Status::Idle),
        ];
        let got = empty(&dir).read(&sessions, now);
        let mut seen: Vec<(LimitAgent, Window)> = got.iter().map(|r| (r.agent, r.window)).collect();
        seen.sort_by_key(|&(a, w)| (a, w as u8));
        assert_eq!(
            seen,
            [
                (LimitAgent::Claude, Window::FiveHour),
                (LimitAgent::Claude, Window::FiveHour),
                (LimitAgent::Codex, Window::Weekly)
            ]
        );
        for r in &got {
            assert_eq!(r.used_pct, 100.0);
            assert_eq!(r.resets_at, Some(reset));
            assert_eq!(r.source, Source::Session);
            assert_eq!(r.observed_at, now);
        }
        // An unparsed reset time still makes a reading, which `merge` ages out on its own.
        let got = empty(&dir).read(&[limited(Agent::Claude, "g", "weekly", None)], now);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].resets_at, None);
    }

    #[test]
    fn tap_files_are_read() {
        let dir = TempDir::new("collect-tap");
        let now = Utc::now();
        let five = (now + TimeDelta::hours(1)).timestamp();
        let week = (now + TimeDelta::days(3)).timestamp();
        let payload = format!(
            r#"{{"session_id":"s1","rate_limits":{{"five_hour":{{"used_percentage":23.5,"resets_at":{five}}},"seven_day":{{"used_percentage":41.0,"resets_at":{week}}}}}}}"#
        );
        let limits = dir.path().join("limits");
        crate::runtime::ensure_dir(&limits).unwrap();
        write_state(&limits, &parse_payload(payload.as_bytes()).unwrap(), now).unwrap();
        let mut c = Collector::new(Some(&dir.path().join("home")), Some(limits));
        let got = c.read(&[], now);
        assert_eq!(got.len(), 2, "{got:?}");
        let five_hour = got.iter().find(|r| r.window == Window::FiveHour).unwrap();
        assert_eq!(
            (five_hour.agent, five_hour.source),
            (LimitAgent::Claude, Source::StatusLine)
        );
        assert_eq!(five_hour.used_pct, 23.5);
        assert!(got.iter().any(|r| r.window == Window::Weekly && r.used_pct == 41.0));
        // Without a limits directory there is no tap to read.
        assert!(empty(&dir).read(&[], now).is_empty());
    }

    #[test]
    fn agys_quota_is_read() {
        let dir = TempDir::new("collect-agy");
        let now = Utc::now();
        let limits = dir.path().join("limits");
        crate::runtime::ensure_dir(&limits).unwrap();
        let weekly = Some(agy::Win {
            used_pct: 7.0,
            resets_at: None,
        });
        let quota = agy::Quota {
            in_use: Some(0),
            groups: [
                agy::Figures {
                    weekly,
                    ..agy::Figures::default()
                },
                agy::Figures::default(),
            ],
            ..agy::Quota::default()
        };
        agy::write_quota(&limits, &quota, now).unwrap();
        let mut c = Collector::new(Some(&dir.path().join("home")), Some(limits));
        let got = c.read(&[], now);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!((got[0].agent, got[0].window), (LimitAgent::Agy, Window::Weekly));
    }

    #[cfg(stalltop)]
    #[test]
    fn codex_logs_are_read_too() {
        use stalltop::providers::codex::day_dir;
        use stalltop::providers::local_day;
        let dir = TempDir::new("collect-codex");
        let home = dir.path().join("home");
        let now = Utc::now();
        let day = day_dir(&home.join(".codex/sessions"), local_day(now));
        std::fs::create_dir_all(&day).unwrap();
        let resets = (now + TimeDelta::hours(2)).timestamp();
        let line = format!(
            r#"{{"timestamp":"{}","type":"event_msg","payload":{{"type":"token_count","info":null,"rate_limits":{{"primary":{{"used_percent":12.0,"window_minutes":300,"resets_at":{resets}}},"secondary":null}}}}}}"#,
            now.to_rfc3339()
        );
        std::fs::write(day.join("rollout-a.jsonl"), format!("{line}\n")).unwrap();
        let mut c = Collector::new(Some(&home), None);
        let got = c.read(&[limited(Agent::Claude, "a", "weekly", None)], now);
        let codex: Vec<_> = got.iter().filter(|r| r.source == Source::Rollout).collect();
        assert_eq!(codex.len(), 1, "{got:?}");
        assert_eq!((codex[0].agent, codex[0].window), (LimitAgent::Codex, Window::FiveHour));
        assert_eq!(codex[0].used_pct, 12.0);
        assert!(
            got.iter().any(|r| r.source == Source::Session),
            "the sessions are read as well"
        );
    }

    #[test]
    fn a_panic_costs_one_update() {
        let dir = TempDir::new("collect-panic");
        let now = Utc::now();
        let sessions = [limited(Agent::Claude, "a", "5-hour", Some(now + TimeDelta::hours(1)))];
        let mut c = empty(&dir);
        c.panic_next = true;
        assert!(c.read_guarded(&sessions, now).is_empty(), "the panic is caught");
        assert_eq!(c.read_guarded(&sessions, now).len(), 1, "and the next call works");
    }
}
