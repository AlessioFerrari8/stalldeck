//! The local endpoint: how a client and the daemon reach each other (spec §4.6.2).
//!
//! Written once for every system on `interprocess`, which makes a path a socket on Unix and a
//! named pipe on Windows; what differs between them is behind `platform`. Only names that are
//! paths are used: the others are sockets no file permission protects (spec §4.2).
//!
//! **What must not be assumed here or by the callers**, because a pipe is not a socket:
//! - There are no timeouts. A pipe refuses them, so none is ever set: a deadline is another
//!   thread that calls [`Conn::interrupt`].
//! - A connection is one handle, shared and never cloned. One thread may read while another
//!   writes, on every system, which is what the two threads of a connection do. Two threads
//!   that read, or two that write, would mix their frames.
//! - An interrupt does not empty the connection: what had arrived before it may still be read.
//! - Nothing ends a blocked [`Listener::accept`] from outside; the daemon wakes its own by
//!   connecting to itself.
//! - A connection that is dropped with bytes it did not read may end the other side with an
//!   error and not with end-of-file.

use crate::platform;
use interprocess::local_socket::traits::{Listener as _, Stream as _};
use interprocess::local_socket::{self, GenericFilePath, ListenerNonblockingMode, ToFsName};
use std::fmt;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::Arc;

/// Where the daemon takes connections.
#[derive(Debug)]
pub struct Listener(local_socket::Listener);

impl Listener {
    /// Listens at `path`, for this user only. It fails when anything is there already, and the
    /// file stays when the listener is dropped: the daemon removes it, on its way out and, when
    /// one was left behind, before it binds (spec §4.3).
    pub fn bind(path: &Path) -> io::Result<Listener> {
        platform::bind_listener(path).map(Listener)
    }

    /// Waits for the next client. Whose process it is, is asked with [`Conn::peer_is_me`].
    pub fn accept(&self) -> io::Result<Conn> {
        self.0.accept().map(Conn::new)
    }

    /// A client that has connected already, or `None`: does not wait for one. For a daemon that takes
    /// no more, since afterwards `accept` does not wait either.
    pub fn accept_waiting(&self) -> Option<Conn> {
        self.0.set_nonblocking(ListenerNonblockingMode::Accept).ok()?;
        self.accept().ok()
    }
}

/// Why there is no connection to a daemon.
#[derive(Debug)]
pub enum ConnectError {
    /// No daemon listens at the path, or not yet: one can be started. Its text does not say where that
    /// is, which a user has to be told: what they read is [`crate::runtime::no_daemon`].
    NotThere,
    /// Anything else, with the path in its text. Starting a daemon would not help.
    Other(io::Error),
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectError::NotThere => f.write_str("no daemon is listening"),
            ConnectError::Other(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for ConnectError {}

/// One end of a connection. Cloning it gives another handle on the same end, for the other
/// thread that serves it; the connection closes when the last one is dropped.
///
/// `&Conn` reads and writes, so `read_frame(&conn, ..)` and `write_frame(&conn, ..)` work on a
/// handle that is only borrowed.
#[derive(Debug, Clone)]
pub struct Conn(Arc<local_socket::Stream>);

impl Conn {
    fn new(stream: local_socket::Stream) -> Conn {
        Conn(Arc::new(stream))
    }

    /// Connects to the daemon that listens at `path`.
    pub fn connect(path: &Path) -> Result<Conn, ConnectError> {
        path.to_fs_name::<GenericFilePath>()
            .and_then(local_socket::Stream::connect)
            .map(Conn::new)
            .map_err(|e| {
                if platform::nobody_listens(path, &e) {
                    ConnectError::NotThere
                } else {
                    let text = format!("cannot connect to {}: {e}", path.display());
                    ConnectError::Other(io::Error::new(e.kind(), text))
                }
            })
    }

    /// Whether the process at the other end belongs to this user. When it does not, the
    /// connection is to be dropped before anything is read or sent (spec §4.2).
    pub fn peer_is_me(&self) -> bool {
        platform::peer_is_me(&self.0)
    }

    /// The process at the other end, for a user who has to end it. `None` where the system does not say.
    pub fn peer_pid(&self) -> Option<u32> {
        platform::peer_pid(&self.0)
    }

    /// Ends what the threads of this connection do with it, whichever handle they hold: a
    /// blocked read or write returns, and the next one fails or finds the end.
    pub fn interrupt(&self) {
        platform::interrupt(&self.0);
    }

    /// How many handles on this connection there are. A test sees by it whether the threads of a
    /// link have ended: each holds one until it returns.
    #[cfg(test)]
    pub(crate) fn handles(&self) -> usize {
        Arc::strong_count(&self.0)
    }
}

impl Read for &Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&*self.0).read(buf)
    }
}

impl Write for &Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&*self.0).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::testing::{Endpoint, TempDir, endpoint, in_thread, mode_of, set_mode};
    use crate::proto::{FRAME_MAX, FrameError, decode, read_frame, write_frame};
    use std::time::{Duration, Instant};

    /// How long something that must happen may take on a loaded machine.
    const SOON: Duration = Duration::from_secs(10);

    /// The two ends of a connection: the client's, then the daemon's.
    fn pair() -> (Conn, Conn) {
        let at = endpoint();
        let listener = Listener::bind(at.path()).unwrap();
        let client = Conn::connect(at.path()).unwrap();
        (client, listener.accept().unwrap())
    }

    /// The next message on `conn`, waited for with a limit.
    fn next(conn: &Conn) -> Result<String, FrameError> {
        let conn = conn.clone();
        in_thread(move || decode(&read_frame(&conn, FRAME_MAX)?))
            .recv_timeout(SOON)
            .expect("the read returns")
    }

    #[test]
    fn a_frame_crosses_the_socket() {
        let (client, daemon) = pair();
        // More than a socket buffer holds: both directions must move at the same time.
        let [up, down] = ["u", "d"].map(|s| s.repeat(4 << 20));
        let write = |conn: &Conn, msg: &String| {
            let (conn, msg) = (conn.clone(), msg.clone());
            in_thread(move || write_frame(&conn, &msg))
        };
        let sent = [write(&client, &up), write(&daemon, &down)];
        // While the client reads, its own write is still stuck: nobody reads the other end yet.
        assert!(next(&client).unwrap() == down);
        assert!(next(&daemon).unwrap() == up);
        for sent in sent {
            sent.recv_timeout(SOON).expect("the write returns").unwrap();
        }
    }

    #[test]
    fn the_two_threads_of_a_connection_do_not_wait_for_each_other() {
        let (client, daemon) = pair();
        let reader = client.clone();
        let read = in_thread(move || read_frame(&reader, FRAME_MAX));
        assert!(read.recv_timeout(Duration::from_millis(50)).is_err(), "it blocks");
        write_frame(&client, &"question").unwrap();
        assert_eq!(next(&daemon).unwrap(), "question");
        write_frame(&daemon, &"answer").unwrap();
        let body = read.recv_timeout(SOON).expect("the read returns").unwrap();
        assert_eq!(decode::<String>(&body).unwrap(), "answer");
    }

    /// Connects until the answer is something else than a connection: a program another test is
    /// starting holds a copy of a dropped listener for a moment.
    fn refused(at: &Endpoint) -> ConnectError {
        let end = Instant::now() + SOON;
        loop {
            match Conn::connect(at.path()) {
                Err(e) => return e,
                Ok(_) => assert!(Instant::now() < end, "something still listens"),
            }
            std::thread::yield_now();
        }
    }

    #[test]
    fn not_there_yet_is_told_from_an_error() {
        let at = endpoint();
        let nothing = Conn::connect(at.path()).unwrap_err();
        assert!(matches!(nothing, ConnectError::NotThere), "{nothing:?}");
        let no_directory = Conn::connect(&at.path().join("none/sock")).unwrap_err();
        drop(Listener::bind(at.path()).unwrap());
        assert!(at.path().exists());
        let left_behind = refused(&at);
        assert!(matches!(left_behind, ConnectError::NotThere), "{left_behind:?}");
        assert!(matches!(no_directory, ConnectError::NotThere), "{no_directory:?}");
    }

    #[test]
    fn a_path_no_daemon_can_be_at_is_an_error() {
        let dir = TempDir::new("no-socket");
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        let mut paths = vec![file.clone(), file.join("sock"), dir.path().to_path_buf()];
        if mode_of(&locked).is_some() {
            paths.push(locked.join("sock"));
        }
        set_mode(&locked, 0).unwrap();
        let answers: Vec<_> = paths.iter().map(|path| Conn::connect(path)).collect();
        set_mode(&locked, 0o700).unwrap();
        for (path, answer) in paths.iter().zip(answers) {
            let path = path.display().to_string();
            match answer {
                Err(ConnectError::Other(e)) => assert!(e.to_string().contains(&path), "{e}"),
                other => panic!("{path}: {other:?}"),
            }
        }
    }

    #[test]
    fn dropping_every_handle_closes_the_connection() {
        let (client, daemon) = pair();
        let other = client.clone();
        drop(client);
        write_frame(&other, &"still open").unwrap();
        assert_eq!(next(&daemon).unwrap(), "still open");
        drop(other);
        let end = next(&daemon);
        assert!(matches!(end, Err(FrameError::Closed)), "{end:?}");
    }

    #[test]
    fn interrupting_one_handle_ends_the_read_of_another() {
        let (client, daemon) = pair();
        let reader = daemon.clone();
        let read = in_thread(move || read_frame(&reader, FRAME_MAX));
        assert!(read.recv_timeout(Duration::from_millis(50)).is_err(), "it blocks");
        daemon.interrupt();
        assert!(read.recv_timeout(SOON).expect("the read returns").is_err());
        // The other side finds the connection closed, though no handle was dropped.
        assert!(next(&client).is_err());
    }

    #[test]
    fn both_ends_are_the_same_user() {
        let (client, daemon) = pair();
        assert!(client.peer_is_me());
        assert!(daemon.peer_is_me());
        // This test is both of them.
        let me = platform::has_process_table().then(std::process::id);
        assert_eq!((client.peer_pid(), daemon.peer_pid()), (me, me));
    }
}
