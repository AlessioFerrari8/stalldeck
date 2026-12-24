//! From the keys of the window to those the deck takes, which are a terminal's.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use winit::keyboard::{Key, ModifiersState, NamedKey};

/// What a key press is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Press {
    /// For the deck, which passes on what is not its own to the program in the pane.
    Deck(Vec<KeyEvent>),
    /// For the window itself.
    Window(Shortcut),
}

/// What a terminal's window does by itself, on the chords it usually has for that.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortcut {
    Copy,
    Paste,
    Larger,
    Smaller,
    /// The size the text had at first.
    Usual,
}

/// What pressing `key` means with `held` down. `text` is what the press types: with AltGr, after a dead key or
/// at the end of a compose sequence it is another character than the key's own. AltGr is not among the
/// modifiers: the layout has used it up.
///
/// `taken` says whether the deck has something of its own on a key: one of the configuration file beats the
/// window's chord.
pub fn press(key: &Key, text: Option<&str>, held: ModifiersState, taken: impl Fn(&KeyEvent) -> bool) -> Press {
    // Those of the desktop, which it did not want.
    if held.super_key() {
        return Press::Deck(Vec::new());
    }
    let keys = terminal_keys(key, text, held);
    if held.control_key()
        && !held.alt_key()
        && !keys.iter().any(taken)
        && let Some(shortcut) = shortcut(key, held.shift_key())
    {
        return Press::Window(shortcut);
    }
    Press::Deck(keys)
}

/// The keys a terminal would say for this press.
fn terminal_keys(key: &Key, text: Option<&str>, held: ModifiersState) -> Vec<KeyEvent> {
    let (ctrl, alt, shift) = (held.control_key(), held.alt_key(), held.shift_key());
    let typed = |text: &str, modifiers: KeyModifiers| {
        let keys = text.chars().filter(|c| !c.is_control()).map(|c| {
            // As a terminal says it: Shift is told of capitals only, the rest has it in the character.
            let shift = if c.is_uppercase() {
                KeyModifiers::SHIFT
            } else {
                KeyModifiers::NONE
            };
            KeyEvent::new(KeyCode::Char(c), modifiers | shift)
        });
        keys.collect()
    };
    let mut modifiers = KeyModifiers::NONE;
    modifiers.set(KeyModifiers::CONTROL, ctrl);
    modifiers.set(KeyModifiers::ALT, alt);
    match key {
        // Also a space, which after a dead key types that key's mark.
        Key::Character(_) | Key::Named(NamedKey::Space) if !ctrl && !alt => typed(text.unwrap_or_default(), modifiers),
        Key::Named(NamedKey::Space) => typed(" ", modifiers),
        Key::Character(c) => {
            // With Caps Lock `Alt+N` is still `Alt+N` and `Ctrl+G` still `Ctrl+G`: only Shift makes the other one.
            let c = if shift { c.to_uppercase() } else { c.to_lowercase() };
            typed(&c, modifiers)
        }
        Key::Named(NamedKey::Tab) if shift => vec![KeyEvent::new(KeyCode::BackTab, modifiers | KeyModifiers::SHIFT)],
        Key::Named(named) => {
            modifiers.set(KeyModifiers::SHIFT, shift);
            let code = code(*named);
            code.map(|code| KeyEvent::new(code, modifiers)).into_iter().collect()
        }
        _ => Vec::new(),
    }
}

/// The window's own chords, with Ctrl and without Alt.
fn shortcut(key: &Key, shift: bool) -> Option<Shortcut> {
    let Key::Character(c) = key else { return None };
    Some(match c.as_str() {
        "c" | "C" if shift => Shortcut::Copy,
        "v" | "V" if shift => Shortcut::Paste,
        // `+` is a shifted `=` on many keyboards, which nobody presses Shift for.
        "+" | "=" => Shortcut::Larger,
        "-" => Shortcut::Smaller,
        "0" => Shortcut::Usual,
        _ => return None,
    })
}

fn code(named: NamedKey) -> Option<KeyCode> {
    Some(match named {
        NamedKey::Enter => KeyCode::Enter,
        NamedKey::Tab => KeyCode::Tab,
        NamedKey::Escape => KeyCode::Esc,
        NamedKey::Backspace => KeyCode::Backspace,
        NamedKey::Delete => KeyCode::Delete,
        NamedKey::Insert => KeyCode::Insert,
        NamedKey::ArrowUp => KeyCode::Up,
        NamedKey::ArrowDown => KeyCode::Down,
        NamedKey::ArrowLeft => KeyCode::Left,
        NamedKey::ArrowRight => KeyCode::Right,
        NamedKey::Home => KeyCode::Home,
        NamedKey::End => KeyCode::End,
        NamedKey::PageUp => KeyCode::PageUp,
        NamedKey::PageDown => KeyCode::PageDown,
        NamedKey::F1 => KeyCode::F(1),
        NamedKey::F2 => KeyCode::F(2),
        NamedKey::F3 => KeyCode::F(3),
        NamedKey::F4 => KeyCode::F(4),
        NamedKey::F5 => KeyCode::F(5),
        NamedKey::F6 => KeyCode::F(6),
        NamedKey::F7 => KeyCode::F(7),
        NamedKey::F8 => KeyCode::F(8),
        NamedKey::F9 => KeyCode::F(9),
        NamedKey::F10 => KeyCode::F(10),
        NamedKey::F11 => KeyCode::F(11),
        NamedKey::F12 => KeyCode::F(12),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use stalldeck::app::Prefix;
    use stalldeck::emu::Modes;
    use stalldeck::keys::{encode, to_program};

    const NONE: ModifiersState = ModifiersState::empty();
    const CTRL: ModifiersState = ModifiersState::CONTROL;
    const ALT: ModifiersState = ModifiersState::ALT;
    const SHIFT: ModifiersState = ModifiersState::SHIFT;

    fn character(c: &str) -> Key {
        Key::Character(c.into())
    }

    /// What the program in the pane gets.
    fn bytes(key: &Key, text: Option<&str>, held: ModifiersState) -> Vec<u8> {
        match press(key, text, held, |_| false) {
            Press::Deck(keys) => keys.into_iter().flat_map(|key| encode(key, false)).collect(),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn text_arrives_as_it_is_typed() {
        for text in ["a", "A", "è", "@", "#", "[", "]", "{", "}", "€", "~", "ß", "中"] {
            assert_eq!(bytes(&character(text), Some(text), NONE), text.as_bytes(), "{text}");
        }
        assert_eq!(bytes(&character("A"), Some("A"), SHIFT), b"A");
        assert_eq!(bytes(&Key::Named(NamedKey::Space), Some(" "), NONE), b" ");
    }

    #[test]
    fn a_dead_key_types_with_the_next_one() {
        assert!(bytes(&Key::Dead(Some('~')), None, NONE).is_empty());
        assert_eq!(bytes(&character("ñ"), Some("ñ"), NONE), "ñ".as_bytes());
        // A space after it is the mark alone.
        assert_eq!(bytes(&Key::Named(NamedKey::Space), Some("~"), NONE), b"~");
    }

    #[test]
    fn control_and_alt_reach_the_program() {
        assert_eq!(bytes(&character("c"), Some("c"), CTRL), [3]);
        assert_eq!(bytes(&Key::Named(NamedKey::Space), Some(" "), CTRL), [0]);
        assert_eq!(bytes(&character("b"), Some("b"), ALT), b"\x1bb");
        assert_eq!(bytes(&character("c"), Some("c"), CTRL | ALT), [0x1b, 3]);
        assert_eq!(bytes(&character("é"), Some("é"), ALT), "\x1bé".as_bytes());
    }

    #[test]
    fn the_prefix_is_found_on_an_italian_keyboard() {
        // There `]` needs AltGr, which the layout has used up.
        let Press::Deck(keys) = press(&character("]"), Some("]"), CTRL, |_| false) else {
            panic!("it is for the deck");
        };
        assert!(Prefix(']').matches(&keys[0]));
    }

    #[test]
    fn caps_lock_does_not_change_a_chord() {
        let of = |c: &str, held| match press(&character(c), Some(c), held, |_| false) {
            Press::Deck(keys) => (keys[0].code, keys[0].modifiers),
            other => panic!("{other:?}"),
        };
        assert_eq!(of("n", ALT), (KeyCode::Char('n'), KeyModifiers::ALT));
        assert_eq!(of("N", ALT), of("n", ALT));
        let resume = (KeyCode::Char('R'), KeyModifiers::ALT | KeyModifiers::SHIFT);
        assert_eq!(of("R", ALT | SHIFT), resume);
        assert_eq!(of("r", ALT | SHIFT), resume);
    }

    #[test]
    fn keys_with_a_name_have_their_sequences() {
        let named = |key, held| bytes(&Key::Named(key), None, held);
        assert_eq!(named(NamedKey::Enter, NONE), b"\r");
        assert_eq!(named(NamedKey::Tab, NONE), b"\t");
        assert_eq!(named(NamedKey::Tab, SHIFT), b"\x1b[Z");
        assert_eq!(named(NamedKey::Escape, NONE), b"\x1b");
        assert_eq!(named(NamedKey::Backspace, NONE), b"\x7f");
        assert_eq!(named(NamedKey::ArrowUp, NONE), b"\x1b[A");
        assert_eq!(named(NamedKey::ArrowLeft, CTRL), b"\x1b[1;5D");
        assert_eq!(named(NamedKey::Home, NONE), b"\x1b[H");
        assert_eq!(named(NamedKey::End, NONE), b"\x1b[F");
        assert_eq!(named(NamedKey::PageUp, NONE), b"\x1b[5~");
        assert_eq!(named(NamedKey::Delete, NONE), b"\x1b[3~");
        assert_eq!(named(NamedKey::F1, NONE), b"\x1bOP");
        assert_eq!(named(NamedKey::F12, NONE), b"\x1b[24~");
        assert!(named(NamedKey::Shift, SHIFT).is_empty());
    }

    /// A window knows that Shift is down, which Enter from most terminals does not say.
    #[test]
    fn shift_enter_is_a_new_line_for_an_agent() {
        let Press::Deck(keys) = press(&Key::Named(NamedKey::Enter), Some("\r"), SHIFT, |_| false) else {
            panic!("it is for the deck");
        };
        assert_eq!(to_program(keys[0], Modes::default(), true), b"\n");
        let asked = Modes {
            kitty_flags: 1,
            ..Modes::default()
        };
        assert_eq!(to_program(keys[0], asked, true), b"\x1b[13;2u");
    }

    #[test]
    fn the_window_keeps_its_own_chords() {
        let of = |c: &str, held| press(&character(c), None, held, |_| false);
        assert_eq!(of("C", CTRL | SHIFT), Press::Window(Shortcut::Copy));
        assert_eq!(of("V", CTRL | SHIFT), Press::Window(Shortcut::Paste));
        assert_eq!(of("+", CTRL), Press::Window(Shortcut::Larger));
        assert_eq!(of("=", CTRL), Press::Window(Shortcut::Larger));
        assert_eq!(of("-", CTRL), Press::Window(Shortcut::Smaller));
        assert_eq!(of("0", CTRL), Press::Window(Shortcut::Usual));
        assert_eq!(bytes(&character("v"), None, CTRL), [0x16]);
        assert!(bytes(&character("l"), None, ModifiersState::SUPER).is_empty());
    }

    #[test]
    fn a_chord_of_the_file_is_not_taken_by_the_window() {
        let text = "[chords]\nnew = [\"ctrl+0\", \"ctrl+=\", \"ctrl+shift+v\", \"ctrl+g\"]\n";
        let keys = stalldeck::config::parse(text).unwrap().keys;
        let pressed = |c: &str, held| press(&character(c), None, held, |key| keys.chord(key).is_some());
        // `G` without Shift and `v` with it are what Caps Lock makes of them.
        for (c, held) in [
            ("0", CTRL),
            ("=", CTRL),
            ("V", CTRL | SHIFT),
            ("v", CTRL | SHIFT),
            ("g", CTRL),
            ("G", CTRL),
        ] {
            let Press::Deck(sent) = pressed(c, held) else {
                panic!("{c} is for the deck");
            };
            assert!(sent.iter().any(|key| keys.chord(key).is_some()), "{c}: {sent:?}");
        }
        assert_eq!(
            pressed("-", CTRL),
            Press::Window(Shortcut::Smaller),
            "no key of the file"
        );
    }
}
