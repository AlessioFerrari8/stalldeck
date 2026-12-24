//! A connection from the moment it is accepted to its end.

use super::Shared;
use super::client::Client;
use super::report::{Report, Why};
use super::requests::carry_out_resizes;
use crate::proto::{
    ClientMsg, FRAME_MAX, FrameError, HandshakeAnswer, Hello, PRE_WELCOME_MAX, PROTO_MAJOR, PROTO_MINOR, check_hello,
    decode, decode_hello_prefix, read_frame, write_frame,
};
use crate::transport::{Conn, Listener};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How many connections may be waiting to say who they are.
const SILENT_MAX: usize = 8;
/// How long to leave `accept` alone after it failed, which out of file descriptors it goes on doing.
const ACCEPT_PAUSE: Duration = Duration::from_millis(100);

/// One of the [`SILENT_MAX`] places: a handle on what they share, which counts as long as it is there.
type Place = Arc<()>;

impl Shared {
    /// The accept thread. At the end it removes the socket.
    pub fn accept(self: &Arc<Self>, listener: Listener) {
        let places = Place::new(());
        let mut failing = false;
        let mut client = 0;
        let conn = loop {
            let conn = listener.accept();
            if self.is_ending() {
                break conn;
            }
            match conn {
                Ok(conn) => {
                    failing = false;
                    self.take(client, conn, &places);
                    client += 1;
                }
                Err(e) => {
                    if !failing {
                        self.report(Report::AcceptFailed(e.kind()));
                    }
                    failing = true;
                    self.end.wait(0, Some(Instant::now() + ACCEPT_PAUSE));
                }
            }
        };
        // Before the listener goes: nobody is to find a socket that does not answer (spec §4.3).
        self.remove_socket();
        // Those who found it before that are told, too. The connection that woke this thread up is one
        // of them, and does not mind.
        let mut late = conn.ok();
        while let Some(conn) = late {
            if conn.peer_is_me() {
                let _ = write_frame(&conn, &HandshakeAnswer::Leaving);
            }
            late = listener.accept_waiting();
        }
    }

    /// Gives `conn` a thread of its own, or closes it without a word.
    fn take(self: &Arc<Self>, client: u64, conn: Conn, places: &Place) {
        let refuse = |why| self.report(Report::ClientDropped { client, why });
        if !conn.peer_is_me() {
            return refuse(Why::NotThisUser);
        }
        // The one handle more is the original. Only this thread gives places out, so there are never
        // more than it counts.
        if Arc::strong_count(places) > SILENT_MAX {
            return refuse(Why::TooManySilent);
        }
        let place = places.clone();
        let hello_by = Instant::now() + self.deadlines.hello;
        let Some(watch) = self.reaper.watch(client, conn.clone(), hello_by) else {
            // The end has just begun.
            let _ = write_frame(&conn, &HandshakeAnswer::Leaving);
            return;
        };
        let served = Arc::new(Client::new(client, conn, watch, self.reports.clone()));
        let shared = self.clone();
        let reader = move || shared.read_from(&served, place);
        if self.threads.spawn(format!("client-{client}"), reader).is_err() {
            refuse(Why::NoThread);
        }
    }

    /// The reader thread of `client`.
    fn read_from(self: &Arc<Self>, client: &Arc<Client>, place: Place) {
        // A panic ends this connection and nothing else; what it left locked is recovered.
        let served = catch_unwind(AssertUnwindSafe(|| self.serve(client, place)));
        let dropped = served.unwrap_or(Err(Why::Panicked));
        if let Err(why) = dropped
            && !client.is_gone()
        {
            client.report_dropped(why);
        }
        client.close();
        let (leaving, resizes) = self.with_hub(|hub, audience| {
            audience.leave(client.id);
            let mut resizes = Vec::new();
            for pane in &mut hub.panes {
                // Those that print would notice by themselves that it is gone, the silent ones would not.
                pane.unwatch(client.id);
                if let Some((heir, (rows, cols))) = pane.claims.leave(client.id) {
                    resizes.extend(pane.ask_size(rows, cols));
                    // Also when the size stays: it is to hear that it is its own now.
                    audience.look_again(heir);
                }
            }
            if !resizes.is_empty() {
                audience.refresh(hub);
            }
            (self.leave_if_empty(hub, audience), resizes)
        });
        carry_out_resizes(resizes, || {});
        if leaving {
            self.wake_for_the_end();
        }
    }

    /// The handshake, then what the client sends, until either side ends it. The error is why the
    /// daemon does.
    fn serve(self: &Arc<Self>, client: &Arc<Client>, place: Place) -> Result<(), Why> {
        let Some(hello) = message(read_frame(&client.conn, PRE_WELCOME_MAX))? else {
            return Ok(());
        };
        client.said_hello();
        drop(place);
        // The version first and by itself: the rest is read only when it is ours.
        let theirs = decode_hello_prefix(&hello).map_err(|_| Why::BadMessage)?;
        let pid = std::process::id();
        if let Err(reason) = check_hello((PROTO_MAJOR, PROTO_MINOR), theirs, pid) {
            let _ = write_frame(&client.conn, &HandshakeAnswer::Refused { reason });
            return Err(Why::OtherProtocol);
        }
        decode::<Hello>(&hello).map_err(|_| Why::BadMessage)?;
        client.view().speaks(theirs.1);

        // Before `Welcome` goes out: a daemon that is ending welcomes nobody.
        if !self.attach(client, theirs.1) {
            let _ = write_frame(&client.conn, &HandshakeAnswer::Leaving);
            return Ok(());
        }
        let welcome = HandshakeAnswer::Welcome {
            proto: PROTO_MAJOR,
            minor: PROTO_MINOR,
            daemon: env!("CARGO_PKG_VERSION").into(),
            pid,
        };
        if write_frame(&client.conn, &welcome).is_err() {
            return Ok(());
        }
        // Only now: from here on nobody else writes to the connection.
        let (shared, sent) = (self.clone(), client.clone());
        self.threads
            .spawn(format!("client-{}-out", client.id), move || shared.send_to(&sent))
            .map_err(|_| Why::NoThread)?;

        while let Some(body) = message(read_frame(&client.conn, FRAME_MAX))? {
            // A client that was dropped may have sent more before that. Nor is a daemon that is ending
            // to carry out the rest of what one had sent that has left.
            if client.is_gone() || (client.has_left() && self.is_ending()) {
                break;
            }
            match decode(&body).map_err(|_| Why::BadMessage)? {
                ClientMsg::Detach => break,
                msg => self.carry_out(client, msg),
            }
        }
        Ok(())
    }

    /// Takes `client` into the audience, in one step with the picture of the Hub it starts from: a
    /// change is either in its first messages or comes after them. Returns whether it was taken.
    fn attach(&self, client: &Arc<Client>, minor: u16) -> bool {
        self.with_hub(|hub, audience| {
            let taken = !self.is_ending();
            if taken {
                audience.join(hub, client, minor, &self.opts);
            }
            taken
        })
    }
}

/// The body that was read, `None` when the connection is over. After an error the stream is out of
/// step, so none is ever read past.
fn message(read: Result<Vec<u8>, FrameError>) -> Result<Option<Vec<u8>>, Why> {
    match read {
        Ok(body) => Ok(Some(body)),
        Err(FrameError::TooLarge) => Err(Why::BadMessage),
        // It left, or the daemon ended the connection.
        Err(_) => Ok(None),
    }
}
