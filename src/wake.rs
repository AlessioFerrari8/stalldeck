//! How a thread waits for something to change, without looking again and again.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

/// Takes a lock whose holders leave nothing half done, so that one a thread panicked with is taken as
/// it is.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Raised whenever something changed, for any number of threads to wait on. It counts and is never
/// taken down, so a thread that noticed a change does not hide it from the others.
///
/// No change is missed by a thread that reads the count, **then** looks at what may have changed,
/// and then waits for the count to leave what it read.
#[derive(Debug, Default)]
pub struct Wake {
    raised: Mutex<u64>,
    moved: Condvar,
}

impl Wake {
    pub fn raise(&self) {
        *lock(&self.raised) += 1;
        self.moved.notify_all();
    }

    /// How many times it has been raised.
    pub fn count(&self) -> u64 {
        *lock(&self.raised)
    }

    /// Waits until the count is not `seen`, or until `until` has come. Returns whether the count
    /// has moved.
    pub fn wait(&self, seen: u64, until: Option<Instant>) -> bool {
        let mut raised = lock(&self.raised);
        while *raised == seen {
            raised = match until {
                None => self.moved.wait(raised).unwrap_or_else(PoisonError::into_inner),
                Some(until) => {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return false;
                    }
                    let waited = self.moved.wait_timeout(raised, left);
                    waited.unwrap_or_else(PoisonError::into_inner).0
                }
            };
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::testing::in_thread;
    use std::sync::Arc;
    use std::time::Duration;

    const SOON: Duration = Duration::from_secs(10);

    #[test]
    fn a_raise_before_the_wait_is_not_lost() {
        let wake = Arc::new(Wake::default());
        let seen = wake.count();
        wake.raise();
        let waiter = wake.clone();
        let waited = in_thread(move || waiter.wait(seen, None));
        assert_eq!(waited.recv_timeout(SOON), Ok(true));
    }

    #[test]
    fn a_raise_wakes_every_waiter() {
        let wake = Arc::new(Wake::default());
        let waiters = [(); 3].map(|()| {
            let wake = wake.clone();
            in_thread(move || wake.wait(0, None))
        });
        for waiter in &waiters {
            assert!(waiter.recv_timeout(Duration::from_millis(20)).is_err(), "it waits");
        }
        wake.raise();
        for waiter in waiters {
            assert_eq!(waiter.recv_timeout(SOON), Ok(true));
        }
    }

    #[test]
    fn a_wait_ends_at_its_time() {
        let wake = Wake::default();
        wake.raise();
        let from = Instant::now();
        assert!(!wake.wait(1, Some(from + Duration::from_millis(30))));
        assert!(from.elapsed() >= Duration::from_millis(30));
        assert!(!wake.wait(1, Some(from)), "a time that has passed is no wait");
        assert!(wake.wait(0, Some(from)), "but what was raised is told");
    }
}
