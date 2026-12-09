//! Background polling of the agents' transcripts (through stalltop) and pane matching.

use crate::link::{PaneKey, assign};
use chrono::Utc;
use stalltop::alerts::Alerter;
use stalltop::model::{Session, Snapshot};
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
    /// (title, body) of alerts raised by this poll, for the footer.
    pub alerts: Vec<(String, String)>,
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
                // Only the agents running in this deck can alert.
                let mine: Vec<Session> = links.values().map(|&i| snapshot.sessions[i].clone()).collect();
                let mut alerts = Vec::new();
                for alert in alerter.update(&mine, now) {
                    notifier.send(&alert);
                    alerts.push(alert.message());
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
