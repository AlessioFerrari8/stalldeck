//! What the daemon has to say about itself.

use std::io::ErrorKind;

/// Something for the daemon's log (spec §4.1). It is made of fixed words and numbers alone, so that
/// nothing a program printed, and nothing a client sent, can get into the log through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
}

/// Why the daemon closed a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
