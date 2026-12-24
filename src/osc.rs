//! The escape sequences of a program's output that stalldeck acts on itself (spec §3.4): the emulator it uses
//! drops them without a word.
//!
//! The scan reads beside the parser and in step with it: it says where each sequence ends, so that what
//! stalldeck answers goes out at its place among the parser's own replies. It keeps nothing of the sequences it
//! is not after, and no more than [`SEQUENCE_MAX`] bytes of one it is. It also counts every `OSC`, for the
//! parser keeps the whole of one until it ends: past [`PARSER_MAX`] the parser is to be given no more of it.

/// The longest sequence that is read, from `ESC ]` to what ends it: the limit of `OSC 7501`, taken for the
/// others too. A longer one is dropped whole.
pub const SEQUENCE_MAX: usize = 4096;

/// The most of one `OSC`, of any number, that the parser is given: room for the largest clipboard that is
/// taken, which is 64 KiB and a third more in base64.
pub const PARSER_MAX: usize = 128 * 1024;

/// The `OSC` numbers that are read: a program's state (`7501`), its notifications (`9`, `99`, `777`) and the
/// start of a shell's prompt (`133`).
const CODES: [u16; 5] = [9, 99, 133, 777, 7501];

/// What ended where [`Scanner::step`] stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// An `OSC` of one of [`CODES`]: its number, what follows the first `;`, and whether `BEL` ended it.
    Osc { code: u16, body: Vec<u8>, bel: bool },
    /// `ESC c`, a full reset of the terminal.
    Reset,
    /// An `OSC` has gone past [`PARSER_MAX`]: what comes of it until [`Found::Resume`] is not for the parser.
    /// Says whether it is one that sets the clipboard.
    Overlong { clipboard: bool },
    /// That string has ended, with the bytes read so far. With `escape` it was an `ESC`, which the parser has
    /// not had and which starts what comes next.
    Resume { escape: bool },
}

/// Follows a program's output across reads.
#[derive(Default)]
pub struct Scanner {
    state: State,
    /// Of an `OSC` that may be one of ours: what has come of it, without `ESC ]`.
    held: Vec<u8>,
    /// Bytes of the `OSC` under way, and whether it sets the clipboard.
    length: usize,
    clipboard: bool,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    /// After `ESC`.
    Escape,
    /// After `ESC` and an intermediate byte: the next final byte ends a sequence that is none of ours.
    Intermediate,
    /// In an `OSC` that is held.
    Osc,
    /// In an `OSC` that is not ours, or too long.
    Ignored,
    /// After an `ESC` within an `OSC`, which is held or not.
    OscEscape { held: bool },
    /// In an `OSC` that the parser has been made to give up.
    Overlong,
}

const BEL: u8 = 0x07;
const CAN: u8 = 0x18;
const SUB: u8 = 0x1a;
const ESC: u8 = 0x1b;

impl Scanner {
    /// Whether the next bytes belong to a string that the parser is not to be given.
    pub fn skipping(&self) -> bool {
        self.state == State::Overlong
    }

    /// Reads `bytes` up to the end of the first sequence of interest. Returns how many bytes were read, and what
    /// ended there: all of them and `None` when nothing did.
    pub fn step(&mut self, bytes: &[u8]) -> (usize, Option<Found>) {
        let mut at = 0;
        while at < bytes.len() {
            if self.state == State::Ground {
                // Nearly all of the output is here: on to the next escape.
                let Some(escape) = bytes[at..].iter().position(|&b| b == ESC) else {
                    break;
                };
                (at, self.state) = (at + escape + 1, State::Escape);
                continue;
            }
            let byte = bytes[at];
            at += 1;
            if let Some(found) = self.byte(byte) {
                return (at, Some(found));
            }
        }
        (bytes.len(), None)
    }

    /// One byte that is not plain output, read as the parser beside reads it.
    fn byte(&mut self, byte: u8) -> Option<Found> {
        if matches!(self.state, State::Osc | State::Ignored) && !matches!(byte, BEL | CAN | SUB | ESC) {
            self.length += 1;
            if self.length > PARSER_MAX {
                self.drop_held(State::Overlong);
                return Some(Found::Overlong {
                    clipboard: self.clipboard,
                });
            }
        }
        match (self.state, byte) {
            (State::Ground, _) => {}
            (State::Overlong, BEL | CAN | SUB) => {
                self.state = State::Ground;
                return Some(Found::Resume { escape: false });
            }
            (State::Overlong, ESC) => {
                self.state = State::Escape;
                return Some(Found::Resume { escape: true });
            }
            (State::Overlong, _) => {}
            (_, CAN | SUB) => self.drop_held(State::Ground),
            (State::Escape, b']') => {
                (self.length, self.clipboard) = (0, false);
                self.drop_held(State::Osc);
            }
            (State::Escape, b'c') => {
                self.state = State::Ground;
                return Some(Found::Reset);
            }
            (State::Escape | State::Intermediate, 0x20..=0x2f) => self.state = State::Intermediate,
            (State::Escape | State::Intermediate, ESC) => self.state = State::Escape,
            // A control within a sequence is carried out, and the sequence goes on. What the parser does not know
            // there, `DEL` and all that is not ASCII, it passes over.
            (State::Escape | State::Intermediate, 0..=0x1f | 0x7f..) => {}
            (State::Escape | State::Intermediate, _) => self.state = State::Ground,
            (State::Osc, BEL) => return self.end(true),
            (State::Ignored, BEL) => self.drop_held(State::Ground),
            (State::Osc, ESC) => self.state = State::OscEscape { held: true },
            (State::Ignored, ESC) => self.state = State::OscEscape { held: false },
            (State::Osc, 0..=0x1f) | (State::Ignored, _) => {}
            (State::Osc, _) => self.hold(byte),
            (State::OscEscape { held: true }, b'\\') => return self.end(false),
            (State::OscEscape { held: false }, b'\\') => self.drop_held(State::Ground),
            // Not `ST`: the string is over, and this escape starts something else.
            (State::OscEscape { .. }, _) => {
                self.drop_held(State::Escape);
                return self.byte(byte);
            }
        }
        None
    }

    /// Keeps a byte of an `OSC`, while it can still be one of ours.
    fn hold(&mut self, byte: u8) {
        if byte == b';' && !self.held.contains(&b';') && code(&self.held).is_none() {
            self.clipboard = self.held == b"52";
            return self.drop_held(State::Ignored);
        }
        // With `ESC ]` and what ends it.
        if self.held.len() + 3 > SEQUENCE_MAX {
            return self.drop_held(State::Ignored);
        }
        self.held.push(byte);
    }

    fn end(&mut self, bel: bool) -> Option<Found> {
        let whole = self.held.len() + if bel { 3 } else { 4 };
        let found = (whole <= SEQUENCE_MAX).then_some(()).and_then(|()| {
            let split = self.held.iter().position(|&b| b == b';')?;
            let (number, body) = self.held.split_at(split);
            Some(Found::Osc {
                code: code(number)?,
                body: body[1..].to_vec(),
                bel,
            })
        });
        self.drop_held(State::Ground);
        found
    }

    fn drop_held(&mut self, then: State) {
        self.held.clear();
        self.state = then;
    }
}

/// The number of an `OSC`, when it is one that is read.
fn code(number: &[u8]) -> Option<u16> {
    let code = std::str::from_utf8(number).ok()?.parse().ok()?;
    CODES.contains(&code).then_some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All that is found in `bytes`, fed in pieces of `step` bytes.
    fn found(scanner: &mut Scanner, bytes: &[u8], step: usize) -> Vec<Found> {
        let mut all = Vec::new();
        for mut piece in bytes.chunks(step) {
            while !piece.is_empty() {
                let (read, found) = scanner.step(piece);
                all.extend(found);
                piece = &piece[read..];
            }
        }
        all
    }

    fn osc(code: u16, body: &str, bel: bool) -> Found {
        Found::Osc {
            code,
            body: body.into(),
            bel,
        }
    }

    #[test]
    fn a_report_is_found_whether_st_or_bel_ends_it() {
        let bytes = b"a\x1b]7501;state=idle\x1b\\b\x1b]9;done\x07c";
        let want = [osc(7501, "state=idle", false), osc(9, "done", true)];
        assert_eq!(found(&mut Scanner::default(), bytes, bytes.len()), want);
        // It stops right after what ended, for the parser to be given no more than that first.
        let mut scanner = Scanner::default();
        let (read, first) = scanner.step(bytes);
        assert_eq!((&bytes[..read], first), (&bytes[..20], Some(want[0].clone())));
    }

    #[test]
    fn a_sequence_cut_between_two_reads_is_found() {
        let bytes = b"\x1b]777;notify;t;b\x1b\\\x1bc\x1b]133;A\x07";
        let want = [osc(777, "notify;t;b", false), Found::Reset, osc(133, "A", true)];
        for step in 1..6 {
            assert_eq!(found(&mut Scanner::default(), bytes, step), want, "in pieces of {step}");
        }
    }

    #[test]
    fn other_sequences_are_passed_over() {
        let bytes =
            b"\x1b]0;title\x07\x1b]52;c;aGk=\x07\x1b]8;;http://x\x1b\\\x1b[31mred\x1b(c\x1b]104\x07\x1b]99999;x\x07";
        assert_eq!(found(&mut Scanner::default(), bytes, bytes.len()), []);
    }

    #[test]
    fn a_cancelled_sequence_is_dropped_and_the_next_one_found() {
        for cancelled in [
            &b"\x1b]9;one\x18"[..],
            b"\x1b]9;one\x1a",
            // An escape that is not `ST` ends the string, and starts what it starts.
            b"\x1b]9;one\x1b[0m",
            b"\x1b]9;one",
        ] {
            let mut bytes = cancelled.to_vec();
            bytes.extend(b"\x1b]9;two\x07");
            let got = found(&mut Scanner::default(), &bytes, bytes.len());
            assert_eq!(got, [osc(9, "two", true)], "{cancelled:?}");
        }
    }

    #[test]
    fn a_sequence_over_the_limit_is_dropped_whole() {
        let sequence = |len: usize| format!("\x1b]9;{}\x07", "x".repeat(len - 5));
        let longest = sequence(SEQUENCE_MAX);
        let got = found(&mut Scanner::default(), longest.as_bytes(), 7);
        assert!(matches!(got[..], [Found::Osc { ref body, .. }] if body.len() == SEQUENCE_MAX - 5));
        let mut scanner = Scanner::default();
        assert_eq!(found(&mut scanner, sequence(SEQUENCE_MAX + 1).as_bytes(), 7), []);
        assert_eq!(found(&mut scanner, b"\x1b]9;next\x07", 7), [osc(9, "next", true)]);
    }

    #[test]
    fn a_string_past_what_the_parser_may_hold_is_given_up_and_its_end_told() {
        for (number, clipboard) in [("52", true), ("0", false), ("7501", false)] {
            let mut bytes = format!("\x1b]{number};").into_bytes();
            bytes.resize(bytes.len() + 2 * PARSER_MAX, b'x');
            bytes.extend(b"\x07\x1b]9;next\x07\x1b]0;");
            bytes.resize(bytes.len() + 2 * PARSER_MAX, b'x');
            bytes.extend(b"\x1b\\");
            let want = [
                Found::Overlong { clipboard },
                Found::Resume { escape: false },
                osc(9, "next", true),
                Found::Overlong { clipboard: false },
                Found::Resume { escape: true },
            ];
            assert_eq!(found(&mut Scanner::default(), &bytes, 4096), want, "{number}");
        }
    }

    #[test]
    fn what_the_parser_ignores_after_an_escape_is_ignored_here_too() {
        // Or a string could begin that nobody counts.
        for bytes in [&b"\x1b\x7f]9;x\x07"[..], b"\x1b\xc3\xa9]9;x\x07"] {
            assert_eq!(
                found(&mut Scanner::default(), bytes, 1),
                [osc(9, "x", true)],
                "{bytes:?}"
            );
        }
    }

    #[test]
    fn a_string_that_never_ends_takes_no_more_room_than_the_limit() {
        let mut scanner = Scanner::default();
        scanner.step(b"\x1b]9;");
        for _ in 0..100 {
            scanner.step(&[b'x'; 4096]);
        }
        assert!(
            scanner.held.capacity() <= 2 * SEQUENCE_MAX,
            "{}",
            scanner.held.capacity()
        );
    }
}
