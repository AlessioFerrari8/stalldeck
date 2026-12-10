//! Background polling of the agents' transcripts (through stalltop) and pane matching.

use crate::app::LogLevel;
use crate::link::{PaneKey, assign};
use chrono::Utc;
use stalltop::alerts::{Alert, Alerter};
use stalltop::model::{Session, Snapshot, Status};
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
    pub snapshot: Snapshot,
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
                        snapshot,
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
}
