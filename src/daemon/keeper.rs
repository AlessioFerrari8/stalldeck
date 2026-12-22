//! The thread that notices what changes without anybody asking: what v2's main loop looked for on
//! every turn.

use super::Shared;
use super::report::Report;
use crate::proto::{PaneId, PaneMeta};
use chrono::{Local, Offset, Utc};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

/// The least time between two rounds. A program that prints without pause would otherwise ask for
/// thousands a second.
pub const ROUND_GAP: Duration = Duration::from_millis(100);
/// How long an exit code is asked for after its program hung up. The system knows it a moment
/// later, unless what hung up was not the end of the program.
const CODE_WITHIN: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Keeper {
    /// The panes whose program is gone and has no exit code yet, with until when it is asked for.
    codes: HashMap<PaneId, Instant>,
}

impl Shared {
    /// The keeper thread.
    pub fn keep(&self) {
        let mut keeper = Keeper::default();
        loop {
            // Before the round, so that what changes during it brings the next one.
            let seen = self.wake.count();
            if self.is_ending() {
                return;
            }
            let round = catch_unwind(AssertUnwindSafe(|| keeper.round(self)));
            let due = round.unwrap_or_else(|_| {
                self.report(Report::KeeperPanicked);
                None
            });
            self.end.wait(0, Some(Instant::now() + ROUND_GAP));
            self.wake.wait(seen, due);
        }
    }
}

impl Keeper {
    /// Looks once at everything. Returns when to look again should nothing wake the thread.
    fn round(&mut self, shared: &Shared) -> Option<Instant> {
        #[cfg(test)]
        shared.rounds.raise();
        let (now, utc, local) = (Instant::now(), Utc::now(), Local::now().offset().fix());
        let scans = shared.with_hub(|hub, audience| {
            #[cfg(test)]
            assert!(
                !hub.panes
                    .iter()
                    .any(|p| p.name.as_deref() == Some(super::tests::PANIC_ROUND))
            );
            if hub.poll_stats() {
                audience.refresh_stats(hub);
            }
            hub.due_scans(now)
        });
        let scanned = scans.into_iter().filter_map(|scan| scan.read(utc, local)).collect();
        shared.with_hub(|hub, audience| {
            hub.end_scans(scanned, now, utc);
            audience.refresh(hub);
            #[cfg(test)]
            super::tests::end_unseen(hub, audience);
            [hub.scan_due(now), self.code_due(audience.told_panes(), now)]
                .into_iter()
                .flatten()
                .min()
        })
    }

    /// When to ask again for exit codes. A code is missing as long as it is not in `told`, the panes
    /// as the clients have them: asked for here, one that came since they were told would look known
    /// and be told to nobody.
    fn code_due(&mut self, told: &[PaneMeta], now: Instant) -> Option<Instant> {
        let missing = told.iter().filter(|p| p.exited && p.exit_code.is_none());
        let missing: Vec<PaneId> = missing.map(|p| p.id).collect();
        self.codes.retain(|id, _| missing.contains(id));
        for id in missing {
            self.codes.entry(id).or_insert(now + CODE_WITHIN);
        }
        self.codes.values().any(|&until| until > now).then_some(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exit_code_that_never_comes_is_not_asked_for_for_ever() {
        let hung_up = |exit_code| PaneMeta {
            exited: true,
            exit_code,
            ..crate::proto::tests::pane()
        };
        let without = [hung_up(None)];
        let mut keeper = Keeper::default();
        let from = Instant::now();
        assert_eq!(keeper.code_due(&without, from), Some(from));
        let later = from + CODE_WITHIN / 2;
        assert_eq!(keeper.code_due(&without, later), Some(later));
        assert_eq!(keeper.code_due(&without, from + CODE_WITHIN), None);
        assert_eq!(keeper.code_due(&without, from + 2 * CODE_WITHIN), None, "nor again");
        assert_eq!(keeper.code_due(&[hung_up(Some(3))], from), None);
        assert!(keeper.codes.is_empty());
    }
}
