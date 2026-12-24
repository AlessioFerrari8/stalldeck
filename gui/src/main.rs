//! `stalldeck-app`: the deck in a window of its own. It is the terminal's deck, drawn here: the panes, the keys
//! and all that is shown are the library's, and this crate has the letters, the keyboard, the mouse and the
//! clipboard, which a terminal otherwise supplies.

mod boxes;
mod clipboard;
mod colour;
mod fonts;
mod install;
mod keys;
mod notice;
mod path;
mod screen;
mod select;
mod snapshot;
mod window;

use anyhow::{Context, Result, bail};
use clap::parser::ValueSource;
use clap::{ArgMatches, CommandFactory, FromArgMatches, Parser};
use stalldeck::app::{Deck, Osc52, Prefix};
use stalldeck::config::{self, Chosen, Loaded};
use stalldeck::ctl;
use stalldeck::daemon::process::Flags;
use stalldeck::front::{Typed, Way};
use stalldeck::platform;
use stalldeck::proto::{self, TermCaps};
use stalldeck::runtime::Place;
use stalldeck::ui::theme::{self, Depth, Palette};
use stalldeck::wake::Wake;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The stalldeck deck in a window: attaches to the daemon, or starts it.
#[derive(Parser)]
#[command(name = "stalldeck-app", version, about)]
struct Args {
    #[command(flatten)]
    start: Flags,
    /// Key that starts a deck command (Ctrl-] by default), like `ctrl-b`.
    #[arg(long, default_value = "ctrl-]")]
    prefix: String,
    /// Let a program in a pane set the clipboard (`OSC 52`): never, when you say so for each request, or always.
    #[arg(long, value_enum, default_value_t)]
    osc52: Osc52,
    /// Colour theme.
    #[arg(long, value_enum, env = "STALLDECK_THEME", default_value = "ember")]
    theme: Palette,
    /// Opens no window: attaches to the daemon that runs, writes one picture of the deck to this PNG file and
    /// leaves.
    #[arg(long, value_name = "FILE")]
    snapshot: Option<PathBuf>,
    /// The size of that picture in pixels.
    #[arg(long, value_name = "WxH", default_value = "1280x800", value_parser = size, requires = "snapshot")]
    size: (u32, u32),
    /// Puts StallDeck among the applications of this user, with its icon.
    #[arg(long, conflicts_with_all = ["uninstall", "snapshot"])]
    install: bool,
    /// Takes it away again.
    #[arg(long, conflicts_with = "snapshot")]
    uninstall: bool,
}

/// `1280x800`.
fn size(text: &str) -> Result<(u32, u32), String> {
    let side = |text: &str| text.parse().ok().filter(|side| (100..=8000).contains(side));
    let sides = text.split_once('x').and_then(|(w, h)| Some((side(w)?, side(h)?)));
    sides.ok_or_else(|| "two numbers from 100 to 8000, like 1280x800".into())
}

/// Puts what the configuration file says where no flag or variable has a say.
fn settle(args: &mut Args, matches: &ArgMatches) -> Loaded {
    let loaded = config::load(&platform::process_env);
    let given = |id: &str| {
        let source = matches.value_source(id);
        matches!(source, Some(ValueSource::CommandLine | ValueSource::EnvVariable))
    };
    loaded.config.fill(
        given,
        Chosen {
            theme: &mut args.theme,
            prefix: &mut args.prefix,
            osc52: &mut args.osc52,
            history: &mut args.start.history,
            no_notify: &mut args.start.no_notify,
        },
    );
    loaded
}

fn typed(matches: &ArgMatches) -> Typed {
    let typed = |id: &str| matches.value_source(id) == Some(ValueSource::CommandLine);
    Typed {
        history: typed("history"),
        interval: typed("interval"),
        home: typed("home"),
        no_notify: typed("no_notify"),
    }
}

fn main() -> Result<()> {
    let matches = Args::command().get_matches();
    let mut args = Args::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    if args.install || args.uninstall {
        return install::run(args.install);
    }
    let loaded = settle(&mut args, &matches);
    // Before the first frame: a window shows every colour.
    theme::init(args.theme, Depth::Truecolor);
    let setup = setup(&args, typed(&matches)).and_then(|(way, mut deck)| {
        if let Some(why) = config::clash(&loaded.config.keys, deck.prefix) {
            bail!("{why}");
        }
        deck.keys = loaded.config.keys;
        deck.preset = loaded.config.preset.unwrap_or_default();
        deck.set_agents(loaded.config.agents);
        if let Some(why) = &loaded.error {
            eprintln!("stalldeck-app: {why}");
        }
        deck.wrong_config = loaded.error;
        Ok((way, deck))
    });
    match &args.snapshot {
        Some(file) => {
            let (way, deck) = setup?;
            snapshot::take(way, deck, args.size, file)
        }
        None => window::run(setup),
    }
}

/// The deck to show and its way to the daemon.
fn setup(args: &Args, typed: Typed) -> Result<(Way, Deck)> {
    let way = way(args, typed)?;
    let mut deck = Deck::new(prefix(&args.prefix)?, way.cwd.clone());
    (deck.env, _) = platform::client_env();
    deck.osc52 = args.osc52;
    Ok((way, deck))
}

fn prefix(text: &str) -> Result<Prefix> {
    Prefix::parse(text).with_context(|| format!("bad --prefix `{text}`: try ctrl-b or ctrl-]"))
}

/// How this window gets to its daemon.
fn way(args: &Args, typed: Typed) -> Result<Way> {
    let me = std::env::current_exe().context("cannot find where this program is")?;
    Ok(Way {
        exe: stalldeck(&me)?,
        place: Place::find(&platform::process_env, args.start.socket.as_deref())?,
        // A picture is of what is there.
        starts: args.snapshot.is_none(),
        start: args.start.clone(),
        typed,
        cwd: std::env::current_dir().context("cannot read the current directory")?,
        term: TermCaps {
            depth: proto::Depth::True,
            ..ctl::TERM
        },
        wake: Arc::new(Wake::default()),
        daemon_env: Vec::new(),
    })
}

/// The program that is the daemon: `stalldeck`, which is installed beside this one, `me`. This one cannot be
/// it: Claude's status line runs the daemon's program every few seconds, and it is to be a small one.
fn stalldeck(me: &Path) -> Result<PathBuf> {
    let beside = me.with_file_name("stalldeck");
    if beside.is_file() {
        return Ok(beside);
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let on_path = std::env::split_paths(&path).map(|dir| dir.join("stalldeck"));
    match on_path.into_iter().find(|exe| exe.is_file()) {
        Some(exe) => Ok(exe),
        None => bail!("cannot find the program stalldeck: install it beside {}", me.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<(Args, Typed), clap::Error> {
        let words = ["stalldeck-app"].into_iter().chain(line.split_whitespace());
        let matches = Args::command().try_get_matches_from(words)?;
        Ok((Args::from_arg_matches(&matches)?, typed(&matches)))
    }

    #[test]
    fn it_takes_the_flags_of_the_terminal_program() {
        let (args, typed) = parse("--socket /s --home /h --no-notify").unwrap();
        assert_eq!(args.start.socket.as_deref(), Some(Path::new("/s")));
        assert_eq!(args.start.home.as_deref(), Some(Path::new("/h")));
        assert!(args.start.no_notify && typed.no_notify && typed.home && !typed.history);
        assert!(parse("--no-such-flag").is_err());
    }

    #[test]
    fn a_picture_has_a_size() {
        assert_eq!(parse("--snapshot a.png").unwrap().0.size, (1280, 800));
        assert_eq!(parse("--snapshot a.png --size 640x480").unwrap().0.size, (640, 480));
        for bad in [
            "--size 640x480",
            "--snapshot a.png --size 640",
            "--snapshot a.png --size 9x9",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_daemons_program_is_the_one_beside_this() {
        let dir = std::env::temp_dir().join(format!("stalldeck-app-beside-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("stalldeck"), "").unwrap();
        let found = stalldeck(&dir.join("stalldeck-app"));
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found.unwrap(), dir.join("stalldeck"));
    }
}
