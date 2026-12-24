//! The notifications a program asks its terminal to raise (spec §3.4): `OSC 9` (iTerm2's), `OSC 777;notify`
//! (urxvt's) and `OSC 99` (kitty's, <https://sw.kovidgoyal.net/kitty/desktop-notifications/>). Each becomes an
//! alert of its pane. Untrusted like all output: bounded, and shown as [`shown`] shows a text.

use crate::reported::{base64, shown};

/// The longest title and body of a notification, in characters.
const TITLE_MAX: usize = 80;
const BODY_MAX: usize = 200;
/// What is held of a notification that `OSC 99` sends in pieces, in bytes for each of its two texts, and how
/// many can be on their way at once.
const PIECES_MAX: usize = 2048;
const PENDING_MAX: usize = 4;
/// The longest id of one, in bytes.
const ID_MAX: usize = 64;

/// One notification. The title is empty where the sequence has none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub title: String,
    pub body: String,
}

#[derive(Debug, Default)]
pub struct Notices {
    /// Of `OSC 99`: the id, the title and the body so far of those that are not complete, the oldest first.
    pending: Vec<(String, Vec<u8>, Vec<u8>)>,
}

impl Notices {
    /// Takes an `OSC` of number `code` with what follows its `;`. The notification it completes, if one.
    pub fn take(&mut self, code: u16, body: &[u8]) -> Option<Note> {
        let text = String::from_utf8_lossy(body);
        match code {
            9 => {
                // ConEmu gives the same number to commands of its own, each a number before the next `;`.
                let first = text.split(';').next().unwrap_or_default();
                let command = !first.is_empty() && first.bytes().all(|b| b.is_ascii_digit());
                (!command).then(|| note("", &text)).flatten()
            }
            777 => {
                let mut fields = text.strip_prefix("notify;")?.splitn(2, ';');
                note(fields.next()?, fields.next().unwrap_or_default())
            }
            99 => self.piece(body),
            _ => None,
        }
    }

    /// One `OSC 99`: `metadata;payload`, the metadata `key=value` pairs with `:` between them.
    fn piece(&mut self, body: &[u8]) -> Option<Note> {
        let at = body.iter().position(|&b| b == b';')?;
        let (metadata, payload) = (&body[..at], &body[at + 1..]);
        let (mut id, mut kind, mut done, mut encoded) = ("", "title", true, false);
        for pair in std::str::from_utf8(metadata).ok()?.split(':') {
            match pair.split_once('=') {
                Some(("i", value)) if value.len() <= ID_MAX => id = value,
                Some(("p", value)) => kind = value,
                Some(("d", value)) => done = value != "0",
                Some(("e", value)) => encoded = value == "1",
                _ => {}
            }
        }
        // Asking, closing and asking what is still shown are not notifying.
        if matches!(kind, "?" | "close" | "alive") {
            return None;
        }
        let payload = match encoded {
            true => base64(payload),
            false => Some(payload.to_vec()),
        };
        // Buttons, an icon and the rest say nothing that is shown, but can be the last piece.
        let words = payload.filter(|_| matches!(kind, "title" | "body"));
        let at = match self.pending.iter().position(|(other, ..)| other == id) {
            Some(at) => at,
            None if words.is_none() => return None,
            None => {
                if self.pending.len() == PENDING_MAX {
                    self.pending.remove(0);
                }
                self.pending.push((id.to_string(), Vec::new(), Vec::new()));
                self.pending.len() - 1
            }
        };
        if let Some(words) = words {
            let (_, title, body) = &mut self.pending[at];
            let text = if kind == "title" { title } else { body };
            let room = PIECES_MAX.saturating_sub(text.len()).min(words.len());
            text.extend_from_slice(&words[..room]);
        }
        if !done {
            return None;
        }
        let (_, title, body) = self.pending.remove(at);
        note(&String::from_utf8_lossy(&title), &String::from_utf8_lossy(&body))
    }
}

/// `None` when there is nothing to show of either.
fn note(title: &str, body: &str) -> Option<Note> {
    let note = Note {
        title: shown(title, TITLE_MAX),
        body: shown(body, BODY_MAX),
    };
    (!note.title.is_empty() || !note.body.is_empty()).then_some(note)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reported::tests::encode;

    fn note(title: &str, body: &str) -> Option<Note> {
        Some(Note {
            title: title.into(),
            body: body.into(),
        })
    }

    fn one(code: u16, body: &str) -> Option<Note> {
        Notices::default().take(code, body.as_bytes())
    }

    #[test]
    fn osc_9_is_a_notification_unless_it_is_one_of_conemus_commands() {
        assert_eq!(one(9, "build done; 3 warnings"), note("", "build done; 3 warnings"));
        assert_eq!(one(9, " 3 tests failed"), note("", "3 tests failed"));
        // ConEmu's progress (4), folder (9) and the rest: a number, and `;` or nothing after it.
        for command in ["4;1;50", "4;0", "9;/home/x", "12", ""] {
            assert_eq!(one(9, command), None, "{command:?}");
        }
    }

    #[test]
    fn osc_777_is_a_notification_when_it_says_notify() {
        assert_eq!(one(777, "notify;make;done; 2s"), note("make", "done; 2s"));
        assert_eq!(one(777, "notify;make"), note("make", ""));
        assert_eq!(one(777, "precmd"), None);
        assert_eq!(one(777, "notify;;"), None, "nothing to say");
    }

    #[test]
    fn osc_99_comes_whole_or_in_pieces() {
        assert_eq!(one(99, ";Hello"), note("Hello", ""));
        assert_eq!(one(99, "i=1:p=body;there"), note("", "there"));
        let encoded = format!("e=1;{}", encode(b"Hi\nall"));
        assert_eq!(one(99, &encoded), note("Hi all", ""));
        let mut notices = Notices::default();
        assert_eq!(notices.take(99, b"i=1:d=0;Build "), None);
        assert_eq!(notices.take(99, b"i=2:d=0;Other"), None);
        assert_eq!(notices.take(99, b"i=1:d=0;done"), None);
        assert_eq!(notices.take(99, b"i=1:p=body;in 3s"), note("Build done", "in 3s"));
        // A last piece that is nothing to show still completes it.
        assert_eq!(notices.take(99, b"i=2:p=icon:e=1;aGk="), note("Other", ""));
    }

    #[test]
    fn what_osc_99_asks_besides_is_no_notification() {
        for body in [
            "i=q:p=?;",
            "i=1:p=close;",
            "i=1:p=alive;",
            "p=buttons;Yes",
            "e=1;!!!",
            "no payload",
            ";",
        ] {
            assert_eq!(one(99, body), None, "{body:?}");
        }
    }

    #[test]
    fn a_notification_is_bounded_and_cannot_write_what_it_likes() {
        let long = "x".repeat(4000);
        let got = one(777, &format!("notify;{long};{long}\u{202e}")).unwrap();
        assert_eq!(
            (got.title.chars().count(), got.body.chars().count()),
            (TITLE_MAX, BODY_MAX)
        );
        let mut notices = Notices::default();
        for id in 0..100 {
            for _ in 0..10 {
                let piece = format!("i={id}:d=0;{long}");
                assert_eq!(notices.take(99, piece.as_bytes()), None);
            }
        }
        assert_eq!(notices.pending.len(), PENDING_MAX);
        assert!(notices.pending.iter().all(|(_, title, _)| title.len() <= PIECES_MAX));
        assert_eq!(one(9, "a\u{7}b\u{9b}c"), note("", "a b c"));
    }
}
