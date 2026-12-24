//! Turns key events, and the mouse wheel, into the bytes a terminal program expects.

use crate::emu::Modes;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// The flags of the kitty keyboard protocol (sw.kovidgoyal.net/kitty/keyboard-protocol) that are honoured, as a
/// program sets them: tell escape codes apart, send the shifted key too, send every key as a code, and send the
/// text a key types with its code. The one left out, 2, asks for repeats and releases, which no client sends.
pub const DISAMBIGUATE: u8 = 1;
const ALTERNATE_KEYS: u8 = 4;
const ALL_KEYS: u8 = 8;
const ASSOCIATED_TEXT: u8 = 16;

/// The protocol's modifier bits. Caps lock and num lock have theirs after these, but a key event
/// does not say whether they are on.
const SHIFT: u8 = 1;
const ALT: u8 = 2;
const CTRL: u8 = 4;
const SUPER: u8 = 8;
const HYPER: u8 = 16;
const META: u8 = 32;

/// What the program of a pane gets for `key`, with the `modes` it has set. `agent` is whether the pane is
/// an agent's and not a shell's.
pub fn to_program(key: KeyEvent, modes: Modes, agent: bool) -> Vec<u8> {
    if modes.kitty_flags & (DISAMBIGUATE | ALL_KEYS) != 0 {
        return encode_kitty(key, modes.application_cursor, modes.kitty_flags);
    }
    // Legacy bytes have no Shift+Enter. A line feed, which is Ctrl+J, is what the agents take for a new line;
    // to a shell it is Enter. A full-screen program that is no agent gets the plain Enter: to some of those
    // Ctrl+J is a command of its own.
    let new_line = key.code == KeyCode::Enter && key.modifiers == KeyModifiers::SHIFT;
    if new_line && (agent || !modes.alternate_screen) {
        return b"\n".to_vec();
    }
    encode(key, modes.application_cursor)
}

/// The key that was pressed, for one read from a terminal without the kitty keyboard protocol. Such a terminal
/// sends Ctrl+\, Ctrl+], Ctrl+^ and Ctrl+_ as the bytes 0x1c-0x1f, which crossterm calls Ctrl+4 to Ctrl+7: a
/// program that asked for the protocol would be told of the digit.
pub fn from_legacy_terminal(mut key: KeyEvent) -> KeyEvent {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        key.code = match key.code {
            KeyCode::Char('4') => KeyCode::Char('\\'),
            KeyCode::Char('5') => KeyCode::Char(']'),
            KeyCode::Char('6') => KeyCode::Char('^'),
            KeyCode::Char('7') => KeyCode::Char('_'),
            code => code,
        };
    }
    key
}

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

/// Bytes for `key` as a program that set the kitty keyboard flags [`DISAMBIGUATE`] or "all keys" wants them.
fn encode_kitty(key: KeyEvent, app_cursor: bool, flags: u8) -> Vec<u8> {
    // The protocol counts the lock keys as modifiers, which only "all keys" reports.
    if flags & ALL_KEYS == 0 && matches!(key.code, KeyCode::CapsLock | KeyCode::NumLock) {
        return Vec::new();
    }
    let modifiers = protocol_modifiers(key);
    let legacy = flags & ALL_KEYS == 0
        && match key.code {
            // What types a character sends it.
            KeyCode::Char(_) => modifiers & !SHIFT == 0,
            // So that a shell left with these flags on can still be typed `reset`.
            KeyCode::Enter | KeyCode::Tab | KeyCode::Backspace => modifiers == 0,
            _ => false,
        };
    if legacy {
        encode(key, app_cursor)
    } else {
        escape_code(key, modifiers, flags)
    }
}

/// `CSI number[:shifted] ; modifiers ; text` and the letter the key's form ends in. What says nothing is left
/// out, and so is the key of the base layout, which a key event does not have.
fn escape_code(key: KeyEvent, modifiers: u8, flags: u8) -> Vec<u8> {
    let Some((number, last)) = protocol_key(key.code) else {
        return Vec::new();
    };
    let text = associated_text(key, modifiers, flags);
    let parameters = modifiers != 0 || text.is_some();
    let mut out = String::from("\x1b[");
    // A key named by its letter has the number 1, which is left out when nothing follows it.
    if parameters || matches!(last, 'u' | '~') {
        out += &number.to_string();
    }
    if flags & ALTERNATE_KEYS != 0
        && modifiers & SHIFT != 0
        && let Some(shifted) = shifted_key(key.code)
    {
        out += &format!(":{}", u32::from(shifted));
    }
    if parameters {
        out += &format!(";{}", 1 + modifiers);
        if let Some(text) = text {
            out += &format!(";{}", u32::from(text));
        }
    }
    out.push(last);
    out.into_bytes()
}

/// The number the protocol gives a key and the character its code ends in.
fn protocol_key(code: KeyCode) -> Option<(u32, char)> {
    Some(match code {
        KeyCode::Char(c) => (u32::from(unshifted(c)), 'u'),
        KeyCode::Esc => (27, 'u'),
        KeyCode::Enter => (13, 'u'),
        KeyCode::Tab | KeyCode::BackTab => (9, 'u'),
        KeyCode::Backspace => (127, 'u'),
        KeyCode::Up => (1, 'A'),
        KeyCode::Down => (1, 'B'),
        KeyCode::Right => (1, 'C'),
        KeyCode::Left => (1, 'D'),
        KeyCode::KeypadBegin => (1, 'E'),
        KeyCode::End => (1, 'F'),
        KeyCode::Home => (1, 'H'),
        KeyCode::Insert => (2, '~'),
        KeyCode::Delete => (3, '~'),
        KeyCode::PageUp => (5, '~'),
        KeyCode::PageDown => (6, '~'),
        KeyCode::F(1) => (1, 'P'),
        KeyCode::F(2) => (1, 'Q'),
        // Its letter would be `R`, which ends the report of the cursor's position.
        KeyCode::F(3) => (13, '~'),
        KeyCode::F(4) => (1, 'S'),
        KeyCode::F(n @ 5..=12) => ([15, 17, 18, 19, 20, 21, 23, 24][usize::from(n - 5)], '~'),
        KeyCode::F(n @ 13..=35) => (57376 + u32::from(n - 13), 'u'),
        KeyCode::CapsLock => (57358, 'u'),
        KeyCode::ScrollLock => (57359, 'u'),
        KeyCode::NumLock => (57360, 'u'),
        KeyCode::PrintScreen => (57361, 'u'),
        KeyCode::Pause => (57362, 'u'),
        KeyCode::Menu => (57363, 'u'),
        _ => return None,
    })
}

fn protocol_modifiers(key: KeyEvent) -> u8 {
    let held = [
        (KeyModifiers::SHIFT, SHIFT),
        (KeyModifiers::ALT, ALT),
        (KeyModifiers::CONTROL, CTRL),
        (KeyModifiers::SUPER, SUPER),
        (KeyModifiers::HYPER, HYPER),
        (KeyModifiers::META, META),
    ];
    // Two keys say shift by what they are: BackTab, and a capital letter, from which crossterm takes
    // shift when the outer terminal sends the shifted key beside the plain one.
    let implied = match key.code {
        KeyCode::BackTab => SHIFT,
        KeyCode::Char(c) if unshifted(c) != c => SHIFT,
        _ => 0,
    };
    held.iter()
        .filter(|(held, _)| key.modifiers.contains(*held))
        .fold(implied, |all, (_, bit)| all | bit)
}

/// The key `c` is typed with, without shift. Only letters say which one that is: what is above a digit
/// or a sign depends on the keyboard's layout, so those stay as they are.
fn unshifted(c: char) -> char {
    only(c.to_lowercase()).unwrap_or(c)
}

/// What the key types with shift, where that is another character than without.
fn shifted_key(code: KeyCode) -> Option<char> {
    let KeyCode::Char(c) = code else {
        return None;
    };
    let base = unshifted(c);
    let shifted = if c == base { only(c.to_uppercase()) } else { Some(c) };
    shifted.filter(|&shifted| shifted != base)
}

/// The one character of a change of case, unless it makes several.
fn only(mut chars: impl Iterator<Item = char>) -> Option<char> {
    chars.next().filter(|_| chars.next().is_none())
}

/// The text the key types, for a program that wants it beside the code. A key with a modifier other than
/// shift types nothing. Without [`ALL_KEYS`] what does type is sent as its text and not as a code, so the
/// flag adds nothing there.
fn associated_text(key: KeyEvent, modifiers: u8, flags: u8) -> Option<char> {
    match key.code {
        KeyCode::Char(c) if flags & ASSOCIATED_TEXT != 0 && modifiers & !SHIFT == 0 && !c.is_control() => Some(c),
        _ => None,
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
    fn a_digit_that_stands_for_a_control_byte_is_the_key_that_was_pressed() {
        let ctrl = KeyModifiers::CONTROL;
        for (read, pressed) in [('4', '\\'), ('5', ']'), ('6', '^'), ('7', '_')] {
            for modifiers in [ctrl, ctrl | KeyModifiers::ALT] {
                let key = from_legacy_terminal(k(KeyCode::Char(read), modifiers));
                assert_eq!(key, k(KeyCode::Char(pressed), modifiers));
            }
        }
        for key in [k(KeyCode::Char('4'), KeyModifiers::NONE), k(KeyCode::Char('3'), ctrl)] {
            assert_eq!(from_legacy_terminal(key), key);
        }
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

    fn with_flags(kitty_flags: u8) -> Modes {
        Modes {
            kitty_flags,
            ..Modes::default()
        }
    }

    const SHIFT_ENTER: KeyEvent = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);

    /// `\n` is Ctrl+J, which Claude Code, Codex, Gemini CLI, opencode and agy all take for a new line.
    #[test]
    fn shift_enter_is_a_new_line_for_an_agent_that_asked_for_nothing() {
        let full_screen = Modes {
            alternate_screen: true,
            ..Modes::default()
        };
        assert_eq!(to_program(SHIFT_ENTER, Modes::default(), true), b"\n");
        assert_eq!(to_program(SHIFT_ENTER, full_screen, true), b"\n");
        // A shell takes it for Enter, and an agent started in one for a new line.
        assert_eq!(to_program(SHIFT_ENTER, Modes::default(), false), b"\n");
        // A full-screen program of a shell pane has its own meaning for Ctrl+J (nano justifies with it).
        assert_eq!(to_program(SHIFT_ENTER, full_screen, false), b"\r");
        // Only Shift+Enter: Enter still sends, and Alt+Enter is as it was.
        for (modifiers, want) in [(NONE, "\r"), (ALT, "\x1b\r"), (CTRL, "\r"), (CTRL_SHIFT, "\r")] {
            let key = KeyEvent::new(KeyCode::Enter, modifiers);
            assert_eq!(
                to_program(key, Modes::default(), true),
                want.as_bytes(),
                "{modifiers:?}"
            );
        }
    }

    #[test]
    fn a_program_that_asked_for_the_kitty_protocol_is_typed_to_in_it() {
        for agent in [true, false] {
            assert_eq!(to_program(SHIFT_ENTER, with_flags(1), agent), b"\x1b[13;2u");
            assert_eq!(to_program(KeyCode::Esc.into(), with_flags(5), agent), b"\x1b[27u");
        }
        // Flags 4 and 16 only add to codes that the others ask for.
        assert_eq!(to_program(SHIFT_ENTER, with_flags(4), true), b"\n");
        assert_eq!(to_program(KeyCode::Esc.into(), with_flags(20), true), b"\x1b");
    }

    /// What `flags` make of a key, with the cursor keys in their normal mode.
    fn kitty(code: KeyCode, m: KeyModifiers, flags: u8) -> String {
        String::from_utf8(encode_kitty(KeyEvent::new(code, m), false, flags)).unwrap()
    }

    const NONE: KeyModifiers = KeyModifiers::NONE;
    const SHIFT: KeyModifiers = KeyModifiers::SHIFT;
    const CTRL: KeyModifiers = KeyModifiers::CONTROL;
    const ALT: KeyModifiers = KeyModifiers::ALT;
    const CTRL_SHIFT: KeyModifiers = CTRL.union(SHIFT);

    #[test]
    fn kitty_disambiguate_escape_codes() {
        use KeyCode::{BackTab, Backspace, Char, Down, End, Enter, Esc, F, Home, Left, Right, Tab, Up};
        for (code, m, want) in [
            (Esc, NONE, "\x1b[27u"),
            (Esc, SHIFT, "\x1b[27;2u"),
            (Char('i'), CTRL, "\x1b[105;5u"),
            // What types a character still sends it.
            (Char('a'), NONE, "a"),
            (Char('A'), SHIFT, "A"),
            (Char('è'), NONE, "è"),
            (Char(' '), NONE, " "),
            (Char(' '), SHIFT, " "),
            (Char('a'), ALT, "\x1b[97;3u"),
            (Char('A'), ALT | SHIFT, "\x1b[97;4u"),
            (Char('a'), CTRL | ALT, "\x1b[97;7u"),
            (Char(' '), CTRL, "\x1b[32;5u"),
            (Char('è'), ALT, "\x1b[232;3u"),
            // The reference's examples: the code is the unshifted key's, and ctrl+shift is 6.
            (Char('i'), CTRL_SHIFT, "\x1b[105;6u"),
            (Char('3'), CTRL_SHIFT, "\x1b[51;6u"),
            (Char(';'), CTRL_SHIFT, "\x1b[59;6u"),
            (Char('A'), CTRL_SHIFT, "\x1b[97;6u"),
            // These three stay as they were, so that a shell can still be typed `reset`.
            (Enter, NONE, "\r"),
            (Tab, NONE, "\t"),
            (Backspace, NONE, "\x7f"),
            (Enter, SHIFT, "\x1b[13;2u"),
            (Enter, CTRL, "\x1b[13;5u"),
            (Enter, ALT, "\x1b[13;3u"),
            (Tab, CTRL, "\x1b[9;5u"),
            (Backspace, CTRL, "\x1b[127;5u"),
            // BackTab is Tab with shift.
            (BackTab, SHIFT, "\x1b[9;2u"),
            (BackTab, NONE, "\x1b[9;2u"),
            (BackTab, CTRL_SHIFT, "\x1b[9;6u"),
            // The arrows and the function keys keep their form, the modifiers in it.
            (Up, NONE, "\x1b[A"),
            (Down, SHIFT, "\x1b[1;2B"),
            (Right, ALT, "\x1b[1;3C"),
            (Left, CTRL, "\x1b[1;5D"),
            (Home, NONE, "\x1b[H"),
            (End, CTRL, "\x1b[1;5F"),
            (F(1), NONE, "\x1b[P"),
            (F(2), CTRL, "\x1b[1;5Q"),
            (F(5), NONE, "\x1b[15~"),
            (F(12), SHIFT, "\x1b[24;2~"),
        ] {
            assert_eq!(kitty(code, m, 1), want, "{code:?} {m:?}");
        }
        // Cursor key mode is a matter of the legacy forms only.
        assert_eq!(encode_kitty(k(Up, NONE), true, 1), b"\x1b[A");
        assert_eq!(encode_kitty(k(F(1), NONE), true, 1), b"\x1b[P");
    }

    #[test]
    fn kitty_report_alternate_keys() {
        use KeyCode::{Char, Enter, Up};
        for (code, m, want) in [
            (Char('A'), CTRL_SHIFT, "\x1b[97:65;6u"),
            (Char('a'), CTRL_SHIFT, "\x1b[97:65;6u"),
            // crossterm takes shift out when the outer terminal sends the shifted key.
            (Char('A'), CTRL, "\x1b[97:65;6u"),
            (Char('È'), CTRL_SHIFT, "\x1b[232:200;6u"),
            // No shift, no shifted key.
            (Char('a'), CTRL, "\x1b[97;5u"),
            // What is above a digit depends on the layout, which nothing here knows.
            (Char('1'), CTRL_SHIFT, "\x1b[49;6u"),
            // A change of case that makes two characters is none.
            (Char('ß'), CTRL_SHIFT, "\x1b[223;6u"),
            (Char('İ'), CTRL, "\x1b[304;5u"),
            (Enter, SHIFT, "\x1b[13;2u"),
            (Up, SHIFT, "\x1b[1;2A"),
            // Only what is a code already is affected.
            (Char('A'), SHIFT, "A"),
        ] {
            assert_eq!(kitty(code, m, 5), want, "{code:?} {m:?}");
        }
        let key = k(Char('A'), CTRL_SHIFT);
        assert_eq!(to_program(key, with_flags(4), true), b"\x01");
    }

    #[test]
    fn kitty_report_all_keys_and_their_text() {
        use KeyCode::{Backspace, CapsLock, Char, Enter, Esc, NumLock, Tab, Up};
        for (code, m, want) in [
            (Char('a'), NONE, "\x1b[97u"),
            (Char('A'), SHIFT, "\x1b[97;2u"),
            // Without shift, as crossterm has it from a terminal that sends the shifted key.
            (Char('A'), NONE, "\x1b[97;2u"),
            (Char(' '), NONE, "\x1b[32u"),
            (Char('i'), CTRL, "\x1b[105;5u"),
            (Enter, NONE, "\x1b[13u"),
            (Tab, NONE, "\x1b[9u"),
            (Backspace, NONE, "\x1b[127u"),
            (Esc, NONE, "\x1b[27u"),
            (Up, NONE, "\x1b[A"),
            (CapsLock, NONE, "\x1b[57358u"),
            (NumLock, NONE, "\x1b[57360u"),
        ] {
            assert_eq!(kitty(code, m, 8), want, "{code:?} {m:?}");
        }
        for (code, m, want) in [
            (Char('a'), NONE, "\x1b[97;1;97u"),
            // The reference's example.
            (Char('A'), SHIFT, "\x1b[97;2;65u"),
            (Char(' '), NONE, "\x1b[32;1;32u"),
            // These type nothing.
            (Char('a'), CTRL, "\x1b[97;5u"),
            (Enter, NONE, "\x1b[13u"),
            // A control code is not text.
            (Char('\u{85}'), NONE, "\x1b[133u"),
        ] {
            assert_eq!(kitty(code, m, 24), want, "{code:?} {m:?}");
        }
        // The lock keys count as modifiers, which only flag 8 reports.
        for flags in [1, 5] {
            assert_eq!(kitty(CapsLock, NONE, flags), "");
            assert_eq!(kitty(NumLock, NONE, flags), "");
        }
    }

    #[test]
    fn kitty_modifiers_are_numbered_in_the_protocols_order() {
        for (m, number) in [
            (SHIFT, 2),
            (ALT, 3),
            (CTRL, 5),
            (CTRL_SHIFT, 6),
            (KeyModifiers::SUPER, 9),
            (KeyModifiers::HYPER, 17),
            (KeyModifiers::META, 33),
            (KeyModifiers::all(), 64),
        ] {
            assert_eq!(kitty(KeyCode::Esc, m, 1), format!("\x1b[27;{number}u"), "{m:?}");
        }
        // None of these types anything, so the key is a code.
        assert_eq!(kitty(KeyCode::Char('a'), KeyModifiers::SUPER, 1), "\x1b[97;9u");
    }

    #[test]
    fn kitty_functional_keys() {
        use KeyCode::*;
        for (code, plain, with_ctrl) in [
            (Insert, "\x1b[2~", "\x1b[2;5~"),
            (Delete, "\x1b[3~", "\x1b[3;5~"),
            (PageUp, "\x1b[5~", "\x1b[5;5~"),
            (PageDown, "\x1b[6~", "\x1b[6;5~"),
            (KeypadBegin, "\x1b[E", "\x1b[1;5E"),
            (F(1), "\x1b[P", "\x1b[1;5P"),
            (F(2), "\x1b[Q", "\x1b[1;5Q"),
            // Not `CSI R`, which is how a terminal reports where the cursor is.
            (F(3), "\x1b[13~", "\x1b[13;5~"),
            (F(4), "\x1b[S", "\x1b[1;5S"),
            (F(6), "\x1b[17~", "\x1b[17;5~"),
            (F(11), "\x1b[23~", "\x1b[23;5~"),
            (F(13), "\x1b[57376u", "\x1b[57376;5u"),
            (F(35), "\x1b[57398u", "\x1b[57398;5u"),
            (ScrollLock, "\x1b[57359u", "\x1b[57359;5u"),
            (Menu, "\x1b[57363u", "\x1b[57363;5u"),
            (F(0), "", ""),
            (F(36), "", ""),
            (Null, "", ""),
        ] {
            assert_eq!(kitty(code, NONE, 1), plain, "{code:?}");
            assert_eq!(kitty(code, CTRL, 1), with_ctrl, "ctrl {code:?}");
        }
    }

    /// The bytes a pane got before there was a kitty encoder, key by key.
    #[test]
    fn a_program_that_asked_for_nothing_gets_the_legacy_bytes() {
        use KeyCode::*;
        let mut codes = vec![
            Backspace,
            Enter,
            Left,
            Right,
            Up,
            Down,
            Home,
            End,
            PageUp,
            PageDown,
            Tab,
            BackTab,
            Delete,
            Insert,
            Null,
            Esc,
            CapsLock,
            ScrollLock,
            NumLock,
            PrintScreen,
            Pause,
            Menu,
            KeypadBegin,
        ];
        codes.extend((0..=u8::MAX).map(F));
        codes.extend(('\0'..='\u{ff}').chain(['È', 'ß', 'İ', '€', '漢', '🦀']).map(Char));
        let modifiers = (0..8).map(|set| {
            [SHIFT, CTRL, ALT]
                .into_iter()
                .enumerate()
                .filter(|(bit, _)| set & (1 << bit) != 0)
                .fold(NONE, |all, (_, one)| all | one)
        });
        let modifiers: Vec<KeyModifiers> = modifiers.collect();
        for &code in &codes {
            for &m in &modifiers {
                for app_cursor in [false, true] {
                    let today = encode(k(code, m), app_cursor);
                    let modes = Modes {
                        application_cursor: app_cursor,
                        ..Modes::default()
                    };
                    // Shift+Enter alone is told apart from Enter.
                    let want = match (code, m) {
                        (Enter, m) if m == SHIFT => b"\n".to_vec(),
                        _ => today,
                    };
                    assert_eq!(to_program(k(code, m), modes, true), want, "{code:?} {m:?} {app_cursor}");
                }
            }
        }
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
