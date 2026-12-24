//! The thread that notices what changes without anybody asking: what v2's main loop looked for on
//! every turn.

use super::Shared;
use super::report::Report;
use chrono::{Local, Offset, Utc};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

/// The least time between two rounds. A program that prints without pause would otherwise ask for
/// thousands a second.
pub const ROUND_GAP: Duration = Duration::from_millis(100);

impl Shared {
    /// The keeper thread.
    pub fn keep(&self) {
        loop {
            // Before the round, so that what changes during it brings the next one.
            let seen = self.wake.count();
            if self.is_ending() {
                return;
            }
            let round = catch_unwind(AssertUnwindSafe(|| self.round()));
            let due = round.unwrap_or_else(|_| {
                self.report(Report::KeeperPanicked);
                None
            });
            self.end.wait(0, Some(Instant::now() + ROUND_GAP));
            self.wake.wait(seen, due);
        }
    }

    /// Looks once at everything. Returns when to look again should nothing wake the thread.
    fn round(&self) -> Option<Instant> {
        #[cfg(test)]
        self.rounds.raise();
        let (now, utc, local) = (Instant::now(), Utc::now(), Local::now().offset().fix());
        let scans = self.with_hub(|hub, audience| {
            #[cfg(test)]
            assert!(
                !hub.panes
                    .iter()
                    .any(|p| p.name.as_deref() == Some(super::tests::PANIC_ROUND))
            );
            // Before anything is heard of the panes: what is finished before somebody's eyes is not marked.
            audience.look(hub);
            if hub.poll_stats() {
                audience.refresh_stats(hub);
            }
            // Before the rings: a program that says what it does is not to be taken at its bell.
            hub.hear_programs(Instant::now(), Utc::now());
            hub.hear_rings(Instant::now());
            hub.due_scans(now)
        });
        let scanned = scans.into_iter().filter_map(|scan| scan.read(utc, local)).collect();
        self.with_hub(|hub, audience| {
            hub.end_scans(scanned, now, utc);
            hub.warn_limits(utc, local);
            audience.refresh(hub);
            let due = hub.scan_due(now).into_iter().chain(hub.quiet_due(now));
            due.chain(hub.question_due()).min()
        })
    }
}
