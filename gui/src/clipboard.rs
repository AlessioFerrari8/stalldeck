//! The clipboard, on a thread of its own: what is pasted comes from another program, which can take its time.

use crate::window::News;
use smithay_clipboard::Clipboard as Wayland;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;
use winit::event_loop::EventLoopProxy;
use winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
use winit::window::Window;

/// `primary` is what was selected last, which the middle button pastes, and not what was copied.
enum Ask {
    Store { text: String, primary: bool },
    Load { primary: bool },
}

pub struct Clipboard {
    ask: Sender<Ask>,
    done: Receiver<()>,
}

/// The connection to the display.
struct Display(*mut std::ffi::c_void);

// SAFETY: libwayland's connection may be used by several threads, each with a queue of its own, which is what
// the clipboard makes for itself.
unsafe impl Send for Display {}

impl Clipboard {
    /// The one of the session that shows `window`. It has to be closed before the window's event loop goes. What
    /// is loaded comes as news.
    pub fn of(window: &Window, news: EventLoopProxy<News>) -> Option<Clipboard> {
        let RawDisplayHandle::Wayland(handle) = window.display_handle().ok()?.as_raw() else {
            return None;
        };
        let display = Display(handle.display.as_ptr());
        let (ask, asked) = channel();
        let (tell, done) = channel();
        let work = move || {
            serve(display, &asked, &news);
            let _ = tell.send(());
        };
        std::thread::Builder::new().name("clipboard".into()).spawn(work).ok()?;
        Some(Clipboard { ask, done })
    }

    pub fn store(&self, text: String, primary: bool) {
        let _ = self.ask.send(Ask::Store { text, primary });
    }

    pub fn load(&self, primary: bool) {
        let _ = self.ask.send(Ask::Load { primary });
    }

    /// Lets go of the display. Whether it has: it cannot while it waits for another program.
    pub fn close(self) -> bool {
        drop(self.ask);
        self.done.recv_timeout(Duration::from_millis(500)).is_ok()
    }
}

fn serve(display: Display, asked: &Receiver<Ask>, news: &EventLoopProxy<News>) {
    // SAFETY: the display is that of the event loop, which waits for this thread before it closes it (see
    // `Clipboard::close`).
    let clipboard = unsafe { Wayland::new(display.0) };
    while let Ok(ask) = asked.recv() {
        let loaded = match ask {
            Ask::Store { text, primary: false } => {
                clipboard.store(text);
                continue;
            }
            Ask::Store { text, primary: true } => {
                clipboard.store_primary(text);
                continue;
            }
            Ask::Load { primary: false } => clipboard.load(),
            Ask::Load { primary: true } => clipboard.load_primary(),
        };
        // An empty clipboard is an error, and nothing to paste.
        if let Ok(text) = loaded
            && !text.is_empty()
        {
            let _ = news.send_event(News::Paste(text));
        }
    }
}
