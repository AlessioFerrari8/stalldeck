//! What the daemon has to say about itself.

use std::fmt;
use std::io::ErrorKind;

/// Something for the daemon's log (spec §4.1). It is made of fixed words and numbers alone, so that
/// nothing a program printed, and nothing a client sent, can get into the log through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Report {
    /// A thread panicked with the Hub locked, and the state was taken as it was left.
    LockRecovered,
    /// A round of the keeper panicked. The next one is made as usual.
    KeeperPanicked,
    /// The daemon closed the connection of a client. One that left by itself is not told.
    ClientDropped { client: u64, why: Why },
    /// A message did not fit a frame. The client did not get it, or got an error in place of an
    /// answer.
    MessageSkipped { client: u64, message: &'static str },
    /// No connection could be taken. Told once, however long it goes on.
    AcceptFailed(ErrorKind),
    /// Threads that had not ended when the daemon had, and were left behind.
    ThreadsLeft(usize),
    /// Programs that had not ended when the daemon had, although they were killed.
    ProgramsLeft(usize),
    /// What is kept of the panes on disk could not be written: `last`, or the list of the programs.
    NotKept(ErrorKind),
    /// The daemon has ended. The last report, but for those of threads that were left behind.
    Ended,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Report::LockRecovered => f.write_str("a thread panicked with the Hub locked, which goes on as it was left"),
            Report::KeeperPanicked => f.write_str("a round of the keeper panicked"),
            Report::ClientDropped { client, why } => write!(f, "client {client} was dropped: {why}"),
            Report::MessageSkipped { client, message } => {
                write!(f, "a message to client {client} was too large to be sent: {message}")
            }
            Report::AcceptFailed(kind) => write!(f, "no connection can be taken: {kind}"),
            Report::ThreadsLeft(left) => write!(f, "threads left behind at the end: {left}"),
            Report::ProgramsLeft(left) => write!(f, "programs that do not end though they were killed: {left}"),
            Report::NotKept(kind) => write!(f, "the state of the panes could not be written: {kind}"),
            Report::Ended => f.write_str("the daemon has ended"),
        }
    }
}

/// Why the daemon closed a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Why {
    /// It is another user's.
    NotThisUser,
    /// Too many others had not said who they are either.
    TooManySilent,
    /// It did not say who it is in time.
    Silent,
    /// It speaks another major version of the protocol.
    OtherProtocol,
    /// It sent something that is no message.
    BadMessage,
    /// Too much waited for it to read.
    TooSlow,
    /// Serving it panicked.
    Panicked,
    /// The system gave no thread to serve it with.
    NoThread,
}

impl fmt::Display for Why {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Why::NotThisUser => "it is another user's",
            Why::TooManySilent => "too many others had not said who they are",
            Why::Silent => "it did not say who it is",
            Why::OtherProtocol => "it speaks another version of the protocol",
            Why::BadMessage => "it sent something that is no message",
            Why::TooSlow => "it did not read what it was sent",
            Why::Panicked => "serving it panicked",
            Why::NoThread => "there was no thread to serve it with",
        })
    }
}
