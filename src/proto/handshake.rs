//! The first message each way, by which two binaries find out whether they can talk.
//!
//! Frozen, in this major and in every later one: a client and a daemon of different versions
//! exchange these before either knows the version of the other (spec §4.4 "What may change").
//! Nothing here may gain, lose or move a field or a variant. What a later version wants to say
//! goes into the messages that follow `Welcome`.

use super::frame::{FrameError, decode};
use serde::{Deserialize, Serialize};

/// Raised when a message changes in a way an older peer cannot read: the two refuse each other.
pub const PROTO_MAJOR: u16 = 2;
/// Raised when messages are added. A peer sends one of those only to a peer whose minor has it.
pub const PROTO_MINOR: u16 = 6;
/// The minor from which a daemon starts any command in a pane and asks before a layout runs one, and a client is
/// told which panes run one ([`super::DaemonMsg::Commands`], [`super::WireKind::Command`]).
pub const COMMAND_MINOR: u16 = 6;
/// The minor from which a daemon moves a pane in the list ([`super::Request::Move`]).
pub const MOVE_MINOR: u16 = 6;
/// The minor from which a client knows [`super::DaemonMsg::Unmarked`].
pub const UNMARKED_MINOR: u16 = 5;
/// The minor from which a daemon knows [`super::ClientMsg::Mark`], and answers it.
pub const MARK_MINOR: u16 = 4;
/// The minor from which a client knows [`super::DaemonMsg::Reports`].
pub const REPORT_MINOR: u16 = 3;
/// The minor from which a daemon knows [`super::ClientMsg::Wheel`].
pub const WHEEL_MINOR: u16 = 1;
/// The minor from which a client knows the limits of agy and opencode and Gemini's daily window.
pub const LIMITS_MINOR: u16 = 2;

/// The first message a client sends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// The client's [`PROTO_MAJOR`].
    pub proto: u16,
    /// The client's [`PROTO_MINOR`].
    pub minor: u16,
    /// The client's `CARGO_PKG_VERSION`.
    pub client: String,
    pub term: TermCaps,
}

/// The daemon's answer to [`Hello`], and its first message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HandshakeAnswer {
    Welcome {
        proto: u16,
        minor: u16,
        /// The daemon's `CARGO_PKG_VERSION`.
        daemon: String,
        pid: u32,
    },
    /// The daemon closes after this. `reason` is for the user to read.
    Refused { reason: String },
    /// The daemon has decided to exit: the client starts again, as if it had found none.
    Leaving,
}

/// What the client's terminal shows. `ink` and `background` are meant for the answer to a program in a pane that
/// asks its terminal for the two (`OSC 10` and `11`). A client of protocol 1.0 does not know them: it sends a fixed
/// light on dark, and a daemon of 1.0 does not use them. Whoever first sends the real ones raises [`PROTO_MINOR`],
/// and a daemon believes them only from a [`Hello`] whose `minor` is that one or later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermCaps {
    pub depth: Depth,
    /// Red, green and blue of plain text.
    pub ink: (u8, u8, u8),
    pub background: (u8, u8, u8),
}

/// How many colours a terminal shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Depth {
    Mono,
    C16,
    C256,
    True,
}

/// The major and minor version at the front of a `Hello`, whatever follows them: a client of
/// another major is told what to do even when the rest of its message cannot be read.
pub fn decode_hello_prefix(body: &[u8]) -> Result<(u16, u16), FrameError> {
    decode(body)
}

/// Whether a daemon that speaks `ours` serves a client that speaks `theirs`, as (major, minor).
/// Only the majors have to agree. The error is the `reason` of [`HandshakeAnswer::Refused`]: the
/// client shows it, so "this stalldeck" in it is the client. It has the daemon's `pid` because the
/// usual way to meet another major is an update, which replaced the program that could have
/// ended the daemon.
pub fn check_hello(ours: (u16, u16), theirs: (u16, u16), pid: u32) -> Result<(), String> {
    if ours.0 == theirs.0 {
        return Ok(());
    }
    Err(format!(
        "the running daemon speaks protocol {}.{} (stalldeck {}) and this stalldeck {}.{}: use the stalldeck \
         that started the daemon, to attach or to end the daemon with `stalldeck kill-server`; if that \
         stalldeck is gone (an update replaces it), end process {pid}, which is the daemon",
        ours.0,
        ours.1,
        env!("CARGO_PKG_VERSION"),
        theirs.0,
        theirs.1
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{PRE_WELCOME_MAX, read_frame, write_frame};
    use serde::Serialize;

    fn hello() -> Hello {
        Hello {
            proto: 1,
            minor: 0,
            client: "0.1.0".into(),
            term: TermCaps {
                depth: Depth::C256,
                ink: (230, 231, 232),
                background: (1, 2, 3),
            },
        }
    }

    /// `hello()` as a client of protocol 1.0 writes it. Frozen, see
    /// `hello_and_refused_bytes_are_frozen`.
    const HELLO: [u8; 15] = [1, 0, 5, b'0', b'.', b'1', b'.', b'0', 2, 230, 231, 232, 1, 2, 3];

    fn bytes(msg: &impl Serialize) -> Vec<u8> {
        postcard::to_stdvec(msg).unwrap()
    }

    #[test]
    fn hello_roundtrip() {
        let mut wire = Vec::new();
        write_frame(&mut wire, &hello()).unwrap();
        let body = read_frame(&wire[..], PRE_WELCOME_MAX).unwrap();
        assert_eq!(decode::<Hello>(&body).unwrap(), hello());
    }

    /// When this fails, a message has changed that binaries of different versions exchange
    /// before they know each other's version. Put the message back: correcting the bytes here
    /// instead leaves people with a daemon that no other stalldeck can talk to, or be told to
    /// end (spec §4.4 "What may change").
    #[test]
    fn hello_and_refused_bytes_are_frozen() {
        assert_eq!(bytes(&hello()), HELLO);
        // Numbers over 127 take more than one byte, the lowest seven bits first.
        let late = Hello {
            proto: 300,
            minor: 128,
            client: String::new(),
            term: hello().term,
        };
        assert_eq!(bytes(&late), [0xac, 2, 0x80, 1, 0, 2, 230, 231, 232, 1, 2, 3]);

        assert_eq!(bytes(&hello().term), [2, 230, 231, 232, 1, 2, 3]);
        assert_eq!(
            [Depth::Mono, Depth::C16, Depth::C256, Depth::True].map(|depth| bytes(&depth)),
            [[0], [1], [2], [3]]
        );

        let welcome = HandshakeAnswer::Welcome {
            proto: 1,
            minor: 0,
            daemon: "0.1.0".into(),
            pid: 4242,
        };
        let welcomed = [0, 1, 0, 5, b'0', b'.', b'1', b'.', b'0', 0x92, 0x21];
        assert_eq!(bytes(&welcome), welcomed);
        assert_eq!(decode::<HandshakeAnswer>(&welcomed).unwrap(), welcome);
        let refused = HandshakeAnswer::Refused { reason: "no".into() };
        assert_eq!(bytes(&refused), [1, 2, b'n', b'o']);
        assert_eq!(decode::<HandshakeAnswer>(&[1, 2, b'n', b'o']).unwrap(), refused);
        assert_eq!(bytes(&HandshakeAnswer::Leaving), [2]);
        assert_eq!(decode::<HandshakeAnswer>(&[2]).unwrap(), HandshakeAnswer::Leaving);
    }

    #[test]
    fn major_mismatch_is_refused_with_both_versions() {
        for theirs in [(2, 3), (0, 9)] {
            let reason = check_hello((1, 4), theirs, 4242).unwrap_err();
            let theirs = format!("{}.{}", theirs.0, theirs.1);
            for part in ["1.4", &theirs, "`stalldeck kill-server`", "end process 4242"] {
                assert!(reason.contains(part), "{part} is not in: {reason}");
            }
        }
        // Not only both numbers: which is whose.
        let reason = check_hello((1, 4), (2, 3), 4242).unwrap_err();
        assert!(reason.contains("daemon speaks protocol 1.4"), "{reason}");
        assert!(reason.contains("this stalldeck 2.3"), "{reason}");
    }

    #[test]
    fn minor_newer_is_accepted() {
        assert_eq!(check_hello((1, 0), (1, 7), 4242), Ok(()));
        assert_eq!(check_hello((1, 7), (1, 0), 4242), Ok(()), "on either side");
        assert_eq!(
            check_hello((PROTO_MAJOR, PROTO_MINOR), (PROTO_MAJOR, PROTO_MINOR), 4242),
            Ok(())
        );
    }

    #[test]
    fn the_version_is_decoded_before_the_rest() {
        // Major 2, minor 300, then what cannot be a `Hello`: a text longer than the body.
        let mut other = vec![2, 0xac, 2];
        other.extend([0xff; 12]);
        assert!(decode::<Hello>(&other).is_err(), "the rest is garbage");
        assert_eq!(decode_hello_prefix(&other).unwrap(), (2, 300));
        assert_eq!(decode_hello_prefix(&HELLO).unwrap(), (1, 0));
        for short in [&[][..], &[1], &[1, 0x80]] {
            assert!(decode_hello_prefix(short).is_err(), "{short:?}");
        }
    }

    #[test]
    fn minor_zero_client_hello_is_accepted_by_a_newer_decoder() {
        let theirs = decode_hello_prefix(&HELLO).unwrap();
        assert_eq!(check_hello((theirs.0, theirs.1 + 1), theirs, 4242), Ok(()));
        // Fails if a field was added to `Hello`: the old client has no bytes for it.
        assert_eq!(decode::<Hello>(&HELLO).unwrap(), hello());
    }
}
