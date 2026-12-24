//! The thread that writes to a client: the messages that are queued for it, and between them the
//! pictures of the panes it shows.
//!
//! A picture is made when the sender has come to it and goes out at once, so there is never more
//! than one: a client that reads slowly, whose sender waits in a write, misses those in between.

use super::Shared;
use super::client::Client;
use super::outbox::{Next, PutOff};
use super::report::Why;
use super::view::Glance;
use crate::proto::{DaemonMsg, FrameError, FrameMsg, PaneId, write_frame};
use crate::screen::Screen;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long to leave a pane alone whose emulator was busy. Nobody tells when it is free again. Less
/// than the pane's reader waits for who has asked for a turn.
pub const BUSY_PAUSE: Duration = Duration::from_millis(3);

/// Why a sender ends.
#[derive(Debug)]
pub enum Over {
    /// The other side is no longer there to read.
    Left,
    /// There is nothing more to send, or the connection is not to be used any more.
    Done,
}

/// A pane the client shows, as the Hub had it a moment ago.
struct Shown {
    pane: PaneId,
    glance: Glance,
    screen: Screen,
}

/// What came of looking at a pane.
enum Look {
    /// The client has it as it is.
    Same,
    /// It is too early, or the emulator is busy.
    Later(Instant),
    New(FrameMsg),
}

/// What writes to one client.
pub struct Sender<'a> {
    shared: &'a Shared,
    client: &'a Client,
    /// The panes whose picture was too large to be sent and has not been sent whole since. That is
    /// reported once and not for each change of such a picture.
    too_large: HashSet<PaneId>,
}

impl Shared {
    /// The sender thread of `client`.
    pub fn send_to(&self, client: &Client) {
        let mut sender = Sender::new(self, client);
        let over = catch_unwind(AssertUnwindSafe(|| sender.run())).unwrap_or_else(|_| {
            client.report_dropped(Why::Panicked);
            Over::Done
        });
        // One that left may have sent things just before, which closing would leave unread: its reader
        // goes on to the end of them, and closes then.
        if matches!(over, Over::Left) && client.outbox.abandon() {
            return;
        }
        // The reader is most likely waiting for the client. What was written can still be read there.
        client.close();
    }
}

impl<'a> Sender<'a> {
    pub fn new(shared: &'a Shared, client: &'a Client) -> Sender<'a> {
        Sender {
            shared,
            client,
            too_large: HashSet::new(),
        }
    }

    /// Until there will be nothing more to send, or the connection is over.
    fn run(&mut self) -> Over {
        let mut put_off = PutOff::default();
        loop {
            let done = match self.client.outbox.next(std::mem::take(&mut put_off)) {
                Next::Write(msg) => self.write(&msg).map(|sent| {
                    if !sent {
                        self.client.report_skipped(&msg);
                    }
                }),
                Next::Look => self.draw().map(|again| put_off = again),
                Next::End => Err(Over::Done),
            };
            if let Err(over) = done {
                return over;
            }
        }
    }

    /// Writes `msg`, and returns whether it could be: one that fits no frame is left out. Nothing of
    /// it was written then, so the next one can be.
    fn write(&self, msg: &DaemonMsg) -> Result<bool, Over> {
        match write_frame(&self.client.conn, msg) {
            Ok(()) => Ok(true),
            Err(FrameError::TooLarge | FrameError::Encode(_)) => Ok(false),
            Err(FrameError::Io(e)) if matches!(e.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset) => {
                Err(Over::Left)
            }
            Err(_) => Err(Over::Done),
        }
    }

    /// Sends what is new on the panes the client shows. Returns those that could not be looked at now.
    pub fn draw(&mut self) -> Result<PutOff, Over> {
        let mut again = PutOff::default();
        for shown in self.shown() {
            // The messages go first, and they are not to wait for the rest of the panes. It also
            // means that no picture of a pane goes out after the list that has it no more: that list
            // was queued after the pane was found in the Hub.
            if self.client.outbox.is_urgent() {
                // All of them are to be looked at again right after those.
                again.until = Some(Instant::now());
                return Ok(again);
            }
            match self.look(&shown) {
                Look::Same => {}
                Look::Later(at) => again.add(shown.pane, at),
                Look::New(frame) => self.send(frame)?,
            }
        }
        Ok(again)
    }

    /// The panes the client shows. What was kept of panes that are closed goes, whether they were
    /// shown or not.
    fn shown(&mut self) -> Vec<Shown> {
        // Asked before the Hub is: a pane that is opened from here on is not taken for a closed one.
        let known = self.client.view().known();
        let (shown, closed) = self.shared.with_hub(|hub, _| {
            let shown = hub.panes.iter().filter(|p| p.is_watched_by(self.client.id));
            let shown = shown.map(|p| Shown {
                pane: p.id,
                glance: Glance {
                    rev: p.rev(),
                    size: p.size(),
                    others_size: p.claims.is_others(self.client.id),
                },
                screen: p.screen().clone(),
            });
            let closed = known.into_iter().filter(|&id| hub.pane(id).is_none());
            (shown.collect(), closed.collect::<Vec<_>>())
        });
        for pane in closed {
            self.client.view().forget(pane);
            self.too_large.remove(&pane);
        }
        shown
    }

    /// Makes the picture that brings the client up to date with a pane. Waits for no emulator.
    fn look(&self, shown: &Shown) -> Look {
        // One that a panic left broken has no more pictures, and is not to be taken for a busy one.
        if shown.screen.is_broken() {
            return Look::Same;
        }
        let now = Instant::now();
        let mut views = self.client.view();
        match views.due(shown.pane, shown.glance, now) {
            None => return Look::Same,
            Some(at) if at > now => return Look::Later(at),
            Some(_) => {}
        }
        let view = &mut *views;
        let look = shown.screen.try_read(move |emu| {
            #[cfg(test)]
            self.shared.hooks.look(self.client.id, shown.pane);
            view.look(shown.pane, shown.glance, emu)
        });
        // From here on the emulator is free, and the comparison is made.
        let Some(look) = look else {
            shown.screen.ask_for_a_turn();
            return Look::Later(now + BUSY_PAUSE);
        };
        #[cfg(test)]
        self.shared.hooks.looked(self.client.id, shown.pane);
        let new = look.diff(now);
        let gone = views.unmarked(shown.pane);
        drop(views);
        if let Some(gone) = gone {
            self.client.send(Arc::new(gone));
        }
        new.map_or(Look::Same, Look::New)
    }

    /// Writes `frame`. One that is too large is dropped, and the client taken to have it: made again
    /// it would be as large, at every turn. A frame that is not whole is followed by one that does
    /// not follow on what the client has, so that it asks for a whole one, by which time the pane may
    /// show something else. A whole one that is dropped leaves the client waiting for it: the view's
    /// hashes are cleared, and the looks that come after try another until one fits. Nothing brings such
    /// a look about by itself; what changes on the panes does.
    fn send(&mut self, frame: FrameMsg) -> Result<(), Over> {
        #[cfg(test)]
        let frame = self.shared.hooks.frame(self.client.id, frame);
        let (pane, full) = (frame.pane, frame.full);
        let msg = DaemonMsg::Frame(frame);
        if !self.write(&msg)? {
            if self.too_large.insert(pane) {
                self.client.report_skipped(&msg);
            }
            if full {
                self.client.view().full_too_large(pane, Instant::now());
            }
        } else if full {
            self.too_large.remove(&pane);
        }
        Ok(())
    }
}
