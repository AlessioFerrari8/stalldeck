//! The daemon: the process that owns the panes and serves the clients that attach to it (spec §4).
//!
//! [`Daemon`] is all of it but the process around it, so that a test can run many of them in one
//! process: everything it needs comes in through [`Config`].
//!
//! **Threads.**
//!
//! | Thread | Does | Waits on | Woken by |
//! |---|---|---|---|
//! | `accept` | takes connections and checks whose they are | `accept` | a connection; at the end the daemon connects to itself |
//! | `client-N`, one per connection | the handshake, then carries out what the client sends | a read | bytes; its connection being interrupted |
//! | `client-N-out`, one per client | writes the client's queue, then the pictures of the panes it shows ([`sender`]) | its [`outbox`], or the time when a pane may be looked at again | something queued; a change of a pane it shows, unless it waits for that time; the outbox being closed |
//! | `reaper` | ends the connections that were silent too long or have too much waiting, and at the end all that are left | the next time that is up, if any | a new connection, one to end or one that ended; the end |
//! | `keeper` | takes the polls, scans the screens, works out the limits, notices a title, an exit, an exit code | the [`Wake`] of the panes, or the time when a scan or an exit code is due | a pane that comes or goes, its output or exit, a poll; the end |
//! | `stats` ([`crate::stats`]) | polls the transcripts | its interval | the interval; the end |
//!
//! Each pane has threads of its own besides (see [`crate::pty`]). When nothing happens none of them
//! wakes up but `stats`.
//!
//! **Locks**, in the order they are taken:
//!
//! 1. the [`Hub`], then the [`Audience`], both only ever by [`Shared::with_hub`], which tells the
//!    clients what has changed before it lets go of them;
//! 2. a client's [`view`](client::Client::view), which its reader and its sender share;
//! 3. a pane's emulator ([`crate::screen`]);
//! 4. those that are held for a few lines: what the screen publishes and who wants a turn with it, a
//!    pane's sizes, its watchers and after them a client's outbox, the Reaper's and a [`Wake`]'s.
//!
//! The Hub's lock is what everybody waits for, so nobody who has it waits for one that can be held
//! for long. Those are the second and the third: a program that floods its screen has the emulator
//! taken nearly all the time, and a client's view is held while a screen is copied and compared. Who
//! needs them takes from the Hub what it has to know (the pane's [`Screen`](crate::screen::Screen)
//! is a handle that can be cloned), lets go of it, and then waits. A sender does not wait for an
//! emulator either, since it has other panes to draw; only a resize does, on the thread of the client
//! that asked for it.
//!
//! No thread writes to a client, starts or ends a program or touches a file while it holds any of
//! them. Every lock is recovered after a panic but an emulator's, which is given up with its pane.
//!
//! **The end** begins with [`Shared::begin_end`] on any thread, and is carried out by the one that
//! is in [`Daemon::wait`]. That one starts a thread which waits for `stats`, so that all can be
//! waited for with one limit, and then one for each pane that is left, to end its program.

mod audience;
mod client;
mod conn;
mod keeper;
mod outbox;
mod reaper;
mod report;
mod requests;
mod sender;
mod threads;
pub mod view;

#[cfg(test)]
mod tests;

pub use report::{Report, Why};

use crate::hub::{Hub, lock_hub};
use crate::proto::{DaemonMsg, DaemonOpts};
use crate::transport::{Conn, Listener};
use crate::wake::{Wake, lock};
use anyhow::{Context, Result};
use audience::Audience;
use reaper::Reaper;
use std::io;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use threads::Threads;

/// All a daemon is made of.
pub struct Config {
    /// Where it listens. Nothing may be there; it is removed when the daemon ends.
    pub socket: PathBuf,
    /// With its history, tap, layouts and stats already set.
    pub hub: Hub,
    /// What each client is told it was started with.
    pub opts: DaemonOpts,
    pub deadlines: Deadlines,
    /// Where what belongs in a log goes. The daemon never waits for who reads it.
    pub reports: Sender<Report>,
}

/// How long the daemon waits for others.
#[derive(Debug, Clone, Copy)]
pub struct Deadlines {
    /// For a connection to say who it is.
    pub hello: Duration,
    /// At the end, for the clients to take what is still queued for them.
    pub bye: Duration,
    /// At the end, for the threads, before they are left behind. Longer than `bye`.
    pub threads: Duration,
}

impl Default for Deadlines {
    fn default() -> Deadlines {
        Deadlines {
            hello: Duration::from_secs(5),
            bye: Duration::from_millis(300),
            threads: Duration::from_secs(1),
        }
    }
}

/// A daemon that is serving. Dropping it does not end it: that is [`Daemon::shutdown`].
pub struct Daemon {
    shared: Arc<Shared>,
    /// Whether everything has ended. Held while that is seen to, so that others wait for it.
    over: Mutex<bool>,
}

impl Daemon {
    /// Listens at the socket and serves whoever connects, on threads of its own.
    pub fn start(config: Config) -> Result<Daemon> {
        let listener = Listener::bind(&config.socket)?;
        let mut hub = config.hub;
        let shared = Arc::new(Shared {
            audience: Mutex::new(Audience::new(&mut hub)),
            wake: hub.wake().clone(),
            hub: Mutex::new(hub),
            end: Wake::default(),
            reaper: Arc::new(Reaper::new(config.reports.clone())),
            threads: Arc::default(),
            opts: config.opts,
            deadlines: config.deadlines,
            socket: config.socket,
            reports: config.reports,
            #[cfg(test)]
            rounds: Wake::default(),
            #[cfg(test)]
            hooks: tests::Hooks::default(),
        });
        let daemon = Daemon {
            shared,
            over: Mutex::new(false),
        };
        if let Err(e) = daemon.start_threads(listener) {
            daemon.shutdown();
            // The accept thread would have, and is the last one to be started.
            let _ = std::fs::remove_file(&daemon.shared.socket);
            return Err(e).context("cannot start the daemon's threads");
        }
        Ok(daemon)
    }

    fn start_threads(&self, listener: Listener) -> io::Result<()> {
        let start = |name: &str, work: fn(&Arc<Shared>)| {
            let shared = self.shared.clone();
            self.shared.threads.spawn(name.into(), move || work(&shared))
        };
        start("reaper", |shared| shared.reaper.run())?;
        start("keeper", |shared| shared.keep())?;
        let shared = self.shared.clone();
        let accept = move || shared.accept(listener);
        self.shared.threads.spawn("accept".into(), accept)
    }

    /// Ends the daemon: the clients are told, the threads joined, the programs in the panes ended.
    /// Returns when that is done, whoever began it.
    pub fn shutdown(&self) {
        self.shared.begin_end("the daemon was stopped");
        self.wait();
    }

    /// Waits until the daemon has ended, which [`Daemon::shutdown`] or a client's request begins.
    pub fn wait(&self) {
        self.shared.end.wait(0, None);
        let mut over = lock(&self.over);
        if !*over {
            self.shared.finish();
            *over = true;
        }
    }
}

/// What the threads of a daemon share.
struct Shared {
    hub: Mutex<Hub>,
    audience: Mutex<Audience>,
    /// Raised by the panes and by the stats.
    wake: Arc<Wake>,
    /// Raised once, with the Hub locked, when the end begins.
    end: Wake,
    reaper: Arc<Reaper>,
    threads: Arc<Threads>,
    opts: DaemonOpts,
    deadlines: Deadlines,
    socket: PathBuf,
    reports: Sender<Report>,
    /// Raised by each round of the keeper.
    #[cfg(test)]
    rounds: Wake,
    #[cfg(test)]
    hooks: tests::Hooks,
}

impl Shared {
    /// Runs `step` with the Hub locked, and tells every client what it changed before another thread
    /// gets to change more: so all of them hear of everything in the order it happened. The only
    /// way to the Hub.
    ///
    /// A pane that comes out of `step` is dropped by the caller, when the lock is gone.
    fn with_hub<T>(&self, step: impl FnOnce(&mut Hub, &mut Audience) -> T) -> T {
        let mut hub = lock_hub(&self.hub);
        let mut audience = lock(&self.audience);
        for _ in 0..std::mem::take(&mut hub.recoveries) {
            self.report(Report::LockRecovered);
        }
        let out = step(&mut hub, &mut audience);
        audience.tell(&mut hub);
        out
    }

    fn report(&self, report: Report) {
        // With nobody listening any more there is nobody to tell.
        let _ = self.reports.send(report);
    }

    /// Whether the end has begun. With the Hub locked the answer stays true to it.
    fn is_ending(&self) -> bool {
        self.end.count() > 0
    }

    /// Begins the end, unless it has begun: no client is taken any more, those there are get `Bye`
    /// with `reason` as their last message, and every thread is woken to find out. Returns at once.
    fn begin_end(&self, reason: &str) {
        let first = self.with_hub(|_, audience| {
            let first = !self.is_ending();
            if first {
                audience.send(&Arc::new(DaemonMsg::Bye { reason: reason.into() }));
                self.end.raise();
            }
            first
        });
        if !first {
            return;
        }
        self.wake.raise();
        self.reaper.end(Instant::now() + self.deadlines.bye);
        // Nothing else ends a blocked `accept`. If it fails there is no socket any more, and the
        // thread is one of those left behind.
        let _ = Conn::connect(&self.socket);
    }

    /// Waits for what `begin_end` began, then ends the programs. A request that was being carried out
    /// may still have opened a pane, so they go after the threads.
    fn finish(&self) {
        let stats = self.with_hub(|hub, _| hub.end_stats());
        if let Some(stats) = stats {
            // A handle has no wait with a limit, so one more thread waits for it.
            let _ = self.threads.spawn("stats-end".into(), move || {
                let _ = stats.join();
            });
        }
        let left = self.threads.join(self.deadlines.threads);
        if left > 0 {
            self.report(Report::ThreadsLeft(left));
        }
        let panes = self.with_hub(|hub, _| std::mem::take(&mut hub.panes));
        // Ending a program can take a moment, so they are ended side by side.
        thread::scope(|scope| {
            for pane in panes {
                // Without a thread to be had the pane is dropped here.
                let _ = thread::Builder::new().spawn_scoped(scope, move || drop(pane));
            }
        });
    }
}
