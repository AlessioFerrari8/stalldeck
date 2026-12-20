//! Ends connections from outside. Not every system can give a read or a write a time limit, so one
//! thread keeps the time for all of them (spec §4.6.2).

use super::lock;
use super::report::{Report, Why};
use crate::transport::Conn;
use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Instant;

pub struct Reaper {
    inner: Mutex<Inner>,
    changed: Condvar,
    reports: Sender<Report>,
}

#[derive(Default)]
struct Inner {
    /// Every connection until its threads have let go of it, by the client's id.
    watched: HashMap<u64, Watched>,
    /// When the daemon ends: until when a client can still read what waits for it.
    last: Option<Instant>,
}

struct Watched {
    conn: Conn,
    /// Until when it has to say who it is.
    hello_by: Option<Instant>,
    /// It is to be ended at once.
    dropped: bool,
    /// It was ended, which is done once.
    cut: bool,
}

/// A connection the Reaper knows of. It forgets it when this is dropped.
pub struct Watch {
    reaper: Arc<Reaper>,
    id: u64,
}

impl Reaper {
    pub fn new(reports: Sender<Report>) -> Reaper {
        Reaper {
            inner: Mutex::default(),
            changed: Condvar::new(),
            reports,
        }
    }

    /// Takes `conn` in, which has to say who it is by `hello_by`. `None` when the daemon is ending
    /// and takes nobody.
    pub fn watch(self: &Arc<Self>, id: u64, conn: Conn, hello_by: Instant) -> Option<Watch> {
        let mut inner = lock(&self.inner);
        if inner.last.is_some() {
            return None;
        }
        let watched = Watched {
            conn,
            hello_by: Some(hello_by),
            dropped: false,
            cut: false,
        };
        inner.watched.insert(id, watched);
        drop(inner);
        self.changed.notify_one();
        let reaper = self.clone();
        Some(Watch { reaper, id })
    }

    /// The daemon is ending: every connection that is left at `last` is ended then, and so is the
    /// thread of `run` when none is left.
    pub fn end(&self, last: Instant) {
        lock(&self.inner).last = Some(last);
        self.changed.notify_one();
    }

    /// The thread: waits for the next time that is up, and for nothing when there is none.
    pub fn run(&self) {
        let mut inner = lock(&self.inner);
        loop {
            let Inner { watched, last } = &mut *inner;
            if last.is_some() && watched.is_empty() {
                return;
            }
            let now = Instant::now();
            let passed = |at: &Option<Instant>| at.is_some_and(|at| at <= now);
            let mut next: Option<Instant> = None;
            for (&client, one) in watched.iter_mut().filter(|(_, one)| !one.cut) {
                let silent = passed(&one.hello_by);
                if !(one.dropped || silent || passed(last)) {
                    next = [next, one.hello_by, *last].into_iter().flatten().min();
                    continue;
                }
                one.cut = true;
                one.conn.interrupt();
                if silent && !one.dropped {
                    let why = Why::Silent;
                    let _ = self.reports.send(Report::ClientDropped { client, why });
                }
            }
            inner = match next {
                None => self.changed.wait(inner).unwrap_or_else(PoisonError::into_inner),
                Some(at) => {
                    let waited = self.changed.wait_timeout(inner, at.saturating_duration_since(now));
                    waited.unwrap_or_else(PoisonError::into_inner).0
                }
            };
        }
    }
}

impl Watch {
    /// The client has said who it is: its time does not run any more.
    pub fn said_hello(&self) {
        self.change(|one| one.hello_by = None);
    }

    /// Has the connection ended, whatever its threads wait for. Returns at once.
    pub fn drop_client(&self) {
        self.change(|one| one.dropped = true);
        self.reaper.changed.notify_one();
    }

    fn change(&self, change: impl FnOnce(&mut Watched)) {
        if let Some(one) = lock(&self.reaper.inner).watched.get_mut(&self.id) {
            change(one);
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        lock(&self.reaper.inner).watched.remove(&self.id);
        self.reaper.changed.notify_one();
    }
}
