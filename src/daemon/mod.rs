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
//! | `client-N-out`, one per client | writes the client's queue, then the pictures of the panes it shows ([`sender`]) | its [`outbox`], or the time when a pane may be looked at again | something queued; a change of a pane it shows, unless that pane was put off until then; the outbox being closed |
//! | `reaper` | ends the connections that were silent too long or have too much waiting, and at the end all that are left; has the daemon end when nobody has come in the time for the first client | the next time that is up, if any | a new connection, one to end or one that ended; the end |
//! | `keeper` | takes the polls, scans the screens, works out the limits, notices a title, an exit | the [`Wake`] of the panes, or the time when a scan is due | a pane that comes or goes, its output or exit, a poll; the end |
//! | `stats` ([`crate::stats`]) | polls the transcripts | its interval | the interval; the end |
//! | `files`, only while there is something to write | keeps the deck and the list of its programs on disk ([`crate::kept`]) | the disk | |
//! | `endings` ([`crate::program`]), only while a program is ending | kills what does not end by itself, and reaps it | the time to look again | another program that is to end |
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
//!    pane's sizes, its watchers and after them a client's outbox, what is known of its program, the
//!    Reaper's and a [`Wake`]'s.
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
//! them, but for the signal itself, which is sent with the lock of that program held and nothing else.
//! Every lock is recovered after a panic but an emulator's, which is given up with its pane.
//!
//! **The end** begins with [`Shared::begin_end`] on any thread, or by itself when a client leaves a
//! daemon without panes or none has come in time ([`Shared::leave_if_empty`]), and is carried out by the
//! thread that is in [`Daemon::wait`], once, whoever else waits for it ([`Shared::finish`]). The programs
//! are all hung up first, so that the time they have to clean up runs once for all of them, and while the
//! threads are waited for. Nothing is waited for without a limit: with [`Deadlines::default`] the end
//! takes four seconds at the very most, and a moment when every program minds a hang-up.
//!
//! **The process** around it is in [`process`]: the lock that makes it the only one, what it is
//! started with, the signals that end it, and its [`log`].

mod audience;
mod client;
mod conn;
mod keeper;
pub mod log;
mod outbox;
pub mod process;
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
use crate::kept::{Files, Kept};
use crate::platform::{self, SocketId};
use crate::program::GRACE;
use crate::proto::{DaemonMsg, DaemonOpts};
use crate::transport::{Conn, Listener};
use crate::wake::{Wake, lock};
use anyhow::{Context, Result};
use audience::Audience;
use reaper::Reaper;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use threads::Threads;

/// How long the programs are waited for at the end, after the time they have to clean up: what is killed is
/// gone in a moment, but for one that hangs in the system.
const KILLED_WITHIN: Duration = Duration::from_millis(500);
/// How long the last state of the panes may take to be written: a disk that does not answer holds up no exit.
const KEPT_WITHIN: Duration = Duration::from_millis(500);

/// All a daemon is made of.
pub struct Config {
    /// Where it listens. Nothing may be there; what it makes there is removed when the daemon ends.
    pub socket: PathBuf,
    /// With its history, tap, folders and stats already set.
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
    /// For the client that started it to attach. Before that is over it does not end for want of one.
    pub first_client: Duration,
}

impl Default for Deadlines {
    fn default() -> Deadlines {
        Deadlines {
            hello: Duration::from_secs(5),
            bye: Duration::from_millis(300),
            threads: Duration::from_secs(1),
            first_client: Duration::from_secs(10),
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
        let bound = platform::socket_id(&config.socket);
        let started = Instant::now();
        let first_client = started + config.deadlines.first_client;
        let mut hub = config.hub;
        let files = Files::new(hub.layouts_dir.clone(), hub.state_dir.clone());
        let shared = Arc::new(Shared {
            audience: Mutex::new(Audience::new(&mut hub)),
            wake: hub.wake().clone(),
            hub: Mutex::new(hub),
            end: Wake::default(),
            reaper: Arc::new(Reaper::new(first_client, config.reports.clone())),
            threads: Arc::default(),
            files: Arc::new(files),
            opts: config.opts,
            started,
            deadlines: config.deadlines,
            socket: config.socket,
            bound: Mutex::new(bound),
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
            daemon.remove_socket();
            return Err(e).context("cannot start the daemon's threads");
        }
        Ok(daemon)
    }

    fn start_threads(&self, listener: Listener) -> io::Result<()> {
        let start = |name: &str, work: fn(&Arc<Shared>)| {
            let shared = self.shared.clone();
            self.shared.threads.spawn(name.into(), move || work(&shared))
        };
        start("reaper", |shared| shared.reaper.run(|| shared.nobody_left()))?;
        start("keeper", |shared| shared.keep())?;
        let shared = self.shared.clone();
        let accept = move || shared.accept(listener);
        self.shared.threads.spawn("accept".into(), accept)
    }

    /// Ends the daemon: the clients are told, the deck is saved, the programs in the panes ended, the
    /// threads joined. Returns when that is done, whoever began it.
    pub fn shutdown(&self) {
        self.shared.begin_end("the daemon was stopped");
        self.wait();
    }

    /// Does `step` with the Hub and has every client be told what came of it, also of what the daemon
    /// itself would only notice later or never change. For the tests of the client, which have no other
    /// way to a state that they want to see drawn.
    #[doc(hidden)]
    pub fn change<T>(&self, step: impl FnOnce(&mut Hub) -> T) -> T {
        self.shared.with_hub(|hub, audience| {
            let out = step(hub);
            audience.refresh(hub);
            audience.refresh_stats(hub);
            out
        })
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

    /// Removes the socket after the end, should it still be there: the accept thread has removed it unless
    /// it is one of those left behind, or was never started.
    pub fn remove_socket(&self) {
        self.shared.remove_socket();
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
    /// What is kept of the panes on disk.
    files: Arc<Files>,
    opts: DaemonOpts,
    started: Instant,
    deadlines: Deadlines,
    socket: PathBuf,
    /// What tells the daemon's own socket from another one at its path, until it is removed.
    bound: Mutex<Option<SocketId>>,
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
    /// way to the Hub. If the panes have changed, that is written down after it, by another thread.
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
        let kept = hub.take_unsaved(audience.kept_view());
        drop(audience);
        drop(hub);
        if let Some(kept) = kept {
            self.keep_on_disk(kept);
        }
        out
    }

    /// Has `kept` be written. Without a thread to be had that is done here.
    fn keep_on_disk(&self, kept: Kept) {
        if !self.files.put(kept) {
            return;
        }
        let (files, reports) = (self.files.clone(), self.reports.clone());
        let write = move || {
            if let Err(e) = files.write() {
                let cause = e.chain().find_map(|e| e.downcast_ref::<io::Error>());
                let kind = cause.map_or(ErrorKind::Other, io::Error::kind);
                let _ = reports.send(Report::NotKept(kind));
            }
        };
        if self.threads.spawn("files".into(), write.clone()).is_err() {
            write();
        }
    }

    fn report(&self, report: Report) {
        // With nobody listening any more there is nobody to tell.
        let _ = self.reports.send(report);
    }

    /// Whether the end has begun. With the Hub locked the answer stays true to it.
    fn is_ending(&self) -> bool {
        self.end.count() > 0
    }

    /// Begins the end if nothing is left to stay for, to be asked with the Hub locked when a client has
    /// left, and once when the time for the first one is over: a pane is closed only by one that is
    /// attached, so nothing else leaves a daemon empty. A client that attaches does so under the same lock:
    /// it is counted here, or finds that the end has begun. Returns whether it has just begun, and then
    /// `wake_for_the_end` is to follow.
    fn leave_if_empty(&self, hub: &Hub, audience: &Audience) -> bool {
        let leaves = !self.is_ending()
            && is_over(
                hub.panes.len(),
                audience.clients(),
                audience.had_client(),
                self.started.elapsed(),
                self.deadlines.first_client,
            );
        if leaves {
            self.end.raise();
        }
        leaves
    }

    /// The time for the first client is over, and nobody is connected.
    fn nobody_left(&self) {
        if self.with_hub(|hub, audience| self.leave_if_empty(hub, audience)) {
            self.wake_for_the_end();
        }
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
        if first {
            self.wake_for_the_end();
        }
    }

    /// Has every thread find out that the end has begun.
    fn wake_for_the_end(&self) {
        self.wake.raise();
        self.reaper.end(Instant::now() + self.deadlines.bye);
        // Nothing else ends a blocked `accept`. If it does not get there, because the socket is gone or is
        // another one's, or there is no file descriptor to be had, the thread is one of those left behind.
        let _ = Conn::connect(&self.socket);
    }

    /// Removes the socket, once, if it is still the one this daemon listens at. Somebody may have deleted
    /// it, and the lock file with it, and another daemon be there by now.
    fn remove_socket(&self) {
        if let Some(bound) = lock(&self.bound).take()
            && platform::socket_id(&self.socket) == Some(bound)
        {
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    /// Saves the deck, ends the programs and waits for what `begin_end` began. No pane goes in once the end
    /// has begun, so those are all there are.
    fn finish(&self) {
        // The deck as it is before its panes go, with the view as it was left.
        self.with_hub(|hub, _| hub.save_again());
        let (panes, stats, endings) = self.with_hub(|hub, _| (hub.close_all(), hub.end_stats(), hub.endings().clone()));
        // Each is hung up as it is dropped, which takes no time.
        drop(panes);
        if let Some(stats) = stats {
            // A handle has no wait with a limit, so one more thread waits for it.
            let _ = self.threads.spawn("stats-end".into(), move || {
                let _ = stats.join();
            });
        }
        let stuck = self.threads.join(self.deadlines.threads);
        if stuck > 0 {
            self.report(Report::ThreadsLeft(stuck));
        }
        // Those of panes that were closed before are among them, and of one that came too late.
        let left = endings.wait(GRACE + KILLED_WITHIN);
        if left > 0 {
            self.report(Report::ProgramsLeft(left));
        }
        // The programs that are still there, if any, are what the next daemon has to tell of.
        self.with_hub(|hub, _| hub.save_again());
        let until = Instant::now() + KEPT_WITHIN;
        self.files.wait(KEPT_WITHIN);
        // The thread of that write has nothing left to do but end, within the same time. Not with others
        // left behind, which would be waited for a second time.
        if stuck == 0 {
            self.threads.join(until.saturating_duration_since(Instant::now()));
        }
        self.report(Report::Ended);
    }
}

/// Whether a daemon ends that has `panes` and `clients`, at a moment that can leave it with neither (spec
/// §4.3, with no time to linger). A pane whose program has exited counts, since what it shows can still be
/// read. Until a first client has attached, only a daemon that has waited `first_client` for it ends: before
/// that the one that started it may still be on its way, and after that it has most likely died there.
fn is_over(panes: usize, clients: usize, had_client: bool, since_start: Duration, first_client: Duration) -> bool {
    panes == 0 && clients == 0 && (had_client || since_start >= first_client)
}
