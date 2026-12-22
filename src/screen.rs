//! A pane's emulator as its reader thread and everybody else share it.
//!
//! The emulator is behind a lock, which the reader holds nearly all the time while a program floods it
//! with output. Between two changes it lets those have a turn who want one ([`Screen::give_a_turn`]).
//! What has to be known without any wait, to encode a key or to list the panes, is published beside
//! it by [`Screen::change`] and [`Screen::try_change`]. They are the only ways to a `&mut Emulator`,
//! so nothing can change the emulator and leave the published values behind.

use crate::emu::{Emulator, Modes};
use crate::wake::lock;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// How long the reader puts off its next change for somebody else who wants the emulator.
pub(crate) const TURN_WITHIN: Duration = Duration::from_millis(10);

/// A handle on one pane's emulator. A clone is another handle on the same one.
#[derive(Clone)]
pub struct Screen {
    emu: Arc<Mutex<Emulator>>,
    /// Held only to copy these few values in or out. The order is the emulator, then this one.
    published: Arc<Mutex<Published>>,
    /// Held only to change these two; no other lock is taken with it.
    turns: Arc<(Mutex<Turns>, Condvar)>,
}

/// Who wants the emulator. A program that prints without pause has its reader take it again as soon
/// as it lets go of it. The lock lets it, so that others would wait, or find it busy, for seconds.
#[derive(Default)]
struct Turns {
    /// How many wait for its lock.
    waiting: usize,
    /// Whether somebody who found it busy is about to try again.
    coming: bool,
}

/// What can be read of an emulator while somebody else holds it, as of its last change.
#[derive(Default)]
struct Published {
    title: String,
    history: usize,
    modes: Modes,
}

impl Screen {
    pub fn new(emu: Emulator) -> Screen {
        Screen {
            emu: Arc::new(Mutex::new(emu)),
            published: Arc::default(),
            turns: Arc::default(),
        }
    }

    /// Waits for the emulator and reads it. `None` when a panic left it half-changed.
    pub fn read<T>(&self, read: impl FnOnce(&Emulator) -> T) -> Option<T> {
        self.wait_for_it().map(|emu| read_and_let_go(emu, read))
    }

    /// As [`Screen::read`], but `None` at once when somebody else holds the emulator.
    pub fn try_read<T>(&self, read: impl FnOnce(&Emulator) -> T) -> Option<T> {
        self.try_for_it().map(|emu| read_and_let_go(emu, read))
    }

    fn wait_for_it(&self) -> Option<MutexGuard<'_, Emulator>> {
        let (turns, changed) = &*self.turns;
        lock(turns).waiting += 1;
        let emu = self.emu.lock();
        lock(turns).waiting -= 1;
        changed.notify_all();
        emu.ok()
    }

    fn try_for_it(&self) -> Option<MutexGuard<'_, Emulator>> {
        let emu = self.emu.try_lock().ok()?;
        let (turns, changed) = &*self.turns;
        lock(turns).coming = false;
        changed.notify_all();
        Some(emu)
    }

    /// For who tried in vain and tries again within a few milliseconds: it will most likely find the
    /// emulator free by then.
    pub fn ask_for_a_turn(&self) {
        lock(&self.turns.0).coming = true;
    }

    /// Called by the reader before each change, without the emulator: lets those have it first who
    /// want it. Does not wait for long.
    pub fn give_a_turn(&self) {
        let (turns, changed) = &*self.turns;
        let wanted = |turns: &mut Turns| turns.waiting > 0 || turns.coming;
        let waited = changed.wait_timeout_while(lock(turns), TURN_WITHIN, wanted);
        // One that has not come by now may have gone for good, unlike one that waits.
        waited.unwrap_or_else(PoisonError::into_inner).0.coming = false;
    }

    /// Whether a panic left the emulator half-changed. It is not used any more then: whoever finds
    /// it busy asks this, or would come back for ever.
    pub fn is_broken(&self) -> bool {
        self.emu.is_poisoned()
    }

    /// Waits for the emulator, changes it, and publishes what came of it before letting it go.
    /// `None`, with nothing changed, when an earlier panic left it half-changed.
    pub fn change<T>(&self, change: impl FnOnce(&mut Emulator) -> T) -> Option<T> {
        self.wait_for_it().map(|emu| self.change_and_publish(emu, change))
    }

    /// As [`Screen::change`], but `None` at once when somebody else holds the emulator.
    pub fn try_change<T>(&self, change: impl FnOnce(&mut Emulator) -> T) -> Option<T> {
        self.try_for_it().map(|emu| self.change_and_publish(emu, change))
    }

    fn change_and_publish<T>(&self, mut emu: MutexGuard<'_, Emulator>, change: impl FnOnce(&mut Emulator) -> T) -> T {
        let out = change(&mut emu);
        let mut published = lock(&self.published);
        if published.title != emu.title() {
            published.title = emu.title().to_string();
        }
        published.history = emu.history();
        published.modes = emu.modes();
        out
    }

    /// The window title. Like the two below, it does not wait for the emulator.
    pub fn title(&self) -> String {
        lock(&self.published).title.clone()
    }

    /// Rows of history above the live screen.
    pub fn history(&self) -> usize {
        lock(&self.published).history
    }

    pub fn modes(&self) -> Modes {
        lock(&self.published).modes
    }

    /// The emulator itself, for a test that holds its lock as the reader would.
    #[cfg(test)]
    pub(crate) fn emu_for_test(&self) -> Arc<Mutex<Emulator>> {
        self.emu.clone()
    }
}

/// Reads the emulator and lets go of it, also when `read` panics: the lock would take that for an
/// emulator left half-changed, and one client that could not be drawn for would cost everybody the
/// pane.
fn read_and_let_go<T>(emu: MutexGuard<'_, Emulator>, read: impl FnOnce(&Emulator) -> T) -> T {
    let out = catch_unwind(AssertUnwindSafe(|| read(&emu)));
    drop(emu);
    out.unwrap_or_else(|panic| resume_unwind(panic))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::testing::wait_until;
    use std::time::Instant;

    #[test]
    fn a_panic_of_who_only_reads_breaks_nothing() {
        let screen = Screen::new(Emulator::new(2, 10, 100));
        let boom = |_: &Emulator| panic!("as a reader may");
        let waited = catch_unwind(AssertUnwindSafe(|| screen.read(boom)));
        let tried = catch_unwind(AssertUnwindSafe(|| screen.try_read(boom)));
        assert!(waited.is_err() && tried.is_err(), "it is not kept from the caller");
        assert!(!screen.is_broken());
        assert_eq!(screen.change(|e| e.feed(b"on")), Some(()));
        assert_eq!(screen.try_read(|e| e.line_text(0)).as_deref(), Some("on"));
        // One that changes it may have left it half-changed.
        let changed = catch_unwind(AssertUnwindSafe(|| screen.change(|_| panic!("as a parser may"))));
        assert!(changed.is_err() && screen.is_broken());
        assert_eq!((screen.read(|_| ()), screen.try_read(|_| ())), (None, None));
        assert_eq!((screen.change(|_| ()), screen.try_change(|_| ())), (None, None));
    }

    #[test]
    fn who_tries_does_not_wait() {
        let screen = Screen::new(Emulator::new(2, 10, 100));
        let emu = screen.emu_for_test();
        let held = emu.lock().unwrap();
        assert_eq!((screen.try_read(|_| ()), screen.try_change(|_| ())), (None, None));
        assert!(!screen.is_broken(), "it is busy");
        drop(held);
        screen.try_change(|e| e.feed(b"\x1b]2;tried\x07"));
        assert_eq!(screen.title(), "tried", "it is published as well");
    }

    /// How long the reader's next change is put off.
    fn put_off(screen: &Screen) -> Duration {
        let from = Instant::now();
        screen.give_a_turn();
        from.elapsed()
    }

    #[test]
    fn who_comes_again_is_waited_for_once() {
        let screen = Screen::new(Emulator::new(2, 10, 100));
        let coming = || lock(&screen.turns.0).coming;
        assert!(!coming(), "nobody has asked");
        screen.clone().ask_for_a_turn();
        assert!(put_off(&screen) >= TURN_WITHIN);
        assert!(!coming());
        // Nor when it came before anybody waited for it.
        for tried in [|s: &Screen| s.try_read(|_| ()), |s: &Screen| s.try_change(|_| ())] {
            screen.ask_for_a_turn();
            let emu = screen.emu_for_test();
            let held = emu.lock().unwrap();
            assert_eq!(tried(&screen.clone()), None);
            assert!(coming(), "it has found it busy");
            drop(held);
            assert_eq!(tried(&screen.clone()), Some(()));
            assert!(!coming());
        }
    }

    #[test]
    fn who_waits_is_waited_for_until_it_has_had_its_turn() {
        let screen = Screen::new(Emulator::new(2, 10, 100));
        let emu = screen.emu_for_test();
        let waiting = |n: usize| wait_until("the others to wait", || lock(&screen.turns.0).waiting == n);
        std::thread::scope(|s| {
            let held = emu.lock().unwrap();
            s.spawn(|| screen.read(|_| ()));
            s.spawn(|| screen.change(|_| ()));
            waiting(2);
            // They cannot have it yet, and are not given up on.
            for _ in 0..2 {
                assert!(put_off(&screen) >= TURN_WITHIN);
            }
            drop(held);
            waiting(0);
        });
    }

    #[test]
    fn the_reader_goes_on_as_soon_as_nobody_wants_a_turn() {
        let screen = Screen::new(Emulator::new(2, 10, 100));
        let emu = screen.emu_for_test();
        let while_put_off = |turn: &dyn Fn()| {
            std::thread::scope(|s| {
                let reader = s.spawn(|| put_off(&screen));
                std::thread::sleep(Duration::from_millis(1));
                turn();
                reader.join().unwrap()
            })
        };
        let who_comes = || {
            screen.ask_for_a_turn();
            while_put_off(&|| assert_eq!(screen.try_read(|_| ()), Some(())))
        };
        let who_waits = || {
            std::thread::scope(|s| {
                let held = std::cell::Cell::new(Some(emu.lock().unwrap()));
                s.spawn(|| screen.read(|_| ()));
                wait_until("it to wait", || lock(&screen.turns.0).waiting == 1);
                while_put_off(&|| drop(held.take()))
            })
        };
        for turn in [&who_comes as &dyn Fn() -> Duration, &who_waits] {
            let end = Instant::now() + Duration::from_secs(10);
            // This thread may be held up at any one time, but not every time.
            while !(Duration::from_micros(500)..TURN_WITHIN).contains(&turn()) {
                assert!(Instant::now() < end, "it always waits for all of the time");
            }
        }
    }

    #[test]
    fn every_change_is_published() {
        let screen = Screen::new(Emulator::new(2, 10, 100));
        assert_eq!((screen.title(), screen.history()), (String::new(), 0));
        assert_eq!(screen.modes(), Modes::default());

        screen.change(|e| e.feed(b"\x1b]2;work\x07\x1b[?1h\x1b[?2004hone\r\ntwo\r\nthree"));
        assert_eq!((screen.title().as_str(), screen.history()), ("work", 1));
        assert!(screen.modes().application_cursor && screen.modes().bracketed_paste);

        screen.change(|e| e.resize(1, 10));
        assert_eq!(screen.history(), 2);
        // An update that is never ended holds its bytes until it is flushed.
        screen.change(|e| e.feed(b"\x1b[?2026h\x1b]2;rest\x07\x1b[?1l"));
        assert_eq!(
            (screen.title().as_str(), screen.modes().application_cursor),
            ("work", true)
        );
        screen.change(Emulator::flush_sync);
        assert_eq!(
            (screen.title().as_str(), screen.modes().application_cursor),
            ("rest", false)
        );
    }
}
