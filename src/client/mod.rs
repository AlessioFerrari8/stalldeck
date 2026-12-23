//! The client's side of the daemon: the connection to it and a copy of what it has (spec §4.4, §4.5).
//!
//! The two are kept apart. A [`Link`] is threads and a socket, and knows nothing of what the messages
//! mean. A [`Remote`] is data: it takes what the link brings, one thing at a time, and says what the
//! deck has to react to. So all that is drawn can be tested without a socket, and all that can go wrong
//! with one without a screen.

mod attach;
mod link;
mod remote;

#[cfg(test)]
mod tests;

pub use attach::attach;
pub(crate) use link::AHEAD;
pub use link::{Link, Opened, fits, no_answer};
pub use remote::{Effect, Picture, Remote, RemotePane};

use crate::proto::{DaemonMsg, PaneId};
use std::fmt;

/// What comes from the daemon after `Welcome`.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Msg(DaemonMsg),
    /// A picture of this pane that cannot be decoded. The connection is still good, and the picture can
    /// be sent again.
    BrokenFrame(PaneId),
    /// The connection is over. The last thing that comes, and it comes once.
    End(End),
}

/// How a connection ended. Its text is for the user to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// The daemon said goodbye, and why.
    Bye(String),
    /// It is gone without a word, or dropped this client.
    Closed,
    /// It sent what is no message. Nothing after that can be trusted.
    Broken,
}

impl fmt::Display for End {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            End::Bye(reason) => f.write_str(reason),
            End::Closed => f.write_str("the daemon closed the connection"),
            End::Broken => f.write_str("the daemon sent something that this stalldeck cannot read"),
        }
    }
}
