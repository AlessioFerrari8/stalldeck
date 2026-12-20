//! A pane's emulator as its reader thread and everybody else share it.
//!
//! The emulator is behind a lock, which the reader can hold for seconds while a program floods it
//! with output. What has to be known without that wait, to encode a key or to list the panes, is
//! published beside it by [`Screen::change`]. That is the only way to a `&mut Emulator`, so nothing
//! can change the emulator and leave the published values behind.

use crate::emu::{Emulator, Modes};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// A handle on one pane's emulator. A clone is another handle on the same one.
#[derive(Clone)]
pub struct Screen {
    emu: Arc<Mutex<Emulator>>,
    /// Held only to copy these few values in or out. The order is the emulator, then this one.
    published: Arc<Mutex<Published>>,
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
        }
    }

    /// Waits for the emulator and reads it. `None` when a panic left it half-changed.
    pub fn read<T>(&self, read: impl FnOnce(&Emulator) -> T) -> Option<T> {
        self.emu.lock().ok().map(|emu| read(&emu))
    }

    /// As [`Screen::read`], but `None` at once when somebody else holds the emulator.
    pub fn try_read<T>(&self, read: impl FnOnce(&Emulator) -> T) -> Option<T> {
        self.emu.try_lock().ok().map(|emu| read(&emu))
    }

    /// Waits for the emulator, changes it, and publishes what came of it before letting it go.
    /// `None`, with nothing changed, when an earlier panic left it half-changed.
    pub fn change<T>(&self, change: impl FnOnce(&mut Emulator) -> T) -> Option<T> {
        let mut emu = self.emu.lock().ok()?;
        let out = change(&mut emu);
        let mut published = self.published();
        if published.title != emu.title() {
            published.title = emu.title().to_string();
        }
        published.history = emu.history();
        published.modes = emu.modes();
        Some(out)
    }

    /// The window title. Like the two below, it does not wait for the emulator.
    pub fn title(&self) -> String {
        self.published().title.clone()
    }

    /// Rows of history above the live screen.
    pub fn history(&self) -> usize {
        self.published().history
    }

    pub fn modes(&self) -> Modes {
        self.published().modes
    }

    /// Whoever holds it only copies values, so a poisoned lock is taken as it is.
    fn published(&self) -> MutexGuard<'_, Published> {
        self.published.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The emulator itself, for a test that holds its lock as the reader would.
    #[cfg(test)]
    pub(crate) fn emu_for_test(&self) -> Arc<Mutex<Emulator>> {
        self.emu.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
