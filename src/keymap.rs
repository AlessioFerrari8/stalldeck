//! Which key does what: the chords, which need no prefix, and the keys that follow the prefix. The defaults
//! are here, and the configuration file changes them or switches them off.

use crate::app::Prefix;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::fmt::Write as _;

/// Something the deck does at a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Act {
    New,
    Next,
    Previous,
    /// Change places with the pane above in the list, and with the one below.
    MoveUp,
    MoveDown,
    /// Go to this place of the list, counted from 1.
    Pane(u8),
    Waiting,
    Close,
    Restart,
    Resume,
    Grid,
    Zoom,
    Sidebar,
    Layout,
    Mark,
    Marked,
    Scroll,
    Search,
    Copy,
    Rename,
    Save,
    Costs,
    Log,
    Inspect,
    Leftovers,
    Help,
    Detach,
}

impl Act {
    /// All of them, in the order in which they are listed.
    pub const ALL: [Act; 35] = [
        Act::New,
        Act::Next,
        Act::Previous,
        Act::MoveUp,
        Act::MoveDown,
        Act::Pane(1),
        Act::Pane(2),
        Act::Pane(3),
        Act::Pane(4),
        Act::Pane(5),
        Act::Pane(6),
        Act::Pane(7),
        Act::Pane(8),
        Act::Pane(9),
        Act::Waiting,
        Act::Close,
        Act::Restart,
        Act::Resume,
        Act::Grid,
        Act::Zoom,
        Act::Sidebar,
        Act::Layout,
        Act::Mark,
        Act::Marked,
        Act::Scroll,
        Act::Search,
        Act::Copy,
        Act::Rename,
        Act::Save,
        Act::Costs,
        Act::Log,
        Act::Inspect,
        Act::Leftovers,
        Act::Help,
        Act::Detach,
    ];

    /// What the configuration file calls it.
    pub fn name(self) -> String {
        let name = match self {
            Act::New => "new",
            Act::Next => "next",
            Act::Previous => "previous",
            Act::MoveUp => "move-up",
            Act::MoveDown => "move-down",
            Act::Pane(n) => return format!("pane{n}"),
            Act::Waiting => "waiting",
            Act::Close => "close",
            Act::Restart => "restart",
            Act::Resume => "resume",
            Act::Grid => "grid",
            Act::Zoom => "zoom",
            Act::Sidebar => "sidebar",
            Act::Layout => "layout",
            Act::Mark => "mark",
            Act::Marked => "marked",
            Act::Scroll => "scroll",
            Act::Search => "search",
            Act::Copy => "copy",
            Act::Rename => "rename",
            Act::Save => "save",
            Act::Costs => "costs",
            Act::Log => "log",
            Act::Inspect => "inspect",
            Act::Leftovers => "leftovers",
            Act::Help => "help",
            Act::Detach => "detach",
        };
        name.into()
    }

    pub fn named(name: &str) -> Option<Act> {
        Act::ALL.into_iter().find(|act| act.name() == name)
    }
}

/// A key with what is held down with it. Shift is in the character of a key that types one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub code: KeyCode,
    pub mods: KeyModifiers,
}

/// The keys that have a name, as the file writes them.
const NAMED: [(&str, KeyCode); 15] = [
    ("up", KeyCode::Up),
    ("down", KeyCode::Down),
    ("left", KeyCode::Left),
    ("right", KeyCode::Right),
    ("enter", KeyCode::Enter),
    ("tab", KeyCode::Tab),
    ("backtab", KeyCode::BackTab),
    ("space", KeyCode::Char(' ')),
    ("pageup", KeyCode::PageUp),
    ("pagedown", KeyCode::PageDown),
    ("home", KeyCode::Home),
    ("end", KeyCode::End),
    ("insert", KeyCode::Insert),
    ("delete", KeyCode::Delete),
    ("backspace", KeyCode::Backspace),
];

impl Key {
    fn new(code: KeyCode, mods: KeyModifiers) -> Key {
        Key { code, mods }
    }

    fn plain(c: char) -> Key {
        Key::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn alt(c: char) -> Key {
        Key::new(KeyCode::Char(c), KeyModifiers::ALT)
    }

    /// `n`, `alt+n`, `alt+R` or `alt+shift+r`, `ctrl+alt+up`, `f5`. None when it says no key.
    pub fn parse(text: &str) -> Option<Key> {
        // A `+` at the end is the key itself.
        let (held, last) = match text.strip_suffix('+') {
            Some(held) if held.is_empty() || held.ends_with('+') => (held.strip_suffix('+').unwrap_or(held), "+"),
            _ => text.rsplit_once('+').unwrap_or(("", text)),
        };
        let mut mods = KeyModifiers::NONE;
        for word in held.split('+').filter(|_| !held.is_empty()) {
            let one = match word.to_ascii_lowercase().as_str() {
                "alt" => KeyModifiers::ALT,
                "ctrl" => KeyModifiers::CONTROL,
                "shift" => KeyModifiers::SHIFT,
                _ => return None,
            };
            if mods.contains(one) {
                return None;
            }
            mods |= one;
        }
        let mut chars = last.chars();
        let mut code = match (chars.next(), chars.next()) {
            (Some(c), None) if !c.is_control() && c != ' ' => KeyCode::Char(c),
            _ => {
                let lower = last.to_ascii_lowercase();
                let function = lower.strip_prefix('f').and_then(|n| n.parse().ok());
                match NAMED.iter().find(|(name, _)| *name == lower) {
                    Some(&(_, code)) => code,
                    None => KeyCode::F(function.filter(|n| (1..=12).contains(n))?),
                }
            }
        };
        if mods.contains(KeyModifiers::SHIFT) {
            match code {
                KeyCode::Char(c) if c.is_alphabetic() => {
                    code = KeyCode::Char(c.to_uppercase().next()?);
                    mods.remove(KeyModifiers::SHIFT);
                }
                // What Shift makes of another character depends on the keyboard: write that one.
                KeyCode::Char(_) => return None,
                KeyCode::Tab | KeyCode::BackTab => {
                    code = KeyCode::BackTab;
                    mods.remove(KeyModifiers::SHIFT);
                }
                _ => {}
            }
        }
        Some(Key::new(code, mods))
    }

    /// The key as [`Key::parse`] reads it.
    pub fn written(self) -> String {
        let mut text = String::new();
        for (held, name) in [
            (KeyModifiers::CONTROL, "ctrl+"),
            (KeyModifiers::ALT, "alt+"),
            (KeyModifiers::SHIFT, "shift+"),
        ] {
            if self.mods.contains(held) {
                text.push_str(name);
            }
        }
        match (NAMED.iter().find(|(_, code)| *code == self.code), self.code) {
            (Some((name, _)), _) => text.push_str(name),
            (None, KeyCode::Char(c)) => text.push(c),
            (None, KeyCode::F(n)) => {
                let _ = write!(text, "f{n}");
            }
            (None, _) => {}
        }
        text
    }

    /// The key as the deck shows it: `Alt+N`, `Alt+⇧R`, `Alt+↑`, `tab`, `?`.
    pub fn label(self) -> String {
        let mut text = String::new();
        if self.mods.contains(KeyModifiers::CONTROL) {
            text.push_str("Ctrl+");
        }
        if self.mods.contains(KeyModifiers::ALT) {
            text.push_str("Alt+");
        }
        if self.mods.contains(KeyModifiers::SHIFT) {
            text.push('⇧');
        }
        let chord = !self.mods.is_empty();
        match self.code {
            KeyCode::Up => text.push('↑'),
            KeyCode::Down => text.push('↓'),
            KeyCode::Left => text.push('←'),
            KeyCode::Right => text.push('→'),
            KeyCode::Enter => text.push('⏎'),
            KeyCode::PageUp => text.push_str("PgUp"),
            KeyCode::PageDown => text.push_str("PgDn"),
            KeyCode::Char(' ') => text.push('␣'),
            // Alone it is the character that is typed, with a modifier the key, as it is printed on it.
            KeyCode::Char(c) if chord && c.is_uppercase() => {
                text.push('⇧');
                text.push(c);
            }
            KeyCode::Char(c) if chord => text.extend(c.to_uppercase()),
            KeyCode::Char(c) => text.push(c),
            KeyCode::F(n) => {
                let _ = write!(text, "F{n}");
            }
            _ => text.push_str(&Key::new(self.code, KeyModifiers::NONE).written()),
        }
        text
    }

    /// Whether this can be a chord: one that does not type a character into the pane.
    pub fn is_chord(self) -> bool {
        self.mods.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) || matches!(self.code, KeyCode::F(_))
    }

    /// Whether `key` is this one, with just what is held here.
    fn is(self, key: &KeyEvent) -> bool {
        // Shift is told beside a character that has it already, and beside `BackTab`, which is Shift+Tab.
        let held = match key.code {
            KeyCode::Char(_) | KeyCode::BackTab => key.modifiers.difference(KeyModifiers::SHIFT),
            _ => key.modifiers,
        };
        self.code == key.code && self.mods == held
    }

    /// The event of this key, for a click on what names it.
    pub fn event(self) -> KeyEvent {
        let shifted = matches!(self.code, KeyCode::Char(c) if c.is_uppercase()) && !self.mods.is_empty();
        let shift = if shifted {
            KeyModifiers::SHIFT
        } else {
            KeyModifiers::NONE
        };
        KeyEvent::new(self.code, self.mods | shift)
    }
}

/// A key that does something.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Binding {
    key: Key,
    act: Act,
    label: String,
}

impl Binding {
    fn new(key: Key, act: Act) -> Binding {
        let label = key.label();
        Binding { key, act, label }
    }
}

/// The keys of one kind: the chords, or those that follow the prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Table(Vec<Binding>);

impl Table {
    fn new(bindings: impl IntoIterator<Item = (Key, Act)>) -> Table {
        Table(bindings.into_iter().map(|(key, act)| Binding::new(key, act)).collect())
    }

    /// The keys of `act`, the one that is shown first.
    pub fn keys(&self, act: Act) -> impl Iterator<Item = Key> {
        self.0.iter().filter(move |b| b.act == act).map(|b| b.key)
    }

    /// The key that is shown for `act`; None when it is switched off.
    pub fn label(&self, act: Act) -> Option<&str> {
        self.0.iter().find(|b| b.act == act).map(|b| b.label.as_str())
    }

    /// The key that does `act`, which a click on what names it stands for.
    pub fn key(&self, act: Act) -> Option<Key> {
        self.keys(act).next()
    }

    /// The act whose key `key` is, with just what is held down there.
    pub fn chord_of(&self, key: &KeyEvent) -> Option<Act> {
        self.0.iter().find(|b| b.key.is(key)).map(|b| b.act)
    }

    /// The act of the first key that `prefix` takes for itself.
    pub fn taken_by(&self, prefix: Prefix) -> Option<Act> {
        self.0.iter().find(|b| prefix.matches(&b.key.event())).map(|b| b.act)
    }

    /// The act whose shown key is `label`.
    pub fn shown_as(&self, label: &str) -> Option<Act> {
        self.0.iter().find(|b| b.label == label).map(|b| b.act)
    }

    /// Gives each act of `chosen` these keys and no others, none switching it off. A key leaves the act that had
    /// it by default. Two of `chosen` with the same key is an error: the second of them, and the other.
    pub fn choose(&mut self, chosen: &[(Act, Vec<Key>)]) -> Result<(), (usize, Act)> {
        self.0.retain(|b| chosen.iter().all(|(act, _)| *act != b.act));
        for (at, (act, keys)) in chosen.iter().enumerate() {
            for &key in keys {
                if let Some(other) = chosen[..at].iter().find(|(_, keys)| keys.contains(&key)) {
                    return Err((at, other.0));
                }
                self.0.retain(|b| b.key != key);
                self.0.push(Binding::new(key, *act));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    /// What acts at once. The pane's program gets every other key.
    pub chords: Table,
    /// What acts after the prefix.
    pub commands: Table,
}

impl Default for Keymap {
    fn default() -> Keymap {
        let arrow = |code| Key::new(code, KeyModifiers::ALT);
        let moving = |code| Key::new(code, KeyModifiers::ALT | KeyModifiers::SHIFT);
        let places = || (1..=9).map(|n| (char::from(b'0' + n), Act::Pane(n)));
        let chords = [
            (Key::alt('n'), Act::New),
            (arrow(KeyCode::Down), Act::Next),
            (arrow(KeyCode::Up), Act::Previous),
            (moving(KeyCode::Up), Act::MoveUp),
            (moving(KeyCode::Down), Act::MoveDown),
            (Key::alt('j'), Act::Waiting),
            (Key::alt('w'), Act::Close),
            (Key::alt('r'), Act::Restart),
            (Key::alt('R'), Act::Resume),
            (Key::alt('z'), Act::Grid),
            (Key::alt('s'), Act::Sidebar),
            (Key::alt('h'), Act::Help),
            (Key::alt('q'), Act::Detach),
        ];
        let named = |code| Key::new(code, KeyModifiers::NONE);
        let commands = [
            (Key::plain('n'), Act::New),
            (Key::plain('c'), Act::New),
            (named(KeyCode::Tab), Act::Next),
            (named(KeyCode::Right), Act::Next),
            (named(KeyCode::Down), Act::Next),
            (Key::plain('l'), Act::Next),
            (Key::plain('j'), Act::Next),
            (named(KeyCode::BackTab), Act::Previous),
            (named(KeyCode::Left), Act::Previous),
            (named(KeyCode::Up), Act::Previous),
            (Key::plain('h'), Act::Previous),
            (Key::plain('k'), Act::Previous),
            (Key::plain('{'), Act::MoveUp),
            (Key::plain('}'), Act::MoveDown),
            (Key::plain(' '), Act::Waiting),
            (Key::plain('a'), Act::Waiting),
            (Key::plain('x'), Act::Close),
            (Key::plain('r'), Act::Restart),
            (Key::plain('R'), Act::Resume),
            (Key::plain('z'), Act::Grid),
            (named(KeyCode::Enter), Act::Zoom),
            (Key::plain('s'), Act::Sidebar),
            (Key::plain('p'), Act::Layout),
            (Key::plain('m'), Act::Mark),
            (Key::plain('M'), Act::Marked),
            (Key::plain('['), Act::Scroll),
            (named(KeyCode::PageUp), Act::Scroll),
            (Key::plain('/'), Act::Search),
            (Key::plain('v'), Act::Copy),
            (Key::plain(','), Act::Rename),
            (Key::plain('w'), Act::Save),
            (Key::plain('$'), Act::Costs),
            (Key::plain('!'), Act::Log),
            (Key::plain('i'), Act::Inspect),
            (Key::plain('K'), Act::Leftovers),
            (Key::plain('?'), Act::Help),
            (Key::plain('q'), Act::Detach),
            (Key::plain('d'), Act::Detach),
        ];
        Keymap {
            chords: Table::new(chords.into_iter().chain(places().map(|(c, act)| (Key::alt(c), act)))),
            commands: Table::new(
                commands
                    .into_iter()
                    .chain(places().map(|(c, act)| (Key::plain(c), act))),
            ),
        }
    }
}

impl Keymap {
    /// What the chord `key` does. These are all the deck takes from the pane's program.
    pub fn chord(&self, key: &KeyEvent) -> Option<Act> {
        self.chords.chord_of(key)
    }

    /// What `key` does after the prefix. A command that names no modifier is its key whatever is held.
    pub fn command(&self, key: &KeyEvent) -> Option<Act> {
        let held = self.commands.0.iter().find(|b| !b.key.mods.is_empty() && b.key.is(key));
        let plain = || {
            let mut plain = self.commands.0.iter().filter(|b| b.key.mods.is_empty());
            plain.find(|b| b.key.code == key.code)
        };
        held.or_else(plain).map(|b| b.act)
    }

    /// The one hint for the chords that go to the previous and the next pane: `Alt+↑↓` while they are those.
    pub fn switch_label(&self) -> Option<String> {
        let (previous, next) = (self.chords.label(Act::Previous), self.chords.label(Act::Next));
        match (previous, next) {
            (Some("Alt+↑"), Some("Alt+↓")) => Some("Alt+↑↓".into()),
            (Some(previous), Some(next)) => Some(format!("{previous} {next}")),
            (one, other) => one.or(other).map(String::from),
        }
    }

    /// The hint for going to a place of the list after the prefix, `1-9` while it is the digits.
    pub fn places_label(&self) -> Option<String> {
        let labels: Vec<&str> = (1..=9).filter_map(|n| self.commands.label(Act::Pane(n))).collect();
        match labels[..] {
            [] => None,
            ["1", "2", "3", "4", "5", "6", "7", "8", "9"] => Some("1-9".into()),
            _ => Some(labels.join("")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_written_as_it_is_read() {
        let alt = KeyModifiers::ALT;
        let cases = [
            ("alt+n", KeyCode::Char('n'), alt),
            ("alt+R", KeyCode::Char('R'), alt),
            ("alt+up", KeyCode::Up, alt),
            ("alt+shift+up", KeyCode::Up, alt | KeyModifiers::SHIFT),
            ("ctrl+alt+x", KeyCode::Char('x'), alt | KeyModifiers::CONTROL),
            ("alt++", KeyCode::Char('+'), alt),
            ("+", KeyCode::Char('+'), KeyModifiers::NONE),
            ("f5", KeyCode::F(5), KeyModifiers::NONE),
            ("space", KeyCode::Char(' '), KeyModifiers::NONE),
            (",", KeyCode::Char(','), KeyModifiers::NONE),
            ("f", KeyCode::Char('f'), KeyModifiers::NONE),
        ];
        for (text, code, mods) in cases {
            let key = Key::parse(text).unwrap_or_else(|| panic!("{text}"));
            assert_eq!((key.code, key.mods), (code, mods), "{text}");
            assert_eq!(key.written(), text);
        }
        assert_eq!(Key::parse("Alt+Shift+r"), Key::parse("alt+R"));
        assert_eq!(Key::parse("shift+tab"), Key::parse("backtab"));
        for no in ["", "alt+", "meta+n", "alt+alt+n", "alt+nn", "f13", "shift+1", "alt+ "] {
            assert_eq!(Key::parse(no), None, "{no:?}");
        }
    }

    #[test]
    fn a_key_is_shown_as_it_is_printed() {
        let label = |text| Key::parse(text).map(Key::label);
        for (text, shown) in [
            ("alt+n", "Alt+N"),
            ("alt+R", "Alt+⇧R"),
            ("alt+down", "Alt+↓"),
            ("alt+1", "Alt+1"),
            ("ctrl+f2", "Ctrl+F2"),
            ("R", "R"),
            ("enter", "⏎"),
            ("tab", "tab"),
        ] {
            assert_eq!(label(text).as_deref(), Some(shown), "{text}");
        }
    }

    #[test]
    fn a_chord_needs_just_what_it_names_and_a_command_its_key_alone() {
        let keys = Keymap::default();
        let held = |code, mods| KeyEvent::new(code, mods);
        let (alt, shift) = (KeyModifiers::ALT, KeyModifiers::SHIFT);
        assert_eq!(keys.chord(&held(KeyCode::Char('n'), alt)), Some(Act::New));
        assert_eq!(keys.chord(&held(KeyCode::Char('R'), alt | shift)), Some(Act::Resume));
        assert_eq!(keys.chord(&held(KeyCode::Up, alt)), Some(Act::Previous));
        assert_eq!(keys.chord(&held(KeyCode::Up, alt | shift)), Some(Act::MoveUp));
        // These are the program's: AltGr can arrive as Ctrl with Alt.
        for key in [
            held(KeyCode::Char('n'), alt | KeyModifiers::CONTROL),
            held(KeyCode::Char('n'), KeyModifiers::NONE),
            held(KeyCode::Left, alt),
        ] {
            assert_eq!(keys.chord(&key), None, "{key:?}");
        }
        assert_eq!(
            keys.command(&held(KeyCode::Char('n'), KeyModifiers::CONTROL)),
            Some(Act::New)
        );
        assert_eq!(keys.command(&held(KeyCode::BackTab, shift)), Some(Act::Previous));
        assert_eq!(keys.command(&held(KeyCode::Char('R'), shift)), Some(Act::Resume));
        assert_eq!(keys.command(&held(KeyCode::Char('y'), KeyModifiers::NONE)), None);
    }

    #[test]
    fn chosen_keys_replace_those_of_their_act_and_take_them_from_others() {
        let mut keys = Keymap::default();
        let chosen = [
            (Act::Close, vec![]),
            (Act::New, vec![Key::alt('h'), Key::parse("f2").unwrap()]),
        ];
        keys.chords.choose(&chosen).unwrap();
        assert_eq!(keys.chords.label(Act::Close), None);
        assert_eq!(keys.chords.label(Act::New), Some("Alt+H"));
        assert_eq!(keys.chords.label(Act::Help), None, "its key has gone to another");
        assert_eq!(keys.chords.shown_as("F2"), Some(Act::New));
        assert_eq!(keys.chord(&Key::alt('n').event()), None);

        let twice = [(Act::New, vec![Key::alt('x')]), (Act::Grid, vec![Key::alt('x')])];
        assert_eq!(Keymap::default().chords.choose(&twice), Err((1, Act::New)));
    }

    #[test]
    fn every_act_has_a_name_of_its_own_and_a_key_after_the_prefix() {
        let keys = Keymap::default();
        for act in Act::ALL {
            assert_eq!(Act::named(&act.name()), Some(act), "{act:?}");
            assert!(keys.commands.label(act).is_some(), "{act:?}");
        }
        assert_eq!(keys.switch_label().as_deref(), Some("Alt+↑↓"));
        assert_eq!(keys.places_label().as_deref(), Some("1-9"));
    }
}
