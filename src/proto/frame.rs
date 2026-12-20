//! How messages are cut out of a stream of bytes.
//!
//! A frame is the length of its body as a big-endian `u32`, then the body: one message encoded
//! with postcard (spec §4.4). The functions here work on any reader and writer, so the local
//! endpoint of each system and the pipes of the tests share them.

use postcard::ser_flavors::Size;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fmt;
use std::io::{self, Read, Write};

/// The largest body taken before `Welcome` has gone out: a peer that has not said who it is
/// cannot make the daemon hold big buffers.
pub const PRE_WELCOME_MAX: usize = 64 << 10;
/// The largest body either side sends or takes.
pub const FRAME_MAX: usize = 16 << 20;

/// The length in front of a body.
const HEADER: usize = size_of::<u32>();
/// How much of a body is made room for at a time.
const PIECE: usize = 64 << 10;

/// Why a frame was not read or written.
///
/// Only `Closed`, `Truncated`, `TooLarge` and `Io` come out of [`read_frame`], and all four end
/// the connection: there is no telling where the next frame starts. [`write_frame`] has written
/// nothing when it answers `TooLarge` or `Encode`, so the connection is still good.
#[derive(Debug)]
pub enum FrameError {
    /// The peer closed between two frames: how every connection ends, nothing to report.
    Closed,
    /// The peer stopped in the middle of a frame.
    Truncated,
    /// The body is, or would be, longer than the limit.
    TooLarge,
    /// The body is not the message that was expected.
    Decode(postcard::Error),
    /// The message has no encoding.
    Encode(postcard::Error),
    Io(io::Error),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            FrameError::Closed => "the other side closed the connection",
            FrameError::Truncated => "the connection ended in the middle of a message",
            FrameError::TooLarge => "the message is larger than the protocol allows",
            FrameError::Decode(_) => "the other side sent a message that cannot be read",
            FrameError::Encode(_) => "the message cannot be encoded",
            FrameError::Io(_) => "the connection failed",
        })
    }
}

impl std::error::Error for FrameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FrameError::Closed | FrameError::Truncated | FrameError::TooLarge => None,
            FrameError::Decode(e) | FrameError::Encode(e) => Some(e),
            FrameError::Io(e) => Some(e),
        }
    }
}

/// Reads one frame and returns its body, for [`decode`]. A frame that announces more than `max`
/// bytes is refused on its length alone.
pub fn read_frame(r: impl Read, max: usize) -> Result<Vec<u8>, FrameError> {
    let mut body = Vec::new();
    read_frame_into(r, max, &mut body)?;
    Ok(body)
}

/// [`read_frame`] into a buffer of the caller, which still has it when the read fails: the tests
/// look at how much room was made.
fn read_frame_into(mut r: impl Read, max: usize, body: &mut Vec<u8>) -> Result<(), FrameError> {
    let len = read_length(&mut r)?;
    if len > max {
        return Err(FrameError::TooLarge);
    }
    read_body(r, len, body)
}

/// The length in front of the next body. Not `read_exact`, which reports a peer that closed
/// between two frames and one that stopped inside the length as the same error.
fn read_length(mut r: impl Read) -> Result<usize, FrameError> {
    let mut header = [0; HEADER];
    let mut got = 0;
    while got < HEADER {
        match r.read(&mut header[got..]) {
            Ok(0) if got == 0 => return Err(FrameError::Closed),
            Ok(0) => return Err(FrameError::Truncated),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(FrameError::Io(e)),
        }
    }
    Ok(u32::from_be_bytes(header) as usize)
}

/// Appends `len` bytes to `body`, making room for one piece at a time: the memory held follows
/// what the peer sent, not what it announced.
fn read_body(mut r: impl Read, len: usize, body: &mut Vec<u8>) -> Result<(), FrameError> {
    let mut left = len;
    while left > 0 {
        let piece = left.min(PIECE);
        body.reserve(piece);
        let got = r
            .by_ref()
            .take(piece as u64)
            .read_to_end(body)
            .map_err(FrameError::Io)?;
        if got < piece {
            return Err(FrameError::Truncated);
        }
        left -= piece;
    }
    Ok(())
}

/// Writes `msg` as one frame and flushes it. The frame is built whole and handed over in one
/// `write_all`, and nothing is written when the message is too large or cannot be encoded, so
/// the stream stays good for the next one.
///
/// The size is counted first, which costs a walk over the message and no memory, so that a
/// message over the limit is refused without being encoded.
pub fn write_frame(mut w: impl Write, msg: &impl Serialize) -> Result<(), FrameError> {
    let len = encoded_len(msg)?;
    if len > FRAME_MAX {
        return Err(FrameError::TooLarge);
    }
    let mut frame = Vec::with_capacity(HEADER + len);
    frame.extend_from_slice(&(len as u32).to_be_bytes());
    let frame = postcard::to_extend(msg, frame).map_err(FrameError::Encode)?;
    w.write_all(&frame).and_then(|()| w.flush()).map_err(FrameError::Io)
}

/// How many bytes the body of `msg` takes, whether or not that fits a frame. Nothing is encoded.
pub fn encoded_len(msg: &impl Serialize) -> Result<usize, FrameError> {
    postcard::serialize_with_flavor(msg, Size::default()).map_err(FrameError::Encode)
}

/// The message in a body. Bytes after it are ignored, as the protocol counts on (spec §4.4
/// "What may change").
pub fn decode<T: DeserializeOwned>(body: &[u8]) -> Result<T, FrameError> {
    postcard::from_bytes(body).map_err(FrameError::Decode)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, TimeZone, Utc};
    use serde::Deserialize;
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::thread;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Note {
        id: u32,
        at: DateTime<Utc>,
        text: String,
    }

    fn note(text: impl Into<String>) -> Note {
        Note {
            id: 7,
            at: Utc.with_ymd_and_hms(2026, 12, 20, 9, 30, 0).unwrap(),
            text: text.into(),
        }
    }

    /// A text that encodes to `body` bytes. postcard puts the text's length in front of it, in
    /// three bytes from 16 KiB and in four from 2 MiB.
    fn text_of_body(body: usize) -> String {
        let prefix = if body < 2 << 20 { 3 } else { 4 };
        "x".repeat(body - prefix)
    }

    /// The bytes of a frame that announces `len` bytes and carries `body`.
    fn announced(len: usize, body: &[u8]) -> Vec<u8> {
        let mut bytes = u32::try_from(len).unwrap().to_be_bytes().to_vec();
        bytes.extend_from_slice(body);
        bytes
    }

    /// Counts what a reader is asked for and what it gives.
    struct Counting<'a> {
        bytes: &'a [u8],
        given: usize,
        largest_ask: usize,
    }

    impl<'a> Counting<'a> {
        fn new(bytes: &'a [u8]) -> Counting<'a> {
            Counting {
                bytes,
                given: 0,
                largest_ask: 0,
            }
        }
    }

    impl Read for Counting<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.largest_ask = self.largest_ask.max(buf.len());
            let n = self.bytes.read(buf)?;
            self.given += n;
            Ok(n)
        }
    }

    /// Gives one byte at a time and is interrupted by a signal before each.
    struct Halting<'a> {
        bytes: &'a [u8],
        interrupted: bool,
    }

    impl Read for Halting<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.interrupted = !self.interrupted;
            if self.interrupted {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = buf.len().min(1);
            self.bytes.read(&mut buf[..n])
        }
    }

    #[test]
    fn roundtrip_over_a_pipe() {
        let (mut reader, mut writer) = io::pipe().unwrap();
        // The last one is larger than a pipe holds, so it arrives in parts.
        let sent = [note(""), note("perché 日本 🦀"), note("x".repeat(1 << 20))];
        let notes = sent.clone();
        let writing = thread::spawn(move || {
            write_frame(&mut writer, &()).unwrap();
            for note in &notes {
                write_frame(&mut writer, note).unwrap();
            }
        });
        assert_eq!(
            read_frame(&mut reader, FRAME_MAX).unwrap(),
            b"",
            "an empty body is a frame"
        );
        for note in &sent {
            let body = read_frame(&mut reader, FRAME_MAX).unwrap();
            assert_eq!(&decode::<Note>(&body).unwrap(), note);
        }
        writing.join().unwrap();
        assert!(matches!(read_frame(&mut reader, FRAME_MAX), Err(FrameError::Closed)));
    }

    #[test]
    fn a_frame_is_a_big_endian_length_and_the_body() {
        let mut wire = Vec::new();
        write_frame(&mut wire, &"hi").unwrap();
        assert_eq!(wire, [0, 0, 0, 3, 2, b'h', b'i']);
    }

    #[test]
    fn oversized_frame_is_refused() {
        let wire = announced(FRAME_MAX + 1, b"body");
        let mut reader = Counting::new(&wire);
        assert!(matches!(read_frame(&mut reader, FRAME_MAX), Err(FrameError::TooLarge)));
        assert_eq!(reader.given, 4, "the length alone decides");
        let wire = announced(u32::MAX as usize, b"");
        assert!(matches!(read_frame(&wire[..], FRAME_MAX), Err(FrameError::TooLarge)));
    }

    #[test]
    fn a_big_frame_before_welcome_is_refused() {
        let wire = announced(PRE_WELCOME_MAX + 1, &vec![0; PRE_WELCOME_MAX + 1]);
        let mut reader = Counting::new(&wire);
        assert!(matches!(
            read_frame(&mut reader, PRE_WELCOME_MAX),
            Err(FrameError::TooLarge)
        ));
        assert_eq!(reader.given, 4, "no byte of the body is read");
    }

    #[test]
    fn a_frame_of_exactly_the_limit_passes() {
        for max in [PRE_WELCOME_MAX, FRAME_MAX] {
            let text = text_of_body(max);
            let mut wire = Vec::new();
            write_frame(&mut wire, &text).unwrap();
            let body = read_frame(&wire[..], max).unwrap();
            assert_eq!(body.len(), max);
            assert!(decode::<String>(&body).unwrap() == text);
        }
    }

    #[test]
    fn a_body_is_read_in_pieces() {
        let wire = announced(8 << 20, b"then silence");
        let mut reader = Counting::new(&wire);
        assert!(matches!(read_frame(&mut reader, FRAME_MAX), Err(FrameError::Truncated)));
        assert_eq!(reader.given, wire.len());
        assert!(reader.largest_ask <= PIECE, "asked for {} bytes", reader.largest_ask);

        // The same frame again, to see what was held for it when the peer stopped.
        let mut held = Vec::new();
        assert!(matches!(
            read_frame_into(&wire[..], FRAME_MAX, &mut held),
            Err(FrameError::Truncated)
        ));
        assert!(held.capacity() <= PIECE, "held {} bytes", held.capacity());
    }

    #[test]
    fn short_and_interrupted_reads_are_put_together() {
        let mut wire = Vec::new();
        write_frame(&mut wire, &note("piece by piece")).unwrap();
        let mut reader = Halting {
            bytes: &wire,
            interrupted: false,
        };
        let body = read_frame(&mut reader, FRAME_MAX).unwrap();
        assert_eq!(decode::<Note>(&body).unwrap(), note("piece by piece"));
        assert!(matches!(read_frame(&mut reader, FRAME_MAX), Err(FrameError::Closed)));
    }

    #[test]
    fn a_frame_goes_out_in_one_write() {
        /// Records each write, and how many had been made at the last flush.
        #[derive(Default)]
        struct Recorder {
            writes: Vec<Vec<u8>>,
            flushed: usize,
        }
        impl Write for Recorder {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.writes.push(buf.to_vec());
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                self.flushed = self.writes.len();
                Ok(())
            }
        }
        let mut out = Recorder::default();
        write_frame(&mut out, &note("whole")).unwrap();
        assert_eq!(out.writes.len(), 1);
        assert_eq!(out.flushed, 1);
    }

    #[test]
    fn an_oversized_message_is_not_written() {
        let mut wire = Vec::new();
        let text = text_of_body(FRAME_MAX + 1);
        assert!(matches!(write_frame(&mut wire, &text), Err(FrameError::TooLarge)));
        // The limit is passed inside the timestamp, which postcard writes as formatted text.
        let late = (text_of_body(FRAME_MAX - 5), note("").at);
        assert!(matches!(write_frame(&mut wire, &late), Err(FrameError::TooLarge)));
        assert!(wire.is_empty());
    }

    #[test]
    fn a_message_that_cannot_be_encoded_is_not_written() {
        /// serde does not know the size of a flattened map, and postcard needs it.
        #[derive(Serialize)]
        struct Unsized {
            #[serde(flatten)]
            map: BTreeMap<String, u8>,
        }
        let mut wire = Vec::new();
        let msg = Unsized { map: BTreeMap::new() };
        let error = write_frame(&mut wire, &msg).unwrap_err();
        assert!(matches!(error, FrameError::Encode(_)));
        assert!(error.source().is_some(), "the cause is kept");
        assert!(wire.is_empty());
    }

    #[test]
    fn truncated_frame_is_an_error() {
        let mut wire = Vec::new();
        write_frame(&mut wire, &note("cut")).unwrap();
        for end in 1..wire.len() {
            let read = read_frame(&wire[..end], FRAME_MAX);
            assert!(matches!(read, Err(FrameError::Truncated)), "cut after {end} bytes");
        }
        assert!(matches!(read_frame(&wire[..0], FRAME_MAX), Err(FrameError::Closed)));
    }

    #[test]
    fn a_failing_reader_is_an_io_error() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::ErrorKind::ConnectionReset.into())
            }
        }
        let reset = |read| matches!(read, Err(FrameError::Io(e)) if e.kind() == io::ErrorKind::ConnectionReset);
        assert!(reset(read_frame(Broken, FRAME_MAX)), "in the length");
        let length = announced(10, b"abc");
        assert!(reset(read_frame(length.chain(Broken), FRAME_MAX)), "in the body");
    }

    #[test]
    fn garbage_body_is_an_error() {
        // A length that never ends, a text that claims more than there is, text that is not UTF-8.
        for garbage in [&[0xff; 12][..], &[0xff, 0xff, 0xff, 0x07, b'a'], &[2, 0xc3, 0x28]] {
            let wire = announced(garbage.len(), garbage);
            let body = read_frame(&wire[..], FRAME_MAX).unwrap();
            assert!(
                matches!(decode::<String>(&body), Err(FrameError::Decode(_))),
                "{garbage:?}"
            );
        }
    }

    #[test]
    fn bytes_after_the_value_are_ignored() {
        assert_eq!(decode::<(u8, u8)>(&[1, 2, 0xff, 0xff]).unwrap(), (1, 2));
    }
}
