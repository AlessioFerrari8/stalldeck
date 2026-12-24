//! The configuration file, `config.toml` in the user's configuration directory and nowhere else: nothing in a
//! project's folder can change what the keys do or what a program may do. Every key of it is optional. A file
//! that is wrong counts for nothing: the defaults apply, and the line that is wrong is told.

use crate::app::{Osc52, Prefix, Preset};
use crate::command::CommandLine;
use crate::keymap::{Act, Key, Keymap, Table};
use crate::platform;
use crate::pty::Kind;
use crate::ui::theme::Palette;
use clap::ValueEnum;
use crossterm::event::{KeyCode, KeyModifiers};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::ops::Range;
use std::path::PathBuf;
use toml::Spanned;

/// The name of the file in the configuration directory.
pub const FILE: &str = "config.toml";
/// A larger file is not one that somebody wrote.
const CAP: u64 = 64 << 10;
/// The most shares of a limit that can be warned of.
const WARNINGS_MAX: usize = 4;
/// The most agents of one's own: each has a digit in the new pane dialog.
pub const AGENTS_MAX: usize = 9;
/// The longest name of one of them.
const NAME_MAX: usize = 24;
/// The words that the command line reads as its own, also where a pane is asked for.
const SUBCOMMANDS: [&str; 7] = [
    "attach",
    "ls",
    "config",
    "kill-server",
    "help",
    "__daemon",
    "__statusline",
];

/// What the file says; `None` where it says nothing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Config {
    pub theme: Option<Palette>,
    /// How the grid places its panes when a deck starts.
    pub preset: Option<Preset>,
    pub prefix: Option<String>,
    pub history: Option<usize>,
    pub osc52: Option<Osc52>,
    /// Desktop notifications.
    pub desktop: Option<bool>,
    /// The terminal bell.
    pub bell: Option<bool>,
    /// The percentages of a usage limit that are warned of, the lowest first.
    pub warn_at: Option<Vec<u8>>,
    /// The default keys as the file changes them.
    pub keys: Keymap,
    /// Agents of the user's own, each with its name, in the order of the file.
    pub agents: Vec<CommandLine>,
}

/// The file as it was found.
#[derive(Debug)]
pub struct Loaded {
    /// Where it is looked for; None when this user has no configuration directory.
    pub path: Option<PathBuf>,
    pub there: bool,
    pub config: Config,
    /// Why the file does not count, with its path.
    pub error: Option<String>,
}

/// What is wrong in a file, and on which line, the first being 1.
#[derive(Debug, PartialEq, Eq)]
pub struct Wrong {
    pub line: usize,
    pub what: String,
}

/// The settings of a deck that the flags and the file both have a say in.
pub struct Chosen<'a> {
    pub theme: &'a mut Palette,
    pub prefix: &'a mut String,
    pub osc52: &'a mut Osc52,
    pub history: &'a mut usize,
    pub no_notify: &'a mut bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    theme: Option<Spanned<String>>,
    preset: Option<Spanned<String>>,
    prefix: Option<Spanned<String>>,
    history: Option<Spanned<i64>>,
    osc52: Option<Spanned<String>>,
    #[serde(default)]
    notifications: Notifications,
    #[serde(default)]
    limits: Limits,
    #[serde(default)]
    chords: BTreeMap<Spanned<String>, Spanned<toml::Value>>,
    #[serde(default)]
    commands: BTreeMap<Spanned<String>, Spanned<toml::Value>>,
    #[serde(default)]
    agents: Vec<Spanned<Agent>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Agent {
    name: String,
    command: String,
    #[serde(default)]
    args: Vec<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Notifications {
    desktop: Option<bool>,
    bell: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Limits {
    warn_at: Option<Spanned<Vec<u8>>>,
}

/// Reads the file of this user.
pub fn load(env: platform::Env) -> Loaded {
    let path = platform::config_dir(env).map(|dir| dir.join(FILE));
    let mut loaded = Loaded {
        path,
        there: false,
        config: Config::default(),
        error: None,
    };
    let Some(path) = &loaded.path else {
        return loaded;
    };
    let refused = |why: String| Some(format!("{}: {why}", path.display()));
    match platform::read_regular_capped_following(path, CAP) {
        Ok(None) if !path.exists() => {}
        Ok(None) => loaded.error = refused(format!("not a file of at most {} KiB", CAP >> 10)),
        Err(e) => loaded.error = refused(e.to_string()),
        Ok(Some(bytes)) => match String::from_utf8(bytes) {
            Err(_) => loaded.error = refused("not UTF-8".into()),
            Ok(text) => match parse(&text) {
                Ok(config) => loaded.config = config,
                Err(Wrong { line, what }) => loaded.error = refused(format!("line {line}: {what}")),
            },
        },
    }
    loaded.there = loaded.error.is_some() || path.exists();
    loaded
}

/// What the file `text` says.
pub fn parse(text: &str) -> Result<Config, Wrong> {
    let wrong = |span: Range<usize>, what: String| {
        let before = &text.as_bytes()[..span.start.min(text.len())];
        Wrong {
            line: 1 + before.iter().filter(|&&b| b == b'\n').count(),
            what,
        }
    };
    let file: File = toml::from_str(text).map_err(|e| wrong(e.span().unwrap_or_default(), e.message().into()))?;
    let mut config = Config {
        desktop: file.notifications.desktop,
        bell: file.notifications.bell,
        ..Config::default()
    };
    if let Some(theme) = file.theme {
        let named = Palette::from_str(theme.get_ref(), false);
        let why = |_| wrong(theme.span(), "theme is ember, mocha, nord or mono".into());
        config.theme = Some(named.map_err(why)?);
    }
    if let Some(preset) = file.preset {
        let named = Preset::from_str(preset.get_ref(), false);
        let why = |_| wrong(preset.span(), "preset is grid, main, columns or rows".into());
        config.preset = Some(named.map_err(why)?);
    }
    if let Some(osc52) = file.osc52 {
        let named = Osc52::from_str(osc52.get_ref(), false);
        let why = |_| wrong(osc52.span(), "osc52 is off, ask or on".into());
        config.osc52 = Some(named.map_err(why)?);
    }
    let mut prefix = Prefix::parse("ctrl-]");
    if let Some(named) = file.prefix {
        prefix = Prefix::parse(named.get_ref());
        if prefix.is_none() {
            return Err(wrong(named.span(), "prefix is a key with Ctrl, like ctrl-b".into()));
        }
        config.prefix = Some(named.into_inner());
    }
    if let Some(history) = file.history {
        let lines = usize::try_from(*history.get_ref()).ok();
        let lines = lines.filter(|n| (100..=100_000).contains(n));
        let why = || wrong(history.span(), "history is a number of lines from 100 to 100000".into());
        config.history = Some(lines.ok_or_else(why)?);
    }
    if let Some(warn_at) = file.limits.warn_at {
        let shares = warn_at.get_ref();
        let rising = shares.windows(2).all(|two| two[0] < two[1]);
        if shares.len() > WARNINGS_MAX || !rising || !shares.iter().all(|n| (1..=100).contains(n)) {
            let why = format!("warn_at is at most {WARNINGS_MAX} percentages from 1 to 100, each above the one before");
            return Err(wrong(warn_at.span(), why));
        }
        config.warn_at = Some(warn_at.into_inner());
    }
    let chord = |key: Key| {
        if !key.is_chord() {
            return Err("a chord has alt or ctrl, or is a function key: alone it is typed to the pane".to_string());
        }
        if prefix.is_some_and(|prefix| prefix.matches(&key.event())) {
            return Err("that is the prefix".to_string());
        }
        // Fixed, and looked at before the chords: a key pressed out of habit would be a yes.
        if matches!(key.code, KeyCode::Char('y' | 'Y')) && key.mods == KeyModifiers::ALT {
            return Err("that answers the question of a program that asks for the clipboard".to_string());
        }
        Ok(())
    };
    let lost_chord = choose(&mut config.keys.chords, file.chords, chord, &wrong)?;
    let Keymap { chords, commands } = &mut config.keys;
    let command = |key: Key| {
        if prefix.is_some_and(|prefix| prefix.matches(&key.event())) {
            return Err("that is the prefix, which after the prefix is typed to the pane".to_string());
        }
        match chords.chord_of(&key.event()) {
            Some(act) => Err(format!(
                "that is the chord of `{}`, which after the prefix is typed to the pane",
                act.name()
            )),
            None => Ok(()),
        }
    };
    let lost_command = choose(commands, file.commands, command, &wrong)?;
    // Nobody is to find out only in the deck that there is no way out of it.
    if chords.key(Act::Detach).is_none()
        && commands.key(Act::Detach).is_none()
        && let Some(span) = lost_chord.into_iter().chain(lost_command).max_by_key(|span| span.start)
    {
        let why = "this takes the last key that leaves the deck: give `detach` one, or set it to false";
        return Err(wrong(span, why.into()));
    }
    for entry in file.agents {
        let span = entry.span();
        let agent = own_agent(entry.into_inner(), &config.agents).map_err(|why| wrong(span, why))?;
        config.agents.push(agent);
    }
    Ok(config)
}

/// Why `keys` cannot be used with `prefix`, which a flag can make another than the one the file was read with: a
/// chord that is the prefix leaves no way to what is only after it, and after it that key is typed to the pane.
pub fn clash(keys: &Keymap, prefix: Prefix) -> Option<String> {
    let chord = keys.chords.taken_by(prefix).map(|act| ("chord", act));
    let (what, act) = chord.or_else(|| keys.commands.taken_by(prefix).map(|act| ("key after the prefix", act)))?;
    let (prefix, act) = (prefix.label(), act.name());
    Some(format!(
        "the prefix {prefix} is also the {what} of `{act}` in the configuration file: choose another --prefix, or \
         another key there"
    ))
}

/// The agent that `entry` describes, after those in `before`.
fn own_agent(entry: Agent, before: &[CommandLine]) -> Result<CommandLine, String> {
    let Agent { name, command, args } = entry;
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
    if name.is_empty() || name.len() > NAME_MAX || !name.chars().all(plain) {
        return Err(format!(
            "the name of an agent is 1 to {NAME_MAX} letters, digits, `.`, `_` and `-`"
        ));
    }
    // All of these mean something else where a pane is asked for by name.
    if SUBCOMMANDS.contains(&name.as_str()) {
        return Err(format!("`{name}` is a subcommand already"));
    }
    if Kind::parse(&name).is_some() || name == Kind::Command.label() {
        return Err(format!("`{name}` is a kind of pane already"));
    }
    if before.iter().any(|a| a.agent.as_deref() == Some(&name)) {
        return Err(format!("two agents are called `{name}`"));
    }
    if before.len() == AGENTS_MAX {
        return Err(format!("there can be at most {AGENTS_MAX} agents"));
    }
    let agent = CommandLine {
        argv: [command].into_iter().chain(args).collect(),
        agent: Some(name),
    };
    agent.check().map_err(|e| format!("{e:#}"))?;
    Ok(agent)
}

/// Gives the keys of `table` as `named` says, each of them one that `fits`. When that leaves `detach`, which is
/// not named there, without a key, it answers where the last of its keys went to another.
fn choose(
    table: &mut Table,
    named: BTreeMap<Spanned<String>, Spanned<toml::Value>>,
    fits: impl Fn(Key) -> Result<(), String>,
    wrong: &impl Fn(Range<usize>, String) -> Wrong,
) -> Result<Option<Range<usize>>, Wrong> {
    let mut named: Vec<_> = named.into_iter().collect();
    // In the order of the file, so that of two with one key the later line is the wrong one.
    named.sort_by_key(|(name, _)| name.span().start);
    let mut chosen = Vec::new();
    let mut spans = Vec::new();
    for (name, value) in named {
        let act = Act::named(name.get_ref())
            .ok_or_else(|| wrong(name.span(), format!("there is nothing called `{}`", name.get_ref())))?;
        let shape = || wrong(value.span(), "a key, a list of keys, or false to switch it off".into());
        let written = match value.get_ref() {
            toml::Value::Boolean(false) => Vec::new(),
            toml::Value::String(one) => vec![one.as_str()],
            toml::Value::Array(all) => all
                .iter()
                .map(toml::Value::as_str)
                .collect::<Option<_>>()
                .ok_or_else(shape)?,
            _ => return Err(shape()),
        };
        let mut keys = Vec::new();
        for text in written {
            let key = Key::parse(text).ok_or_else(|| wrong(value.span(), format!("`{text}` is no key")))?;
            fits(key).map_err(|why| wrong(value.span(), format!("`{text}`: {why}")))?;
            keys.push(key);
        }
        spans.push(value.span());
        chosen.push((act, keys));
    }
    let had: Vec<Key> = table.keys(Act::Detach).collect();
    table.choose(&chosen).map_err(|(at, other)| {
        let why = format!("a key of `{}` is also given to `{}`", chosen[at].0.name(), other.name());
        wrong(spans[at].clone(), why)
    })?;
    if chosen.iter().any(|(act, _)| *act == Act::Detach) || table.key(Act::Detach).is_some() {
        return Ok(None);
    }
    let taken = chosen
        .iter()
        .zip(spans)
        .rfind(|((_, keys), _)| keys.iter().any(|key| had.contains(key)));
    Ok(taken.map(|(_, span)| span))
}

impl Config {
    /// Puts what the file says where `given` has nothing from a flag or a variable.
    pub fn fill(&self, given: impl Fn(&str) -> bool, chosen: Chosen) {
        if let Some(theme) = self.theme.filter(|_| !given("theme")) {
            *chosen.theme = theme;
        }
        if let Some(prefix) = self.prefix.as_ref().filter(|_| !given("prefix")) {
            chosen.prefix.clone_from(prefix);
        }
        if let Some(osc52) = self.osc52.filter(|_| !given("osc52")) {
            *chosen.osc52 = osc52;
        }
        if let Some(history) = self.history.filter(|_| !given("history")) {
            *chosen.history = history;
        }
        // The flag only switches them off, so there is none that the file could overrule.
        *chosen.no_notify |= self.desktop == Some(false);
    }

    /// This as a file: what has a value, and every key.
    pub fn written(&self) -> String {
        let quoted = |text: &str| toml::Value::String(text.into()).to_string();
        let mut out = String::new();
        let value_name = |value: Option<clap::builder::PossibleValue>| value.map(|v| v.get_name().to_string());
        if let Some(name) = self.theme.and_then(|t| value_name(t.to_possible_value())) {
            let _ = writeln!(out, "theme = {}", quoted(&name));
        }
        if let Some(preset) = self.preset {
            let _ = writeln!(out, "preset = {}", quoted(preset.name()));
        }
        if let Some(prefix) = &self.prefix {
            let _ = writeln!(out, "prefix = {}", quoted(prefix));
        }
        if let Some(history) = self.history {
            let _ = writeln!(out, "history = {history}");
        }
        if let Some(name) = self.osc52.and_then(|o| value_name(o.to_possible_value())) {
            let _ = writeln!(out, "osc52 = {}", quoted(&name));
        }
        out.push_str("\n[notifications]\n");
        for (name, on) in [("desktop", self.desktop), ("bell", self.bell)] {
            if let Some(on) = on {
                let _ = writeln!(out, "{name} = {on}");
            }
        }
        out.push_str("\n[limits]\n");
        if let Some(warn_at) = &self.warn_at {
            let _ = writeln!(out, "warn_at = {warn_at:?}");
        }
        for (title, table) in [("chords", &self.keys.chords), ("commands", &self.keys.commands)] {
            let _ = writeln!(out, "\n[{title}]");
            for act in Act::ALL {
                let keys: Vec<String> = table.keys(act).map(|key| quoted(&key.written())).collect();
                let value = match &keys[..] {
                    [] => "false".to_string(),
                    [one] => one.clone(),
                    all => format!("[{}]", all.join(", ")),
                };
                let _ = writeln!(out, "{} = {value}", act.name());
            }
        }
        for agent in &self.agents {
            let (Some(name), Some((command, args))) = (&agent.agent, agent.argv.split_first()) else {
                continue;
            };
            let args: Vec<String> = args.iter().map(|arg| quoted(arg)).collect();
            let (name, command) = (quoted(name), quoted(command));
            let _ = writeln!(out, "\n[[agents]]\nname = {name}\ncommand = {command}");
            let _ = writeln!(out, "args = [{}]", args.join(", "));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::testing::TempDir;
    use std::ffi::OsString;

    fn chosen(config: &Config, given: &[&str]) -> (Palette, String, Osc52, usize, bool) {
        let mut theme = Palette::Ember;
        let mut prefix = "ctrl-]".to_string();
        let (mut osc52, mut history, mut no_notify) = (Osc52::Off, 5000, false);
        config.fill(
            |id| given.contains(&id),
            Chosen {
                theme: &mut theme,
                prefix: &mut prefix,
                osc52: &mut osc52,
                history: &mut history,
                no_notify: &mut no_notify,
            },
        );
        (theme, prefix, osc52, history, no_notify)
    }

    const FILLED: &str = r#"
theme = "nord"
preset = "main"
prefix = "ctrl-b"
history = 20000
osc52 = "ask"

[notifications]
desktop = false
bell = false

[limits]
warn_at = [50, 90]

[chords]
close = false
new = ["alt+t", "f2"]

[commands]
detach = "D"
"#;

    #[test]
    fn a_file_says_every_setting_and_the_flags_beat_it() {
        let config = parse(FILLED).unwrap();
        assert_eq!(config.bell, Some(false));
        assert_eq!(config.preset, Some(Preset::Main));
        assert_eq!(config.warn_at, Some(vec![50, 90]));
        assert_eq!(config.keys.chords.label(Act::Close), None);
        assert_eq!(config.keys.chords.label(Act::New), Some("Alt+T"));
        assert_eq!(config.keys.commands.label(Act::Detach), Some("D"));
        assert_eq!(
            chosen(&config, &[]),
            (Palette::Nord, "ctrl-b".into(), Osc52::Ask, 20000, true)
        );
        assert_eq!(
            chosen(&config, &["theme", "prefix", "osc52", "history"]),
            (Palette::Ember, "ctrl-]".into(), Osc52::Off, 5000, true)
        );
        assert_eq!(parse("").unwrap(), Config::default());
    }

    #[test]
    fn a_wrong_file_says_which_line_is_wrong() {
        for (text, line, said) in [
            ("theme = \"nord\"\nhistory = 5\n", 2, "history"),
            ("\n\nthem = \"nord\"\n", 3, "them"),
            ("theme = \"solar\"\n", 1, "theme"),
            ("osc52 = \"yes\"\n", 1, "osc52"),
            ("preset = \"spiral\"\n", 1, "preset"),
            ("prefix = \"b\"\n", 1, "prefix"),
            ("history = \"many\"\n", 1, "invalid type"),
            ("[limits]\nwarn_at = [90, 80]\n", 2, "warn_at"),
            ("[limits]\nwarn_at = [0]\n", 2, "warn_at"),
            ("[chords]\nfly = \"alt+f\"\n", 2, "nothing called `fly`"),
            ("[chords]\nnew = \"n\"\n", 2, "typed to the pane"),
            ("[chords]\nnew = \"ctrl+]\"\n", 2, "prefix"),
            // It would say yes to a program that asks for the clipboard.
            ("[chords]\ngrid = \"alt+y\"\n", 2, "clipboard"),
            (
                "osc52 = \"off\"\n[chords]\ngrid = [\"alt+g\", \"alt+shift+y\"]\n",
                3,
                "clipboard",
            ),
            ("[chords]\nnew = true\n", 2, "false to switch it off"),
            ("[chords]\nnew = [\"alt+n\", 3]\n", 2, "false to switch it off"),
            ("[commands]\nnew = \"hyper+n\"\n", 2, "is no key"),
            (
                "[chords]\nzoom = \"alt+x\"\n\nnew = \"alt+x\"\n",
                4,
                "also given to `zoom`",
            ),
            ("[chords]\nnew = \"alt+n\"\nnew = \"alt+m\"\n", 3, "duplicate"),
            ("theme = \"nord\"\n[chords\n", 2, ""),
            // Keys after the prefix that are typed to the pane there, and so would never act.
            (
                "[chords]\ngrid = \"f2\"\ndetach = false\n[commands]\ndetach = \"f2\"\n",
                5,
                "chord of `grid`",
            ),
            ("[commands]\nnew = \"ctrl+]\"\n", 2, "is the prefix"),
            (
                "prefix = \"ctrl-b\"\n[commands]\nnew = \"ctrl+alt+b\"\n",
                3,
                "is the prefix",
            ),
            ("[commands]\ncosts = \"alt+n\"\n", 2, "chord of `new`"),
            // No key left to leave with, and nobody has said that this is meant.
            (
                "[chords]\nwaiting = \"alt+q\"\n[commands]\nmark = [\"q\", \"d\"]\n",
                4,
                "leaves the deck",
            ),
            (
                "[chords]\ndetach = false\n[commands]\nmark = [\"q\", \"d\"]\nzoom = \"x\"\n",
                4,
                "leaves the deck",
            ),
            (
                "[commands]\ndetach = false\n[chords]\nwaiting = \"alt+q\"\n",
                4,
                "leaves the deck",
            ),
        ] {
            let wrong = parse(text).expect_err(text);
            assert_eq!(wrong.line, line, "{text:?}: {wrong:?}");
            assert!(wrong.what.contains(said), "{text:?}: {wrong:?}");
        }
    }

    #[test]
    fn detach_may_be_left_with_one_key_or_switched_off_on_purpose() {
        for text in [
            "[chords]\ndetach = false\n",
            "[chords]\nwaiting = \"alt+q\"\n",
            "[commands]\nmark = [\"q\", \"d\"]\n",
            "[chords]\nwaiting = \"alt+q\"\n[commands]\nmark = \"q\"\n",
            "[chords]\ndetach = false\n[commands]\ndetach = false\n",
        ] {
            parse(text).unwrap_or_else(|wrong| panic!("{text:?}: {wrong:?}"));
        }
    }

    #[test]
    fn what_applies_is_written_as_a_file_that_says_the_same() {
        let said = parse(FILLED).unwrap().written();
        assert_eq!(parse(&said).unwrap().written(), said);
        for line in [
            "close = false",
            "new = [\"alt+t\", \"f2\"]",
            "warn_at = [50, 90]",
            "theme = \"nord\"",
        ] {
            assert!(said.contains(line), "{line}: {said}");
        }
        let defaults = Config::default().written();
        assert_eq!(parse(&defaults).unwrap().written(), defaults);
    }

    #[test]
    fn the_file_is_the_users_and_a_wrong_one_counts_for_nothing() {
        let dir = TempDir::new("config");
        let config_home = dir.path().to_path_buf();
        let env = move |name: &str| (name == "XDG_CONFIG_HOME").then(|| OsString::from(&config_home));
        let loaded = load(&env);
        let path = dir.path().join("stalldeck").join(FILE);
        assert_eq!(
            (loaded.path.as_deref(), loaded.there, loaded.error),
            (Some(path.as_path()), false, None)
        );

        std::fs::create_dir(dir.path().join("stalldeck")).unwrap();
        std::fs::write(&path, "theme = \"nord\"\n").unwrap();
        let loaded = load(&env);
        assert_eq!((loaded.there, loaded.config.theme), (true, Some(Palette::Nord)));

        std::fs::write(&path, "theme = \"nord\"\nnope = 1\n").unwrap();
        let loaded = load(&env);
        assert_eq!(loaded.config, Config::default(), "nothing of a wrong file applies");
        let error = loaded.error.unwrap();
        assert!(error.starts_with(&format!("{}: line 2: ", path.display())), "{error}");

        std::fs::write(&path, vec![b'#'; CAP as usize + 1]).unwrap();
        assert!(load(&env).error.unwrap().contains("at most 64 KiB"));
    }

    #[test]
    fn agents_of_ones_own_have_a_name_a_command_and_its_arguments() {
        let text = "[[agents]]\nname = \"aider\"\ncommand = \"aider\"\nargs = [\"--model\", \"a b\"]\n\
                    [[agents]]\nname = \"mine\"\ncommand = \"/opt/mine\"\n";
        let config = parse(text).unwrap();
        let agents: Vec<_> = config.agents.iter().map(|a| (a.label(), a.argv.clone())).collect();
        assert_eq!(
            agents,
            [
                ("aider".into(), ["aider", "--model", "a b"].map(String::from).into()),
                ("mine".into(), vec!["/opt/mine".to_string()]),
            ]
        );
        let said = config.written();
        assert_eq!(parse(&said).unwrap().agents, config.agents, "{said}");

        let agent = |name: &str| format!("[[agents]]\nname = {name:?}\ncommand = \"x\"\n");
        for (text, line, said) in [
            (agent("a b"), 1, "letters"),
            (agent(""), 1, "letters"),
            (agent(&"a".repeat(25)), 1, "letters"),
            (agent("claude"), 1, "kind of pane"),
            (agent("sh"), 1, "kind of pane"),
            (agent("command"), 1, "kind of pane"),
            (agent("ls"), 1, "subcommand"),
            (agent("help"), 1, "subcommand"),
            (format!("{}\n{}", agent("bb"), agent("bb")), 5, "two agents"),
            ((0..10).map(|n| agent(&format!("a{n}"))).collect(), 28, "at most 9"),
            ("[[agents]]\nname = \"bb\"\ncommand = \"\"\n".into(), 1, "program"),
            ("[[agents]]\nname = \"bb\"\n".into(), 1, "command"),
            (
                "[[agents]]\nname = \"bb\"\ncommand = \"x\"\nshell = true\n".into(),
                4,
                "shell",
            ),
        ] {
            let wrong = parse(&text).expect_err(&text);
            assert_eq!(wrong.line, line, "{text:?}: {wrong:?}");
            assert!(wrong.what.contains(said), "{text:?}: {wrong:?}");
        }
    }
}
