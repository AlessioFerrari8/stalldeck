//! Turns key events, and the mouse wheel, into the bytes a terminal program expects.

use crate::emu::Modes;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Bytes for `key`. `app_cursor` is the program's "application cursor keys" mode (DECCKM).
pub fn encode(key: KeyEvent, app_cursor: bool) -> Vec<u8> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    // xterm modifier parameter: 1 + shift(1) + alt(2) + ctrl(4).
    let modifier = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);

    let mut out = Vec::new();
    match key.code {
        KeyCode::Char(c) => {
            if ctrl && let Some(b) = control_byte(c) {
                if alt {
                    out.push(0x1b);
                }
                out.push(b);
            } else {
                if alt {
                    out.push(0x1b);
                }
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
        }
        KeyCode::Enter => {
            if alt {
                out.push(0x1b);
            }
            out.push(b'\r');
        }
        KeyCode::Tab => out.push(b'\t'),
        KeyCode::BackTab => out.extend_from_slice(b"\x1b[Z"),
        KeyCode::Backspace => {
            if alt {
                out.push(0x1b);
            }
            out.push(if ctrl { 0x08 } else { 0x7f });
        }
        KeyCode::Esc => out.push(0x1b),
        KeyCode::Up => out = cursor(b'A', app_cursor, modifier),
        KeyCode::Down => out = cursor(b'B', app_cursor, modifier),
        KeyCode::Right => out = cursor(b'C', app_cursor, modifier),
        KeyCode::Left => out = cursor(b'D', app_cursor, modifier),
        KeyCode::Home => out = cursor(b'H', app_cursor, modifier),
        KeyCode::End => out = cursor(b'F', app_cursor, modifier),
        KeyCode::PageUp => out = tilde(5, modifier),
        KeyCode::PageDown => out = tilde(6, modifier),
        KeyCode::Insert => out = tilde(2, modifier),
        KeyCode::Delete => out = tilde(3, modifier),
        KeyCode::F(n) => out = function(n, modifier),
        _ => {}
    }
    out
}

fn control_byte(c: char) -> Option<u8> {
    match c {
        'a'..='z' => Some(c as u8 - b'a' + 1),
        'A'..='Z' => Some(c as u8 - b'A' + 1),
        '@' | ' ' | '2' => Some(0),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '7' | '/' => Some(0x1f),
        '8' => Some(0x7f),
        _ => None,
    }
}

fn cursor(final_byte: u8, app_cursor: bool, modifier: u8) -> Vec<u8> {
    if modifier > 1 {
        format!("\x1b[1;{modifier}{}", final_byte as char).into_bytes()
    } else if app_cursor {
        vec![0x1b, b'O', final_byte]
    } else {
        vec![0x1b, b'[', final_byte]
    }
}

fn tilde(code: u8, modifier: u8) -> Vec<u8> {
    if modifier > 1 {
        format!("\x1b[{code};{modifier}~").into_bytes()
    } else {
        format!("\x1b[{code}~").into_bytes()
    }
}

fn function(n: u8, modifier: u8) -> Vec<u8> {
    match n {
        1..=4 => {
            let f = b'O'; // F1-F4 are SS3 P..S
            let last = b"PQRS"[usize::from(n - 1)];
            if modifier > 1 {
                format!("\x1b[1;{modifier}{}", last as char).into_bytes()
            } else {
                vec![0x1b, f, last]
            }
        }
        5..=12 => {
            let code = [15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)];
            tilde(code, modifier)
        }
        _ => Vec::new(),
    }
}

/// The rows that a notch of the wheel stands for, where there is no program to say it to.
pub const WHEEL_ROWS: u8 = 3;

/// Bytes for a notch of the wheel at `(row, col)` of the screen, counted from 0: a mouse report for a program that
/// asked for those, arrow keys for one on the alternate screen, and `None` for any other, which has a history.
pub fn wheel(up: bool, (row, col): (u16, u16), modes: Modes) -> Option<Vec<u8>> {
    if !modes.mouse {
        let arrow = cursor(if up { b'A' } else { b'B' }, modes.application_cursor, 1);
        return modes.alternate_scroll.then(|| arrow.repeat(WHEEL_ROWS.into()));
    }
    // The wheel is buttons 4 and 5, which a report numbers from 64.
    let button = if up { 64 } else { 65 };
    let (x, y) = (u32::from(col) + 1, u32::from(row) + 1);
    if modes.mouse_sgr {
        return Some(format!("\x1b[<{button};{x};{y}M").into_bytes());
    }
    let mut report = b"\x1b[M".to_vec();
    for number in [button, x, y] {
        // Each as one character, from the space on. There is no more of them than these.
        let number = 32 + number;
        if modes.mouse_utf8 {
            let c = char::from_u32(number.min(0x7ff)).unwrap_or(' ');
            report.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
        } else {
            report.push(u8::try_from(number).unwrap_or(u8::MAX));
        }
    }
    Some(report)
}

/// What a program that asked for bracketed paste finds around a paste.
const PASTE_START: &str = "\x1b[200~";
const PASTE_END: &str = "\x1b[201~";

/// Wraps pasted text for programs that asked for bracketed paste.
pub fn paste(text: &str, bracketed: bool) -> Vec<u8> {
    // Line breaks become carriage returns, which is what Enter sends.
    let body = text.replace("\r\n", "\r").replace('\n', "\r");
    if !bracketed {
        return body.into_bytes();
    }
    format!("{PASTE_START}{}{PASTE_END}", without_paste_end(&body)).into_bytes()
}

/// `text` without any closing sequence. Taking one out can join its neighbours into another, so what is
/// kept is looked at and not what comes; each byte once, however deep they are nested.
fn without_paste_end(text: &str) -> String {
    let mut kept = String::with_capacity(text.len());
    for part in text.split_inclusive('~') {
        kept.push_str(part);
        if kept.ends_with(PASTE_END) {
            kept.truncate(kept.len() - PASTE_END.len());
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::testing::in_thread;
    use std::time::Duration;

    fn k(code: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, m)
    }

    #[test]
    fn plain_text_and_utf8() {
        assert_eq!(encode(k(KeyCode::Char('a'), KeyModifiers::NONE), false), b"a");
        assert_eq!(encode(k(KeyCode::Char('è'), KeyModifiers::NONE), false), "è".as_bytes());
        assert_eq!(encode(k(KeyCode::Char('A'), KeyModifiers::SHIFT), false), b"A");
    }

    #[test]
    fn control_and_alt() {
        assert_eq!(encode(k(KeyCode::Char('c'), KeyModifiers::CONTROL), false), [3]);
        assert_eq!(encode(k(KeyCode::Char('d'), KeyModifiers::CONTROL), false), [4]);
        assert_eq!(encode(k(KeyCode::Char('b'), KeyModifiers::ALT), false), [0x1b, b'b']);
        assert_eq!(encode(k(KeyCode::Char(']'), KeyModifiers::CONTROL), false), [0x1d]);
        assert_eq!(encode(k(KeyCode::Char('5'), KeyModifiers::CONTROL), false), [0x1d]);
    }

    #[test]
    fn editing_keys() {
        assert_eq!(encode(k(KeyCode::Enter, KeyModifiers::NONE), false), b"\r");
        assert_eq!(encode(k(KeyCode::Backspace, KeyModifiers::NONE), false), [0x7f]);
        assert_eq!(encode(k(KeyCode::Esc, KeyModifiers::NONE), false), [0x1b]);
        assert_eq!(encode(k(KeyCode::BackTab, KeyModifiers::SHIFT), false), b"\x1b[Z");
        assert_eq!(encode(k(KeyCode::Delete, KeyModifiers::NONE), false), b"\x1b[3~");
        assert_eq!(encode(k(KeyCode::PageUp, KeyModifiers::NONE), false), b"\x1b[5~");
    }

    #[test]
    fn arrows_follow_the_cursor_mode() {
        assert_eq!(encode(k(KeyCode::Up, KeyModifiers::NONE), false), b"\x1b[A");
        assert_eq!(encode(k(KeyCode::Up, KeyModifiers::NONE), true), b"\x1bOA");
        assert_eq!(encode(k(KeyCode::Left, KeyModifiers::CONTROL), false), b"\x1b[1;5D");
        assert_eq!(
            encode(k(KeyCode::Right, KeyModifiers::SHIFT | KeyModifiers::ALT), true),
            b"\x1b[1;4C"
        );
    }

    #[test]
    fn function_keys() {
        assert_eq!(encode(k(KeyCode::F(1), KeyModifiers::NONE), false), b"\x1bOP");
        assert_eq!(encode(k(KeyCode::F(5), KeyModifiers::NONE), false), b"\x1b[15~");
        assert_eq!(encode(k(KeyCode::F(12), KeyModifiers::NONE), false), b"\x1b[24~");
        assert_eq!(encode(k(KeyCode::F(2), KeyModifiers::CONTROL), false), b"\x1b[1;5Q");
    }

    fn asked(modes: Modes) -> Modes {
        Modes { mouse: true, ..modes }
    }

    #[test]
    fn the_wheel_is_reported_as_the_program_asked() {
        let sgr = asked(Modes {
            mouse_sgr: true,
            ..Modes::default()
        });
        assert_eq!(wheel(true, (2, 3), sgr).unwrap(), b"\x1b[<64;4;3M");
        assert_eq!(wheel(false, (0, 299), sgr).unwrap(), b"\x1b[<65;300;1M");
        // The old form has a byte for each number, which ends at 223.
        let old = asked(Modes::default());
        assert_eq!(wheel(true, (2, 3), old).unwrap(), [0x1b, b'[', b'M', 96, 36, 35]);
        assert_eq!(wheel(false, (999, 299), old).unwrap(), [0x1b, b'[', b'M', 97, 255, 255]);
        let wide = asked(Modes {
            mouse_utf8: true,
            ..Modes::default()
        });
        assert_eq!(wheel(true, (0, 299), wide).unwrap(), "\x1b[M`\u{14c}!".as_bytes());
    }

    #[test]
    fn the_wheel_is_arrow_keys_on_a_full_screen_and_nothing_elsewhere() {
        let full = Modes {
            alternate_scroll: true,
            ..Modes::default()
        };
        assert_eq!(wheel(true, (0, 0), full).unwrap(), b"\x1b[A\x1b[A\x1b[A");
        let applied = Modes {
            application_cursor: true,
            ..full
        };
        assert_eq!(wheel(false, (0, 0), applied).unwrap(), b"\x1bOB\x1bOB\x1bOB");
        assert_eq!(wheel(true, (0, 0), Modes::default()), None);
    }

    #[test]
    fn paste_is_wrapped_and_cleaned() {
        assert_eq!(paste("a\nb", false), b"a\rb");
        assert_eq!(paste("a\nb", true), b"\x1b[200~a\rb\x1b[201~");
        // A paste cannot close the bracket early.
        assert_eq!(paste("x\x1b[201~y", true), b"\x1b[200~xy\x1b[201~");
        // Taking the closing sequence out must not leave a new one behind.
        assert_eq!(paste("a\x1b[20\x1b[201~1~b", true), b"\x1b[200~ab\x1b[201~");
    }

    /// The daemon wraps a paste while everybody waits for it.
    #[test]
    fn a_paste_of_nested_closing_sequences_is_cleaned_in_one_go() {
        let depth = (1 << 20) / "\x1b[201~".len();
        let nested = "\x1b[20".repeat(depth) + &"1~".repeat(depth);
        let cleaned = in_thread(move || paste(&nested, true)).recv_timeout(Duration::from_secs(5));
        assert_eq!(cleaned.expect("it is done at once"), b"\x1b[200~\x1b[201~");
    }
}
