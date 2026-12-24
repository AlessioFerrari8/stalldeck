//! Background polling of the agents' transcripts and pane matching, through a
//! [`StatsSource`]: stalltop's where it is built and can see processes, else [`NullStats`].

use crate::hub::LogLevel;
use crate::limits::Reading;
use crate::limits::collect::Collector;
use crate::model;
use crate::wake::Wake;
use chrono::{DateTime, Utc};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

#[cfg(stalltop)]
pub use from_stalltop::{StalltopStats, pane_for};

/// What a stats source needs to know about a pane to tie it to its session.
#[derive(Debug, Clone)]
pub struct PaneInfo {
    pub id: u64,
    pub agent: Option<model::Agent>,
    pub pid: Option<u32>,
    pub cwd: PathBuf,
    pub spawned_at: DateTime<Utc>,
    /// Its program says itself when it needs somebody, so that no file is to be believed on that.
    pub reports: bool,
}

/// One poll of the transcripts.
pub struct Update {
    pub snapshot: model::Snapshot,
    /// pane id -> index into `snapshot.sessions`.
    pub links: HashMap<u64, usize>,
    /// Alerts raised by this poll, in the order the source raised them.
    pub alerts: Vec<AlertMsg>,
    /// What the agents report about their limits, read right after the poll (spec §6.5.8).
    pub limits: Vec<Reading>,
}

impl Update {
    /// The session that pane `pane` is linked to.
    pub fn session(&self, pane: u64) -> Option<&model::Session> {
        self.links.get(&pane).and_then(|&i| self.snapshot.sessions.get(i))
    }
}

/// Directories worth offering for a new pane: those of the open `panes`, each given with its id, its
/// folder and when it started, and of every session of the last poll, the most recently active first,
/// each once. A pane counts from its session's last activity, or from its start before it has one.
/// Some may be gone by now: `hub::existing_dirs` picks the ones to show.
pub fn recent_dirs<'a>(
    panes: impl Iterator<Item = (u64, &'a Path, DateTime<Utc>)>,
    update: Option<&Update>,
) -> Vec<PathBuf> {
    let mut seen: Vec<(PathBuf, DateTime<Utc>)> = Vec::new();
    let mut note = |dir: &Path, at: DateTime<Utc>| match seen.iter_mut().find(|(d, _)| d == dir) {
        Some(e) => e.1 = e.1.max(at),
        None => seen.push((dir.to_path_buf(), at)),
    };
    for (id, cwd, spawned_at) in panes {
        let session = update.and_then(|u| u.session(id));
        note(cwd, session.map_or(spawned_at, |s| s.last_activity));
    }
    for s in update.into_iter().flat_map(|u| &u.snapshot.sessions) {
        note(&s.cwd, s.last_activity);
    }
    // Stable: equal times keep the order above, panes first.
    seen.sort_by_key(|e| std::cmp::Reverse(e.1));
    seen.into_iter().map(|(d, _)| d).collect()
}

/// An alert from the stats source, with the pane it is about.
#[derive(Debug, Clone, PartialEq)]
pub struct AlertMsg {
    /// The pane whose session raised it, when one could be found.
    pub pane: Option<u64>,
    pub level: LogLevel,
    /// Whom it is about, as far as the source knows: the project. The Hub names the pane instead when there
    /// is one.
    pub subject: String,
    /// What happened, to go after the subject: `needs you`.
    pub event: &'static str,
    pub body: String,
}

/// Where the sessions come from. The stats thread calls `collect` once per interval.
pub trait StatsSource: Send {
    /// One poll: the sessions found, the panes linked to them, the alerts raised.
    fn collect(&mut self, panes: &[PaneInfo]) -> Update;
    /// Whether this source can tie a pane to its session at all. When it cannot, no pane
    /// ever has session data and the sidebar says so.
    fn has_process_data(&self) -> bool;
}

/// The source of a system without stalltop or without a process table: no sessions, so no
/// links and no alerts. Panes still show what they know themselves.
pub struct NullStats;

impl StatsSource for NullStats {
    fn collect(&mut self, _panes: &[PaneInfo]) -> Update {
        Update {
            snapshot: model::Snapshot {
                at: Utc::now(),
                sessions: Vec::new(),
            },
            links: HashMap::new(),
            alerts: Vec::new(),
            limits: Vec::new(),
        }
    }

    fn has_process_data(&self) -> bool {
        false
    }
}

pub struct Stats {
    pub rx: Receiver<Update>,
    /// The panes to match; the UI thread keeps it current.
    pub panes: Arc<Mutex<Vec<PaneInfo>>>,
    /// What the source answered to [`StatsSource::has_process_data`].
    pub process_data: bool,
    /// What sends the updates; `None` where somebody else does.
    pub polling: Option<Polling>,
}

/// The polling thread. Dropping this ends it, also in the middle of an interval, and does not wait
/// for it.
pub struct Polling {
    /// Nothing is ever sent: the thread waits for its interval on the other end, which hears at
    /// once when this one is gone.
    stop: Sender<()>,
    thread: JoinHandle<()>,
}

impl Polling {
    /// Ends the thread. The handle is for who wants to wait for it: a poll under way is finished
    /// first.
    pub fn end(self) -> JoinHandle<()> {
        drop(self.stop);
        self.thread
    }
}

pub struct Options {
    pub home: Option<PathBuf>,
    pub desktop: bool,
    pub interval: Duration,
    /// Where the Claude tap writes its files; None: no tap to read.
    pub limits_dir: Option<PathBuf>,
}

/// Raises a desktop notification, where this build can. It returns at once, and without a desktop nothing
/// happens.
pub fn notify_desktop(title: &str, body: &str) {
    #[cfg(stalltop)]
    stalltop::notify::desktop(title, body);
    #[cfg(not(stalltop))]
    let _ = (title, body);
}

/// The source this build has: stalltop's where it is built, else [`NullStats`].
#[cfg(stalltop)]
pub fn default_source(opts: &Options) -> Box<dyn StatsSource> {
    Box::new(StalltopStats::new(opts))
}

/// The source this build has: stalltop's where it is built, else [`NullStats`].
#[cfg(not(stalltop))]
pub fn default_source(_opts: &Options) -> Box<dyn StatsSource> {
    Box::new(NullStats)
}

/// Starts the polling thread on [`default_source`]; see [`start_with`].
pub fn start(opts: Options, wake: Arc<Wake>) -> Stats {
    start_with(default_source(&opts), opts, wake)
}

/// Starts the polling thread on `source`, one poll every `opts.interval`, each followed by the
/// limits collector on the same thread (`opts.home`, `opts.limits_dir`) and by raising `wake`. It
/// ends when the [`Stats`] are dropped.
pub fn start_with(mut source: Box<dyn StatsSource>, opts: Options, wake: Arc<Wake>) -> Stats {
    let (tx, rx) = channel();
    let (stop, stopped) = channel();
    let panes: Arc<Mutex<Vec<PaneInfo>>> = Arc::default();
    let shared = panes.clone();
    let process_data = source.has_process_data();
    let mut collector = Collector::new(opts.home.as_deref(), opts.limits_dir);
    let interval = opts.interval;
    let thread = std::thread::Builder::new().name("stats".into()).spawn(move || {
        loop {
            let keys = shared.lock().map(|k| k.clone()).unwrap_or_default();
            let mut update = source.collect(&keys);
            // A panic in the collector is caught there and costs only these readings.
            update.limits = collector.read_guarded(&update.snapshot.sessions, Utc::now());
            if tx.send(update).is_err() {
                return;
            }
            wake.raise();
            if stopped.recv_timeout(interval) != Err(RecvTimeoutError::Timeout) {
                return;
            }
        }
    });
    Stats {
        rx,
        panes,
        process_data,
        polling: thread.ok().map(|thread| Polling { stop, thread }),
    }
}

/// stalltop's side: the source that reads the agents' transcripts, and the conversions of
/// its values into stalldeck's model. The only place, with `link.rs`, that names stalltop.
#[cfg(stalltop)]
mod from_stalltop {
    use super::{AlertMsg, Options, PaneInfo, StatsSource, Update};
    use crate::hub::LogLevel;
    use crate::link::assign;
    use crate::{model, platform};
    use chrono::Utc;
    use stalltop::alerts::{Alert, Alerter};
    use stalltop::model::{Session, Status};
    use stalltop::notify::Notifier;
    use stalltop::procfs::LinuxProcs;
    use stalltop::providers::antigravity::AntigravityProvider;
    use stalltop::providers::claude::ClaudeProvider;
    use stalltop::providers::codex::CodexProvider;
    use stalltop::providers::gemini::GeminiProvider;
    use stalltop::providers::{Provider, Roots};
    use stalltop::sort::{SortMode, sort_sessions};

    /// Reads the transcripts with stalltop's providers, links panes through the process
    /// table, and raises stalltop's alerts for the sessions linked to a pane.
    pub struct StalltopStats {
        /// stalltop's `default_providers`, built here as `Send` ones so that the source can
        /// move to the stats thread (stalltop's own list is of plain `dyn Provider`).
        providers: Vec<Box<dyn Provider + Send>>,
        procs: LinuxProcs,
        alerter: Alerter,
        notifier: Notifier,
    }

    impl StalltopStats {
        pub fn new(opts: &Options) -> StalltopStats {
            let roots = Roots::resolve(opts.home.as_deref());
            StalltopStats {
                providers: vec![
                    Box::new(ClaudeProvider::new(roots.claude.clone())),
                    Box::new(GeminiProvider::new(roots.gemini.clone())),
                    Box::new(CodexProvider::new(roots.codex.clone())),
                    Box::new(AntigravityProvider::new(roots.antigravity.clone())),
                ],
                procs: LinuxProcs,
                alerter: Alerter::default(),
                notifier: Notifier {
                    desktop: opts.desktop,
                    // The bell is a client's: the Hub says when one is due.
                    bell: false,
                },
            }
        }
    }

    impl StatsSource for StalltopStats {
        fn collect(&mut self, panes: &[PaneInfo]) -> Update {
            let now = Utc::now();
            // What stalltop's `providers::collect` does, minus the totals nobody here reads.
            let mut sessions = Vec::new();
            for p in &mut self.providers {
                sessions.extend(p.poll(now, &self.procs).sessions);
            }
            sort_sessions(&mut sessions, SortMode::Status);
            let links = assign(panes, &sessions, &self.procs);
            // Only the agents running in this deck can alert. Sorted by pane id, so an alert
            // that two panes could claim always goes to the same one.
            let mut mine: Vec<(u64, Session)> = links.iter().map(|(&id, &i)| (id, sessions[i].clone())).collect();
            mine.sort_by_key(|(id, _)| *id);
            let linked: Vec<Session> = mine.iter().map(|(_, s)| s.clone()).collect();
            let mut alerts = Vec::new();
            for alert in self.alerter.update(&linked, now) {
                if said_by_the_pane(&alert, &mine, panes) {
                    continue;
                }
                self.notifier.send(&alert);
                alerts.push(AlertMsg::new(&alert, &mine));
            }
            Update {
                snapshot: model::Snapshot {
                    at: now,
                    sessions: sessions.iter().map(model::Session::from).collect(),
                },
                links,
                alerts,
                limits: Vec::new(),
            }
        }

        fn has_process_data(&self) -> bool {
            platform::has_process_table()
        }
    }

    impl AlertMsg {
        pub fn new(alert: &Alert, mine: &[(u64, Session)]) -> AlertMsg {
            let (_, body) = alert.message();
            let level = match alert {
                Alert::NeedsYou { .. } => LogLevel::Warn,
                Alert::Limited { .. } => LogLevel::Bad,
                Alert::CanResume { .. } => LogLevel::Info,
            };
            AlertMsg {
                pane: pane_for(alert, mine),
                level,
                subject: alert.project().to_string(),
                event: alert.event(),
                body,
            }
        }
    }

    /// Whether `alert` is one that the program of its pane raises itself: it says when it needs somebody, and
    /// what its files seem to say of that is a guess.
    pub fn said_by_the_pane(alert: &Alert, mine: &[(u64, Session)], panes: &[PaneInfo]) -> bool {
        let pane = pane_for(alert, mine);
        matches!(alert, Alert::NeedsYou { .. }) && panes.iter().any(|p| Some(p.id) == pane && p.reports)
    }

    /// The pane an alert is about: the one the linked sessions `mine` (pane id, session) tie to its session.
    pub fn pane_for(alert: &Alert, mine: &[(u64, Session)]) -> Option<u64> {
        let of_it = mine.iter().find(|(_, s)| s.key() == alert.session());
        of_it.map(|(id, _)| *id)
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
                by_silence: s.by_silence,
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::model;
        use stalltop::model::{Activity, Agent, into_session};
        use std::path::Path;
        use std::path::PathBuf;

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
        fn an_alert_goes_to_the_pane_of_the_session_that_raised_it() {
            let waiting = |what: &str| Status::NeedsYou {
                what: what.into(),
                since: Utc::now(),
            };
            // Two agents in one project, both waiting; the second one asked last.
            let mine = vec![
                (3, session("a", "/work/api", waiting("Bash: ls"))),
                (5, session("b", "/work/api", waiting("Bash: npm test"))),
            ];
            let needs = Alert::NeedsYou {
                session: "claude:b".into(),
                project: "api".into(),
                what: "Bash: npm test".into(),
            };
            assert_eq!(pane_for(&needs, &mine), Some(5));
            let message = AlertMsg::new(&needs, &mine);
            assert_eq!((message.pane, message.level), (Some(5), LogLevel::Warn));
            assert_eq!((message.subject.as_str(), message.event), ("api", "needs you"));
            let gone = Alert::CanResume {
                session: "claude:c".into(),
                project: "api".into(),
            };
            assert_eq!(pane_for(&gone, &mine), None, "no other pane is taken for it");
        }

        #[test]
        fn a_pane_that_says_when_it_needs_somebody_is_not_guessed_about() {
            let waiting = Status::NeedsYou {
                what: "Bash: ls".into(),
                since: Utc::now(),
            };
            let mine = vec![(3, session("a", "/work/api", waiting))];
            let needs = Alert::NeedsYou {
                session: "claude:a".into(),
                project: "api".into(),
                what: "Bash: ls".into(),
            };
            let limited = Alert::Limited {
                session: "claude:a".into(),
                project: "api".into(),
                kind: "5-hour".into(),
                reset_at: None,
            };
            let pane = |id, reports| PaneInfo {
                id,
                agent: Some(crate::model::Agent::Claude),
                pid: Some(1),
                cwd: "/work/api".into(),
                spawned_at: Utc::now(),
                reports,
            };
            assert!(said_by_the_pane(&needs, &mine, &[pane(3, true)]));
            assert!(!said_by_the_pane(&needs, &mine, &[pane(3, false), pane(4, true)]));
            assert!(
                !said_by_the_pane(&limited, &mine, &[pane(3, true)]),
                "a limit it does not say"
            );
        }

        #[test]
        fn the_stalltop_source_polls_every_provider() {
            let opts = Options {
                home: Some(PathBuf::from("/nonexistent")),
                desktop: false,
                interval: std::time::Duration::from_secs(3600),
                limits_dir: None,
            };
            let mut source = StalltopStats::new(&opts);
            let roots = Roots::resolve(opts.home.as_deref());
            let theirs = stalltop::providers::default_providers(&roots).len();
            assert_eq!(source.providers.len(), theirs, "the same list as stalltop's");
            assert_eq!(source.has_process_data(), platform::has_process_table());
            let update = source.collect(&[]);
            assert!(update.snapshot.sessions.is_empty() && update.links.is_empty());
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
                by_silence: true,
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
                    by_silence: true,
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_source_has_process_data_only_with_stalltop() {
        let opts = Options {
            home: Some(PathBuf::from("/nonexistent")),
            desktop: false,
            interval: Duration::from_secs(3600),
            limits_dir: None,
        };
        let expected = cfg!(stalltop) && crate::platform::has_process_table();
        assert_eq!(default_source(&opts).has_process_data(), expected);
    }

    #[test]
    fn the_update_carries_the_limits() {
        use crate::limits::Window;
        use crate::limits::tap::{parse_payload, write_state};
        use crate::platform::testing::TempDir;
        let dir = TempDir::new("stats-limits");
        let now = Utc::now();
        let resets = (now + chrono::TimeDelta::hours(1)).timestamp();
        let payload = format!(
            r#"{{"session_id":"s1","rate_limits":{{"five_hour":{{"used_percentage":62,"resets_at":{resets}}}}}}}"#
        );
        let limits = dir.path().join("limits");
        crate::runtime::ensure_dir(&limits).unwrap();
        write_state(&limits, &parse_payload(payload.as_bytes()).unwrap(), now).unwrap();
        let opts = Options {
            home: Some(dir.path().join("home")),
            desktop: false,
            interval: Duration::from_secs(3600),
            limits_dir: Some(limits),
        };
        let stats = start_with(Box::new(NullStats), opts, Arc::default());
        let update = stats.rx.recv_timeout(Duration::from_secs(10)).expect("a first update");
        assert_eq!(update.limits.len(), 1, "{:?}", update.limits);
        assert_eq!(update.limits[0].agent, crate::limits::LimitAgent::Claude);
        assert_eq!(update.limits[0].window, Window::FiveHour);
        assert_eq!(update.limits[0].used_pct, 62.0);
    }

    #[test]
    fn dropping_the_stats_ends_the_thread_at_once() {
        /// Finds nothing, and says when the thread lets go of it.
        struct Watched(std::sync::mpsc::Sender<()>);
        impl StatsSource for Watched {
            fn collect(&mut self, panes: &[PaneInfo]) -> Update {
                NullStats.collect(panes)
            }
            fn has_process_data(&self) -> bool {
                false
            }
        }
        impl Drop for Watched {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let (tell, ended) = channel();
        let opts = Options {
            home: Some(PathBuf::from("/nonexistent")),
            desktop: false,
            interval: Duration::from_secs(3600),
            limits_dir: None,
        };
        let stats = start_with(Box::new(Watched(tell)), opts, Arc::default());
        stats.rx.recv_timeout(Duration::from_secs(10)).expect("a first update");
        assert!(ended.try_recv().is_err(), "it goes on polling");
        drop(stats);
        ended.recv_timeout(Duration::from_secs(10)).expect("the thread ends");
    }

    #[test]
    fn null_stats_returns_empty_views() {
        let mut null = NullStats;
        let panes = [PaneInfo {
            id: 1,
            agent: Some(model::Agent::Claude),
            pid: Some(42),
            cwd: "/work/api".into(),
            spawned_at: Utc::now(),
            reports: false,
        }];
        let update = null.collect(&panes);
        assert!(update.snapshot.sessions.is_empty());
        assert!(update.links.is_empty(), "nothing to link a pane to");
        assert!(update.alerts.is_empty());
        assert!(!null.has_process_data());
    }
}
