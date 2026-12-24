//! The connection to the daemon: two threads and a socket.
//!
//! | Thread | Does | Ends when |
//! |---|---|---|
//! | `link-in` | reads the answer to `Hello`, then every message, decodes it, puts it in the inbox and raises `dirty` | the connection is over, or the [`Link`] is dropped |
//! | `link-out` | writes `Hello`, then what is queued | the connection is over, or the [`Link`] is dropped |
//!
//! What is sent waits in a queue without a limit, so that a large paste or a daemon that is slow never
//! holds up the thread that draws. What is received does have one ([`AHEAD`]): a client that does not
//! get to it, because its terminal is stopped for example, leaves the rest in the daemon, which keeps
//! only the newest of it.

use super::{End, Incoming};
use crate::hub::plain;
use crate::platform::{self, SocketId};
use crate::proto::{
    ClientMsg, DaemonMsg, FRAME_MAX, FrameError, HandshakeAnswer, Hello, LimitsView, PRE_WELCOME_MAX, PROTO_MAJOR,
    PROTO_MINOR, TermCaps, decode, encoded_len, frame_pane, is_limits, is_reports, read_frame, write_frame,
};
use crate::runtime::looked_in;
use crate::transport::Conn;
use crate::wake::Wake;
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, SyncSender, channel, sync_channel};
use std::thread::{Builder, JoinHandle};
use std::time::Duration;

/// How many messages are read ahead of whoever takes them: enough for a picture of each pane in a grid.
pub(crate) const AHEAD: usize = 16;

/// What the daemon says to a client that wants to attach. A refusal is an error, with its reason.
pub enum Opened {
    Attached(Link),
    /// It has decided to exit: the client starts again, as if it had found none (spec §4.4). With the
    /// socket it had, as [`Link::socket`].
    Leaving(Option<SocketId>),
}

/// A connection to a daemon that has welcomed it. Dropping it closes the connection at once, with what
/// is still queued, and waits for its threads; [`Link::detach`] is the polite way.
pub struct Link {
    /// The daemon's process.
    pub pid: u32,
    /// The minor of the protocol it speaks: what was added after that one is not sent to it.
    pub minor: u16,
    /// Which socket this was made to, for who waits until that daemon is gone: another one can listen at
    /// the same path by then. `None` when it was gone right after.
    pub socket: Option<SocketId>,
    conn: Conn,
    /// `None` when no more is to be written.
    outbox: Option<Sender<ClientMsg>>,
    /// `None` when no more is to be read.
    inbox: Option<Receiver<Incoming>>,
    /// Whether the end has been handed out.
    ended: bool,
    /// Hears once, when the thread that writes is done: whether all was written.
    written: Receiver<Result<(), FrameError>>,
    threads: Vec<JoinHandle<()>>,
}

impl Link {
    /// Attaches on `conn`, on which nothing has been said yet, to the daemon that listens at `socket`,
    /// which has `answer` to say yes. From then on `dirty` is raised whenever something has come.
    pub fn open(conn: Conn, socket: &Path, term: TermCaps, answer: Duration, dirty: Arc<Wake>) -> Result<Opened> {
        // Before the answer: whoever takes the place of a daemon that leaves can be there right after it.
        let socket_id = platform::socket_id(socket);
        let hello = Hello {
            proto: PROTO_MAJOR,
            minor: PROTO_MINOR,
            client: env!("CARGO_PKG_VERSION").into(),
            term,
        };
        let (outbox, queue) = channel();
        let (tell, inbox) = sync_channel(AHEAD);
        let (tell_answer, answered) = channel();
        let (writing, written) = channel();
        let mut link = Link {
            pid: 0,
            minor: 0,
            socket: socket_id,
            conn,
            outbox: Some(outbox),
            inbox: Some(inbox),
            ended: false,
            written,
            threads: Vec::new(),
        };
        let conn = link.conn.clone();
        link.spawn("link-in", move || read(&conn, &tell_answer, &tell, &dirty))?;
        let conn = link.conn.clone();
        link.spawn("link-out", move || {
            // Nobody waits for this any more when the link is dropped.
            let _ = writing.send(write(&conn, &hello, &queue));
        })?;

        let looked_in = looked_in(socket);
        match answered.recv_timeout(answer) {
            Ok(Ok(HandshakeAnswer::Welcome { pid, minor, .. })) => {
                (link.pid, link.minor) = (pid, minor);
                Ok(Opened::Attached(link))
            }
            Ok(Ok(HandshakeAnswer::Refused { reason })) => bail!("{}", plain(&reason, PRE_WELCOME_MAX)),
            Ok(Ok(HandshakeAnswer::Leaving)) => Ok(Opened::Leaving(socket_id)),
            Ok(Err(e)) => bail!("{} ({looked_in})", end_of(&e)),
            Err(RecvTimeoutError::Disconnected) => bail!("{} ({looked_in})", End::Closed),
            Err(RecvTimeoutError::Timeout) => Err(no_answer(socket, link.conn.peer_pid())),
        }
    }

    fn spawn(&mut self, name: &str, work: impl FnOnce() + Send + 'static) -> Result<()> {
        let thread = Builder::new().name(name.into()).spawn(work);
        self.threads
            .push(thread.context("cannot start a thread for the connection to the daemon")?);
        Ok(())
    }

    /// Queues `msg`, and never waits for the daemon. It fails when no message can be that large, which
    /// leaves the connection as it is, and when an earlier one could not be written because the
    /// connection is over. How that ended comes out of [`Link::recv`].
    pub fn send(&self, msg: ClientMsg) -> Result<()> {
        fits(&msg)?;
        let outbox = self.outbox.as_ref();
        let sent = outbox.is_some_and(|outbox| outbox.send(msg).is_ok());
        ensure!(sent, "the connection to the daemon is over");
        Ok(())
    }

    /// The next thing that came, waited for `limit` at most, which can be zero. `None` when there is
    /// nothing, and at once when the end has been handed out.
    pub fn recv(&mut self, limit: Duration) -> Option<Incoming> {
        let inbox = self.inbox.as_ref().filter(|_| !self.ended)?;
        let incoming = match inbox.recv_timeout(limit) {
            Ok(incoming) => incoming,
            Err(RecvTimeoutError::Timeout) => return None,
            // The thread says how it ended, unless it panicked.
            Err(RecvTimeoutError::Disconnected) => Incoming::End(End::Closed),
        };
        self.ended = matches!(incoming, Incoming::End(_));
        Some(incoming)
    }

    /// A handle on the connection, to see by its count that both threads have let it go. For tests.
    #[cfg(test)]
    pub(crate) fn connection(&self) -> Conn {
        self.conn.clone()
    }

    /// Writes what is still queued, for which the daemon has `limit`, and takes no more. An error when not
    /// all that was ever queued has been written. What was can still be lost, if the daemon ended before
    /// it read that.
    pub fn finish(&mut self, limit: Duration) -> Result<()> {
        self.outbox = None;
        let written = self.written.recv_timeout(limit);
        Ok(written.context("the daemon does not take what it is sent")??)
    }

    /// Says goodbye and closes the connection: the panes stay. What was queued is written first, for
    /// which the daemon has `limit`. Whether it took all of it.
    pub fn detach(mut self, limit: Duration) -> bool {
        self.send(ClientMsg::Detach).and_then(|()| self.finish(limit)).is_ok()
    }
}

/// An error for what no frame can hold, which [`Link::send`] never sends.
pub fn fits(msg: &ClientMsg) -> Result<()> {
    ensure!(
        encoded_len(msg)? <= FRAME_MAX,
        "that is too much to send at once: at most {} MiB",
        FRAME_MAX >> 20
    );
    Ok(())
}

impl Drop for Link {
    fn drop(&mut self) {
        // Whatever a thread waits for has to go before it is joined: something to write, the socket, or
        // room in the inbox.
        self.outbox = None;
        self.conn.interrupt();
        self.inbox = None;
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

/// The error for a daemon that listens at `socket` and says nothing: process `pid`, when that is known. No
/// command of ours ends one that does not listen to any.
pub fn no_answer(socket: &Path, pid: Option<u32>) -> anyhow::Error {
    let looked_in = looked_in(socket);
    match pid {
        Some(pid) => anyhow!(
            "the daemon (process {pid}) does not answer: end process {pid} to be rid of it, which ends its panes too \
             ({looked_in})"
        ),
        None => anyhow!("the daemon does not answer ({looked_in})"),
    }
}

/// The thread that reads.
fn read(
    conn: &Conn,
    answered: &Sender<Result<HandshakeAnswer, FrameError>>,
    inbox: &SyncSender<Incoming>,
    dirty: &Wake,
) {
    let answer = read_frame(conn, PRE_WELCOME_MAX).and_then(|body| decode(&body));
    let welcomed = matches!(answer, Ok(HandshakeAnswer::Welcome { .. }));
    if answered.send(answer).is_err() || !welcomed {
        return;
    }
    loop {
        let incoming = next(conn);
        let over = matches!(incoming, Incoming::End(_));
        if over {
            // For the thread that writes, which can be stuck, and for a daemon that is still there.
            conn.interrupt();
        }
        if inbox.send(incoming).is_err() {
            return;
        }
        dirty.raise();
        if over {
            return;
        }
    }
}

fn next(conn: &Conn) -> Incoming {
    let body = match read_frame(conn, FRAME_MAX) {
        Ok(body) => body,
        Err(e) => return Incoming::End(end_of(&e)),
    };
    match decode(&body) {
        Ok(DaemonMsg::Bye { reason }) => Incoming::End(End::Bye(plain(&reason, PRE_WELCOME_MAX))),
        Ok(msg) => Incoming::Msg(msg),
        Err(e) => match frame_pane(&body) {
            Some(pane) => Incoming::BrokenFrame(pane),
            // The old figures may no longer hold, so there are none until some can be read.
            None if is_limits(&body) => Incoming::Msg(DaemonMsg::Limits(LimitsView { agents: Vec::new() })),
            // What is read of the sessions is better than what a program said before.
            None if is_reports(&body) => Incoming::Msg(DaemonMsg::Reports(Vec::new())),
            None => Incoming::End(end_of(&e)),
        },
    }
}

fn end_of(e: &FrameError) -> End {
    match e {
        FrameError::Closed | FrameError::Truncated | FrameError::Io(_) => End::Closed,
        FrameError::TooLarge | FrameError::Decode(_) | FrameError::Encode(_) => End::Broken,
    }
}

/// The thread that writes, until there is no more to write. When the daemon is gone it just stops, also at
/// `hello`, which a daemon that is leaving does not wait for: what that had to say can still be read, and
/// the thread that reads finds the end by itself.
fn write(conn: &Conn, hello: &Hello, queue: &Receiver<ClientMsg>) -> Result<(), FrameError> {
    write_frame(conn, hello)?;
    queue.iter().try_for_each(|msg| write_frame(conn, &msg))
}
