//! The thread that notices what changes without anybody asking: what v2's main loop looked for on
//! every turn.

use super::Shared;
use super::report::Report;
use crate::hub::Hub;
use crate::proto::PaneId;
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
        shared.with_hub(|hub, audience| {
            #[cfg(test)]
            assert!(
                !hub.panes
                    .iter()
                    .any(|p| p.name.as_deref() == Some(super::tests::PANIC_ROUND))
            );
            let now = Instant::now();
            if hub.poll_stats() {
                audience.refresh_stats(hub);
            }
            hub.scan_screens(now, Utc::now(), Local::now().offset().fix());
            audience.refresh(hub);
            [hub.scan_due(now), self.code_due(hub, now)].into_iter().flatten().min()
        })
    }

    /// When to ask again for exit codes; the round has just asked.
    fn code_due(&mut self, hub: &mut Hub, now: Instant) -> Option<Instant> {
        let missing = |p: &mut crate::pty::Pane| p.exited() && p.exit_code().is_none();
        let missing: Vec<PaneId> = hub
            .panes
            .iter_mut()
            .filter_map(|p| missing(p).then_some(p.id))
            .collect();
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
    use crate::hub::testing::{stats, wait_until};
    use crate::platform::testing;
    use crate::pty::Kind;
    use std::sync::Arc;

    #[test]
    fn an_exit_code_that_never_comes_is_not_asked_for_for_ever() {
        // It hangs up and goes on running.
        let Some((program, args)) = testing::script("exec sleep 30 <&- >&- 2>&-", None) else {
            return;
        };
        let wake = Arc::default();
        let mut hub = Hub::new(stats(&wake), wake);
        hub.program = Some(program);
        hub.add_pane_with_args(Kind::Shell, &std::env::temp_dir(), &args, (24, 80))
            .unwrap();
        wait_until("the hang-up", || hub.panes[0].exited());
        let mut keeper = Keeper::default();
        let from = Instant::now();
        assert_eq!(keeper.code_due(&mut hub, from), Some(from));
        let later = from + CODE_WITHIN / 2;
        assert_eq!(keeper.code_due(&mut hub, later), Some(later));
        assert_eq!(keeper.code_due(&mut hub, from + CODE_WITHIN), None);
        assert_eq!(keeper.code_due(&mut hub, from + 2 * CODE_WITHIN), None, "nor again");
        hub.panes[0].kill();
        wait_until("the code", || hub.panes[0].exit_code().is_some());
        keeper.code_due(&mut hub, from);
        assert!(keeper.codes.is_empty());
    }
}
