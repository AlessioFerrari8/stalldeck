//! The daemon's threads, all together, so that its end can wait for every one of them.

use super::lock;
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Threads {
    inner: Mutex<Inner>,
    ended: Condvar,
}

#[derive(Default)]
struct Inner {
    next: u64,
    running: HashMap<u64, JoinHandle<()>>,
    /// Those that have done their work and are to be joined, which takes no time.
    done: Vec<JoinHandle<()>>,
}

impl Inner {
    fn join_done(&mut self) {
        for thread in self.done.drain(..) {
            // What a panic of its own means was dealt with inside the thread.
            let _ = thread.join();
        }
    }
}

/// Counts a thread as done when it goes, in whatever way its work ended.
struct Ending {
    threads: Arc<Threads>,
    id: u64,
}

impl Drop for Ending {
    fn drop(&mut self) {
        let mut inner = lock(&self.threads.inner);
        if let Some(thread) = inner.running.remove(&self.id) {
            inner.done.push(thread);
        }
        self.threads.ended.notify_all();
    }
}

impl Threads {
    pub fn spawn(self: &Arc<Self>, name: String, work: impl FnOnce() + Send + 'static) -> io::Result<()> {
        // Held until the handle is in, so that the thread finds it however soon it ends.
        let mut inner = lock(&self.inner);
        inner.join_done();
        let id = inner.next;
        inner.next += 1;
        let threads = self.clone();
        let thread = Builder::new().name(name).spawn(move || {
            // Made here: one made outside would want the lock above when there is no thread to be had.
            let _ending = Ending { threads, id };
            work();
        })?;
        inner.running.insert(id, thread);
        Ok(())
    }

    #[cfg(test)]
    pub fn running(&self) -> usize {
        lock(&self.inner).running.len()
    }

    /// Waits for every thread, at most `limit`. Returns how many have not ended.
    pub fn join(&self, limit: Duration) -> usize {
        let until = Instant::now() + limit;
        let mut inner = lock(&self.inner);
        while !inner.running.is_empty() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let waited = self.ended.wait_timeout(inner, left);
            inner = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
        inner.join_done();
        inner.running.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::testing::wait_until;
    use std::sync::mpsc::channel;

    const SOON: Duration = Duration::from_secs(10);

    #[test]
    fn every_thread_is_waited_for() {
        let threads = Arc::new(Threads::default());
        let (go_on, told) = channel::<()>();
        threads.spawn("quick".into(), || {}).unwrap();
        threads.spawn("broken".into(), || panic!("as a thread may")).unwrap();
        threads
            .spawn("slow".into(), move || {
                let _ = told.recv();
            })
            .unwrap();
        wait_until("the first two to end", || threads.running() == 1);
        assert_eq!(threads.join(Duration::from_millis(50)), 1, "one is still at it");
        drop(go_on);
        assert_eq!(threads.join(SOON), 0);
    }

    #[test]
    fn threads_that_have_ended_do_not_pile_up() {
        let threads = Arc::new(Threads::default());
        for _ in 0..20 {
            threads.spawn("short".into(), || {}).unwrap();
            wait_until("the thread to end", || lock(&threads.inner).running.is_empty());
        }
        assert_eq!(lock(&threads.inner).done.len(), 1, "the last one");
    }
}
