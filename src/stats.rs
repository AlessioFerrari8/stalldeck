//! Background polling of the agents' transcripts (through stalltop) and pane matching.

use crate::app::LogLevel;
use crate::link::{PaneKey, assign};
use crate::model;
use chrono::Utc;
use stalltop::alerts::{Alert, Alerter};
use stalltop::model::{Session, Status};
use stalltop::notify::Notifier;
use stalltop::procfs::LinuxProcs;
use stalltop::providers::{Roots, collect, default_providers};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// One poll of the transcripts.
pub struct Update {
    pub snapshot: model::Snapshot,
    /// pane id -> index into `snapshot.sessions`.
    pub links: HashMap<u64, usize>,
    /// Alerts raised by this poll, in the order stalltop raised them.
    pub alerts: Vec<AlertMsg>,
}

/// An alert from stalltop, with the pane it is about.
#[derive(Debug, Clone, PartialEq)]
pub struct AlertMsg {
    /// The pane whose session raised it, when one could be found.
    pub pane: Option<u64>,
    pub level: LogLevel,
    pub title: String,
    pub body: String,
}

impl AlertMsg {
    pub fn new(alert: &Alert, mine: &[(u64, Session)]) -> AlertMsg {
        let (title, body) = alert.message();
        let level = match alert {
            Alert::NeedsYou { .. } => LogLevel::Warn,
            Alert::Limited { .. } => LogLevel::Bad,
            Alert::CanResume { .. } => LogLevel::Info,
        };
        AlertMsg {
            pane: pane_for(alert, mine),
            level,
            title,
            body,
        }
    }
}

/// The pane an alert is about. stalltop names only the project, so among the linked sessions
/// `mine` (pane id, session) of that project the one whose status matches the alert wins
/// (needs you for a needs-you alert, rate-limited for a limit), and otherwise the first.
pub fn pane_for(alert: &Alert, mine: &[(u64, Session)]) -> Option<u64> {
    let (project, fits): (&str, fn(&Status) -> bool) = match alert {
        Alert::NeedsYou { project, .. } => (project, |s| matches!(s, Status::NeedsYou { .. })),
        Alert::Limited { project, .. } => (project, |s| matches!(s, Status::RateLimited { .. })),
        Alert::CanResume { project } => (project, |s| !matches!(s, Status::RateLimited { .. })),
    };
    let same: Vec<&(u64, Session)> = mine.iter().filter(|(_, s)| s.project == project).collect();
    same.iter()
        .find(|(_, s)| fits(&s.status))
        .or(same.first())
        .map(|(id, _)| *id)
}

pub struct Stats {
    pub rx: Receiver<Update>,
    /// The panes to match; the UI thread keeps it current.
    pub panes: Arc<Mutex<Vec<PaneKey>>>,
}

pub struct Options {
    pub home: Option<PathBuf>,
    pub desktop: bool,
    pub bell: bool,
    pub interval: Duration,
}

/// Starts the polling thread. It ends when the receiver is dropped.
pub fn start(opts: Options, dirty: Arc<AtomicBool>) -> Stats {
    let (tx, rx) = channel();
    let panes: Arc<Mutex<Vec<PaneKey>>> = Arc::default();
    let shared = panes.clone();
    std::thread::Builder::new()
        .name("stats".into())
        .spawn(move || {
            let mut providers = default_providers(&Roots::resolve(opts.home.as_deref()));
            let procs = LinuxProcs;
            let mut alerter = Alerter::default();
            let notifier = Notifier {
                desktop: opts.desktop,
                bell: opts.bell,
            };
            loop {
                let now = Utc::now();
                let snapshot = collect(&mut providers, &procs, now);
                let keys = shared.lock().map(|k| k.clone()).unwrap_or_default();
                let links = assign(&keys, &snapshot.sessions, &procs);
                // Only the agents running in this deck can alert. Sorted by pane id, so an
                // alert that two panes could claim always goes to the same one.
                let mut mine: Vec<(u64, Session)> = links
                    .iter()
                    .map(|(&id, &i)| (id, snapshot.sessions[i].clone()))
                    .collect();
                mine.sort_by_key(|(id, _)| *id);
                let sessions: Vec<Session> = mine.iter().map(|(_, s)| s.clone()).collect();
                let mut alerts = Vec::new();
                for alert in alerter.update(&sessions, now) {
                    notifier.send(&alert);
                    alerts.push(AlertMsg::new(&alert, &mine));
                }
                if tx
                    .send(Update {
                        snapshot: model::Snapshot {
                            at: snapshot.at,
                            sessions: snapshot.sessions.iter().map(model::Session::from).collect(),
                        },
                        links,
                        alerts,
                    })
                    .is_err()
                {
                    return;
                }
                dirty.store(true, Ordering::Release);
                std::thread::sleep(opts.interval);
            }
        })
        .ok();
    Stats { rx, panes }
}

impl TryFrom<stalltop::model::Agent> for model::Agent {
    /// An agent stalldeck does not run (Antigravity).
    type Error = stalltop::model::Agent;

    fn try_from(a: stalltop::model::Agent) -> Result<model::Agent, Self::Error> {
        use stalltop::model::Agent as A;
        match a {
            A::Claude => Ok(model::Agent::Claude),
            A::Codex => Ok(model::Agent::Codex),
            A::Gemini => Ok(model::Agent::Gemini),
            other @ A::Antigravity => Err(other),
        }
    }
}

impl From<&Status> for model::Status {
    fn from(s: &Status) -> model::Status {
        match s {
            Status::NeedsYou { what, since } => model::Status::NeedsYou {
                what: what.clone(),
                since: *since,
            },
            Status::RateLimited { kind, reset_at } => model::Status::RateLimited {
                kind: kind.clone(),
                reset_at: *reset_at,
            },
            Status::Working { quiet_secs } => model::Status::Working {
                quiet_secs: *quiet_secs,
            },
            Status::Idle => model::Status::Idle,
            Status::Dead { since } => model::Status::Dead { since: *since },
        }
    }
}

impl From<&stalltop::model::EventKind> for model::EventKind {
    fn from(k: &stalltop::model::EventKind) -> model::EventKind {
        use stalltop::model::EventKind as K;
        match k {
            K::Prompt => model::EventKind::Prompt,
            K::Tool => model::EventKind::Tool,
            K::Reply => model::EventKind::Reply,
            K::Error => model::EventKind::Error,
        }
    }
}

impl From<&Session> for model::Session {
    fn from(s: &Session) -> model::Session {
        let t = &s.tokens;
        model::Session {
            key: s.key(),
            id: s.id.clone(),
            project: s.project.clone(),
            cwd: s.cwd.clone(),
            model: s.model.clone(),
            status: model::Status::from(&s.status),
            started_at: s.started_at,
            last_activity: s.last_activity,
            tokens: model::TokenUsage {
                input: t.input,
                output: t.output,
                cache_write_5m: t.cache_write_5m,
                cache_write_1h: t.cache_write_1h,
                cache_read: t.cache_read,
            },
            cost_usd: s.cost_usd,
            last_tool: s.last_tool.clone(),
            context_tokens: s.context_tokens,
            tool_counts: s.tool_counts.clone(),
            files_touched: s.files_touched.clone(),
            recent_events: s
                .recent_events
                .iter()
                .map(|e| model::Event {
                    at: e.at,
                    kind: model::EventKind::from(&e.kind),
                    text: e.text.clone(),
                })
                .collect(),
            tokens_per_minute: s.tokens_per_minute.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use stalltop::model::{Activity, Agent, into_session};
    use std::path::Path;

    fn session(id: &str, dir: &str, status: Status) -> Session {
        let now = Utc::now();
        into_session(
            Agent::Claude,
            id,
            Some(1),
            Path::new(dir),
            now,
            status,
            &Activity::default(),
            now,
        )
    }

    #[test]
    fn an_alert_goes_to_the_pane_whose_status_matches() {
        let waiting = Status::NeedsYou {
            what: "Bash: ls".into(),
            since: Utc::now(),
        };
        let mine = vec![
            (3, session("a", "/work/api", Status::Idle)),
            (5, session("b", "/work/api", waiting)),
            (7, session("c", "/work/web", Status::Idle)),
        ];
        let needs = Alert::NeedsYou {
            project: "api".into(),
            what: "Bash: ls".into(),
        };
        assert_eq!(pane_for(&needs, &mine), Some(5));
        let resume = Alert::CanResume { project: "web".into() };
        assert_eq!(pane_for(&resume, &mine), Some(7));
        let limited = Alert::Limited {
            project: "api".into(),
            kind: "5-hour".into(),
            reset_at: None,
        };
        assert_eq!(pane_for(&limited, &mine), Some(3), "no match: the first of the project");
        let unknown = Alert::NeedsYou {
            project: "docs".into(),
            what: String::new(),
        };
        assert_eq!(pane_for(&unknown, &mine), None);
        assert_eq!(AlertMsg::new(&needs, &mine).level, LogLevel::Warn);
    }

    #[test]
    fn stalltop_agents_convert_to_ours() {
        assert_eq!(model::Agent::try_from(Agent::Claude), Ok(model::Agent::Claude));
        assert_eq!(model::Agent::try_from(Agent::Codex), Ok(model::Agent::Codex));
        assert_eq!(model::Agent::try_from(Agent::Gemini), Ok(model::Agent::Gemini));
        assert_eq!(
            model::Agent::try_from(Agent::Antigravity),
            Err(Agent::Antigravity),
            "stalldeck does not run Antigravity"
        );
    }

    #[test]
    fn stalltop_sessions_convert_field_by_field() {
        use stalltop::model::{Event, EventKind, TokenUsage};
        let at = |s: &str| s.parse::<chrono::DateTime<Utc>>().unwrap();
        let theirs = Session {
            agent: Agent::Codex,
            id: "s1".into(),
            pid: Some(42),
            project: "api".into(),
            cwd: "/work/api".into(),
            title: Some("fix the login".into()),
            model: Some("gpt-5-codex".into()),
            status: Status::RateLimited {
                kind: "5-hour".into(),
                reset_at: Some(at("2026-09-26T13:00:00Z")),
            },
            started_at: at("2026-09-26T11:00:00Z"),
            last_activity: at("2026-09-26T12:00:00Z"),
            tokens: TokenUsage {
                input: 1,
                output: 2,
                cache_write_5m: 3,
                cache_write_1h: 4,
                cache_read: 5,
            },
            cost_usd: Some(1.25),
            last_tool: Some("Bash: ls".into()),
            context_tokens: 9_000,
            tool_counts: [("Bash".to_string(), 3)].into(),
            files_touched: [PathBuf::from("/work/api/src/main.rs")].into(),
            recent_events: vec![
                Event {
                    at: at("2026-09-26T11:59:00Z"),
                    kind: EventKind::Tool,
                    text: "ls".into(),
                },
                Event {
                    at: at("2026-09-26T11:59:30Z"),
                    kind: EventKind::Error,
                    text: "boom".into(),
                },
            ],
            tokens_per_minute: vec![0, 7, 3],
        };
        let ours = model::Session::from(&theirs);
        assert_eq!(
            ours,
            model::Session {
                key: "codex:s1".into(),
                id: "s1".into(),
                project: "api".into(),
                cwd: "/work/api".into(),
                model: Some("gpt-5-codex".into()),
                status: model::Status::RateLimited {
                    kind: "5-hour".into(),
                    reset_at: Some(at("2026-09-26T13:00:00Z")),
                },
                started_at: at("2026-09-26T11:00:00Z"),
                last_activity: at("2026-09-26T12:00:00Z"),
                tokens: model::TokenUsage {
                    input: 1,
                    output: 2,
                    cache_write_5m: 3,
                    cache_write_1h: 4,
                    cache_read: 5,
                },
                cost_usd: Some(1.25),
                last_tool: Some("Bash: ls".into()),
                context_tokens: 9_000,
                tool_counts: [("Bash".to_string(), 3)].into(),
                files_touched: [PathBuf::from("/work/api/src/main.rs")].into(),
                recent_events: vec![
                    model::Event {
                        at: at("2026-09-26T11:59:00Z"),
                        kind: model::EventKind::Tool,
                        text: "ls".into(),
                    },
                    model::Event {
                        at: at("2026-09-26T11:59:30Z"),
                        kind: model::EventKind::Error,
                        text: "boom".into(),
                    },
                ],
                tokens_per_minute: vec![0, 7, 3],
            }
        );
        // An agent stalldeck does not run keeps its key.
        let other = Session {
            agent: Agent::Antigravity,
            ..theirs.clone()
        };
        let ours = model::Session::from(&other);
        assert_eq!(ours.key, "agy:s1");
        // Every status and event kind maps to the one of the same name.
        let since = at("2026-09-26T11:00:00Z");
        let pairs = [
            (
                Status::NeedsYou {
                    what: "q".into(),
                    since,
                },
                model::Status::NeedsYou {
                    what: "q".into(),
                    since,
                },
            ),
            (
                Status::Working { quiet_secs: 9 },
                model::Status::Working { quiet_secs: 9 },
            ),
            (Status::Idle, model::Status::Idle),
            (Status::Dead { since }, model::Status::Dead { since }),
        ];
        for (a, b) in pairs {
            assert_eq!(model::Status::from(&a), b);
        }
        for (a, b) in [
            (EventKind::Prompt, model::EventKind::Prompt),
            (EventKind::Tool, model::EventKind::Tool),
            (EventKind::Reply, model::EventKind::Reply),
            (EventKind::Error, model::EventKind::Error),
        ] {
            assert_eq!(model::EventKind::from(&a), b);
        }
    }
}
