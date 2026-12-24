use anyhow::{Context, Result, bail};
use chrono::Utc;
use clap::error::ErrorKind;
use clap::parser::ValueSource;
use clap::{ArgGroup, ArgMatches, CommandFactory, FromArgMatches, Parser, Subcommand};
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste, EnableFocusChange,
    EnableMouseCapture, Event, KeyEventKind, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use ratatui::layout::Rect;
use stalldeck::app::{Action, Deck, Opening, Osc52, Prefix};
use stalldeck::client::Link;
use stalldeck::clip;
use stalldeck::command::CommandLine;
use stalldeck::config::{self, Chosen, Config, Loaded};
use stalldeck::ctl::{self, END};
use stalldeck::daemon::process::{self, Flags};
use stalldeck::front::{GOODBYE, TURN, Typed, Way, on_mouse};
use stalldeck::hub::clean_name;
use stalldeck::keymap::Act;
use stalldeck::keys;
use stalldeck::layout;
use stalldeck::limits::tap::Tapped;
use stalldeck::limits::warn::Warnings;
use stalldeck::platform::{self, Tty, TtyWatch};
use stalldeck::proto::{self, TermCaps};
use stalldeck::pty::Kind;
use stalldeck::runtime::{self, Place};
use stalldeck::ui;
use stalldeck::ui::theme::{self, Depth, Palette};
use stalldeck::wake::Wake;
use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Several AI coding agents in one terminal, with live context, cost and status for each.
#[derive(Parser)]
#[command(version, about)]
#[command(group(ArgGroup::new("saved").args(["layout", "last"])))]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    /// Panes to open at start: `claude`, `gemini:~/proj`, `codex`, `agy`, `opencode`, `shell`, each optionally
    /// followed by `=name` (`claude:~/api=review`). The directory defaults to the current one.
    /// With a layout, these open after its panes.
    specs: Vec<String>,
    /// A command to run in a pane of its own, in the current directory, like `stalldeck -- npm run dev`. The
    /// words are passed to the program as they are, with no shell.
    #[arg(last = true, value_name = "COMMAND")]
    run: Vec<String>,
    /// Open the panes of a saved layout (saved with the prefix and `w`).
    #[arg(long, short = 'l', value_name = "NAME", conflicts_with = "last")]
    layout: Option<String>,
    /// Open the panes that were open last.
    #[arg(long)]
    last: bool,
    /// With --layout or --last: ask each agent to continue the session it had, instead of
    /// starting a new one.
    #[arg(long, requires = "saved")]
    resume: bool,
    /// Key that starts a deck command (Ctrl-] by default), like `ctrl-b`.
    #[arg(long, default_value = "ctrl-]")]
    prefix: String,
    #[command(flatten)]
    start: Flags,
    /// Do not ring the terminal bell on alerts.
    #[arg(long)]
    no_bell: bool,
    /// Let a program in a pane set the clipboard (`OSC 52`): never, when you say so for each request, or always.
    #[arg(long, value_enum, default_value_t)]
    osc52: Osc52,
    /// Print what each session cost on leaving the deck.
    #[arg(long)]
    summary: bool,
    /// Colour theme. NO_COLOR, when set, forces mono.
    #[arg(long, value_enum, env = "STALLDECK_THEME", default_value = "ember")]
    theme: Palette,
    /// Colours the terminal can show. Detected from $COLORTERM and $TERM when left out.
    #[arg(long, value_enum)]
    color: Option<DepthArg>,
    /// Which start-up flags were typed, for a daemon that runs already.
    #[arg(skip)]
    typed: Typed,
    /// Which of the settings that the configuration file also has came from a flag or a variable.
    #[arg(skip)]
    given: Vec<&'static str>,
}

/// What is asked for in words. The name of a pane's kind is never one of these.
#[derive(Subcommand, Debug, PartialEq)]
enum Command {
    /// Attach to the daemon that is running. Only `stalldeck` without a subcommand starts one.
    Attach,
    /// List the panes of the running daemon.
    Ls,
    /// Say where the configuration file is and what applies, with the flags given here.
    Config,
    /// End the running daemon and the programs in its panes.
    ///
    /// A background job that a shell has let go of (nohup, disown, setsid) goes on, and nothing lists it.
    KillServer {
        /// Do not ask when programs are still running.
        #[arg(long)]
        yes: bool,
    },
    /// The daemon itself, which a client starts.
    #[command(name = "__daemon", hide = true)]
    Daemon(Flags),
}

/// The subcommands that are a deck, or say what one would do: they take its flags.
const DECK_LIKE: [&str; 2] = ["attach", "config"];

/// The arguments of the deck that `attach` does not take: they open panes.
const OPENS_PANES: [&str; 5] = ["specs", "run", "layout", "last", "resume"];

/// The deck's arguments that `attach` takes: all that open no panes.
fn attach_takes(command: &clap::Command) -> impl Iterator<Item = &clap::Arg> {
    command
        .get_arguments()
        .filter(|a| !OPENS_PANES.contains(&a.get_id().as_str()))
}

/// The shape of the command line. What `attach` and `config` take can be typed after their name as well as
/// before it.
fn command() -> clap::Command {
    let mut command = Args::command();
    // `--socket` is global, and stands there already.
    let own: Vec<clap::Arg> = attach_takes(&command).filter(|a| !a.is_global_set()).cloned().collect();
    for name in DECK_LIKE {
        command = command.mut_subcommand(name, |of| of.args(own.clone()));
    }
    command
}

/// The line of an `attach` or `config` with all that was typed before the name, which is how it is read. Of a
/// flag typed on both sides the one after the name counts.
fn all_before(name: &str, before: &ArgMatches, after: &ArgMatches) -> Vec<OsString> {
    let mut line = vec![OsString::from("stalldeck")];
    let command = Args::command();
    for arg in attach_takes(&command) {
        let id = arg.get_id().as_str();
        let typed = [after, before].into_iter().find(|matches| was_typed(matches, id));
        let (Some(matches), Some(long)) = (typed, arg.get_long()) else {
            continue;
        };
        if !arg.get_action().takes_values() {
            line.push(format!("--{long}").into());
            continue;
        }
        for value in matches.get_raw(id).into_iter().flatten() {
            let mut word = OsString::from(format!("--{long}="));
            word.push(value);
            line.push(word);
        }
    }
    line.push(name.into());
    line
}

/// Whether `id` was typed, and is not there as a default or from a variable.
fn was_typed(matches: &ArgMatches, id: &str) -> bool {
    matches.value_source(id) == Some(ValueSource::CommandLine)
}

/// The command line. A flag of the deck beside a subcommand is a mistake that is not passed over: only
/// `--socket` means something to all of them, and `attach`, which is a deck, takes those that open nothing.
fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Args, clap::Error> {
    let mut command = command();
    let mut matches = command.try_get_matches_from_mut(args)?;
    if let Some(subcommand) = matches.subcommand_name() {
        let taken = |id: &str| id == "socket" || DECK_LIKE.contains(&subcommand) && !OPENS_PANES.contains(&id);
        let stray = command
            .get_arguments()
            .find(|a| !taken(a.get_id().as_str()) && was_typed(&matches, a.get_id().as_str()));
        if let Some(stray) = stray {
            let text = format!("`{stray}` cannot be used with `{subcommand}`");
            return Err(command.error(ErrorKind::ArgumentConflict, text));
        }
    }
    for name in DECK_LIKE {
        if let Some(after) = matches.subcommand_matches(name) {
            let line = all_before(name, &matches, after);
            matches = command.try_get_matches_from_mut(line)?;
            break;
        }
    }
    let typed = |id: &str| was_typed(&matches, id);
    let typed = Typed {
        history: typed("history"),
        interval: typed("interval"),
        home: typed("home"),
        no_notify: typed("no_notify"),
    };
    let given = ["theme", "prefix", "osc52", "history"].into_iter().filter(|id| {
        let source = matches.value_source(id);
        matches!(source, Some(ValueSource::CommandLine | ValueSource::EnvVariable))
    });
    let given = given.collect();
    let mut args = Args::from_arg_matches(&matches)?;
    args.typed = typed;
    args.given = given;
    Ok(args)
}

/// Reads the configuration file and puts what it says where no flag or variable has a say.
fn settle(args: &mut Args) -> Loaded {
    let loaded = config::load(&platform::process_env);
    let given = |id: &str| args.given.contains(&id);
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
    args.no_bell |= loaded.config.bell == Some(false);
    loaded
}

/// `stalldeck config`: where the file is and what applies, written as a file that says just that. False when the
/// file is wrong.
fn say_config(args: &mut Args, out: &mut dyn Write) -> Result<bool> {
    let loaded = settle(args);
    let shares = loaded
        .config
        .warn_at
        .clone()
        .unwrap_or_else(|| Warnings::default().shares().into());
    let applies = Config {
        theme: Some(args.theme),
        preset: Some(loaded.config.preset.unwrap_or_default()),
        prefix: Some(args.prefix.clone()),
        history: Some(args.start.history),
        osc52: Some(args.osc52),
        desktop: Some(!args.start.no_notify),
        bell: Some(!args.no_bell),
        warn_at: Some(shares),
        keys: loaded.config.keys,
        agents: loaded.config.agents,
    };
    match &loaded.path {
        Some(path) if loaded.there => writeln!(out, "# {}", path.display())?,
        Some(path) => writeln!(out, "# {} is not there: the defaults apply", path.display())?,
        None => writeln!(out, "# {}: the defaults apply", platform::config_dir_missing())?,
    }
    if let Some(why) = &loaded.error {
        writeln!(out, "# wrong, so nothing of it applies: {why}")?;
    }
    let clash = Prefix::parse(&args.prefix).and_then(|prefix| config::clash(&applies.keys, prefix));
    if let Some(why) = &clash {
        writeln!(out, "# {why}")?;
    }
    write!(out, "{}", applies.written())?;
    Ok(loaded.error.is_none() && clash.is_none())
}

/// Does what the command line asks for. The exit code is 0 when it has been done, and 1 when not.
fn run_command(args: &mut Args) -> Result<ExitCode> {
    let socket = args.start.socket.clone();
    let place = || Place::find(&platform::process_env, socket.as_deref());
    let out = &mut std::io::stdout();
    let done = match &args.command {
        None => return deck(args, true),
        Some(Command::Attach) => return deck(args, false),
        Some(Command::Config) => say_config(args, out),
        Some(Command::Ls) => ctl::ls(&place()?, out).map(|()| true),
        Some(Command::KillServer { yes }) => ctl::kill_server(&place()?, *yes, &mut std::io::stdin().lock(), out),
        Some(Command::Daemon(flags)) => process::run(flags).map(|()| true),
    };
    done.map(|done| if done { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum DepthArg {
    /// 24-bit colour.
    Truecolor,
    /// The xterm 256-colour palette.
    #[value(name = "256")]
    Ansi256,
    /// The 16 named colours.
    #[value(name = "16")]
    Ansi16,
}

/// The palette and depth to draw with: flags first, then the environment.
fn look(args: &Args) -> (Palette, Depth) {
    let env = |k: &str| std::env::var(k).ok();
    let palette = if env("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        Palette::Mono
    } else {
        args.theme
    };
    let depth = match args.color {
        Some(DepthArg::Truecolor) => Depth::Truecolor,
        Some(DepthArg::Ansi256) => Depth::Ansi256,
        Some(DepthArg::Ansi16) => Depth::Ansi16,
        None => theme::detect_depth(env("COLORTERM").as_deref(), env("TERM").as_deref()),
    };
    (palette, depth)
}

/// `kind[:dir][=name]`, where a kind is a built-in one or one of `agents`, by its name. What follows the last `=` is a name only when it holds no `/`, so a
/// directory with `=` in it still works (`shell:/a=b/c`).
fn parse_spec(spec: &str, cwd: &std::path::Path, agents: &[CommandLine]) -> Result<Opening> {
    let (spec, name) = match spec.rsplit_once('=') {
        Some((rest, name)) if !name.is_empty() && !name.contains('/') => (rest, clean_name(name)),
        _ => (spec, None),
    };
    let (kind, dir) = match spec.split_once(':') {
        Some((k, d)) => (k, Some(d)),
        None => (spec, None),
    };
    let own = agents.iter().find(|a| a.agent.as_deref() == Some(kind));
    let (kind, runs) = match (Kind::parse(kind), own) {
        (Some(built_in), _) => (built_in, None),
        (None, Some(agent)) => (Kind::Command, Some(agent.clone())),
        (None, None) => {
            let mut known = vec!["claude", "gemini", "codex", "agy", "opencode", "shell"];
            known.extend(agents.iter().filter_map(|a| a.agent.as_deref()));
            bail!("unknown pane `{kind}`: use one of {}", known.join(", "));
        }
    };
    let cwd = match dir {
        Some(d) => stalldeck::app::expand_home(d),
        None => cwd.to_path_buf(),
    };
    Ok(Opening { kind, runs, cwd, name })
}

/// The panes that the command line asks for, in the order they are typed, and last the command after `--`.
fn openings(specs: &[String], run: &[String], cwd: &std::path::Path, agents: &[CommandLine]) -> Result<Vec<Opening>> {
    let openings: Result<Vec<Opening>> = specs.iter().map(|spec| parse_spec(spec, cwd, agents)).collect();
    let mut openings = openings?;
    if !run.is_empty() {
        let runs = CommandLine {
            argv: run.to_vec(),
            agent: None,
        };
        runs.check()?;
        openings.push(Opening {
            kind: Kind::Command,
            runs: Some(runs),
            cwd: cwd.to_path_buf(),
            name: None,
        });
    }
    Ok(openings)
}

/// What the daemon is told of this terminal: how many colours it shows. Its two colours are not known here, and
/// the daemon does not use them.
fn term_caps(palette: Palette, depth: Depth) -> TermCaps {
    let depth = match (palette, depth) {
        (Palette::Mono, _) => proto::Depth::Mono,
        (_, Depth::Ansi16) => proto::Depth::C16,
        (_, Depth::Ansi256) => proto::Depth::C256,
        (_, Depth::Truecolor) => proto::Depth::True,
    };
    TermCaps { depth, ..ctl::TERM }
}

/// Opens what the command line asks for, before the first draw. A layout that is refused is an error, a pane
/// that is refused is only told of, and the others still open. The daemon has `limit` for each, and when it
/// does not answer one it is asked for no more.
fn open_panes(
    deck: &mut Deck,
    link: &mut Link,
    saved: Option<(&str, bool)>,
    specs: Vec<Opening>,
    limit: Duration,
) -> Result<()> {
    if let Some((name, resume)) = saved {
        deck.load_layout(name, resume);
        if let Some(why) = deck.wait_for_answers(link, limit)? {
            bail!("{why}");
        }
    }
    // The first that opens, unless a layout has a focus of its own.
    let mut focus = saved.is_none();
    for opening in specs {
        // A layout that asks before it runs commands opens where no pane is: these come after it.
        if deck.asks_to_run() {
            deck.open_when_loaded(opening);
            continue;
        }
        let refused = match deck.open(opening, focus) {
            Ok(()) => deck.wait_for_answers(link, limit)?,
            Err(e) => Some(format!("{e:#}")),
        };
        match refused {
            Some(why) => deck.flash(why),
            None => focus = false,
        }
    }
    Ok(())
}

/// What is said on leaving, when `running` programs go on in the daemon. `unsent` says that something typed
/// was still waiting for it, see [`Deck::holds_typing`], and `taken` that it took all it was sent.
fn detached(running: usize, unsent: bool, taken: bool) -> String {
    let said = match running {
        0 => "detached".into(),
        1 => "detached · 1 agent running".into(),
        n => format!("detached · {n} agents running"),
    };
    match (unsent, taken) {
        (true, _) => format!("{said} · what you typed was still waiting for the daemon and is dropped"),
        // What it did not take need not be typing.
        (false, false) => {
            format!("{said} · the daemon did not take all it was sent: what you typed last may be lost")
        }
        (false, true) => said,
    }
}

/// Panics of threads other than the main one, printed once the terminal is restored.
static LATE_PANICS: Mutex<LatePanics> = Mutex::new(LatePanics::new());

/// The late panics kept, at most this many distinct ones: a panic that repeats every poll (a
/// caught one goes through the hook too) must not grow memory or flood the exit.
const LATE_MAX: usize = 16;

/// The first `LATE_MAX` distinct panic messages, and how many others there were.
struct LatePanics {
    kept: Vec<String>,
    more: usize,
}

impl LatePanics {
    const fn new() -> LatePanics {
        LatePanics {
            kept: Vec::new(),
            more: 0,
        }
    }

    fn push(&mut self, message: String) {
        if self.kept.len() < LATE_MAX && !self.kept.contains(&message) {
            self.kept.push(message);
        } else {
            self.more += 1;
        }
    }

    /// What to print at exit: the kept messages, then `(+K more)` when some were not kept.
    fn lines(&self) -> Vec<String> {
        let mut lines = self.kept.clone();
        if self.more > 0 {
            lines.push(format!("(+{} more)", self.more));
        }
        lines
    }
}

/// `stalldeck __statusline [--agy] [LIMITS_DIR]`, which Claude's status line, or agy's, runs: before
/// clap and before the terminal check. It exits 0 and prints nothing, whatever happens, a panic
/// included.
fn statusline(of: Tapped, dir: Option<PathBuf>) -> ! {
    std::panic::set_hook(Box::new(|_| {}));
    let _ = std::panic::catch_unwind(|| stalldeck::limits::tap::run_statusline(of, dir));
    std::process::exit(0)
}

fn main() -> Result<ExitCode> {
    let mut raw = std::env::args_os().skip(1);
    if raw.next().is_some_and(|a| a == "__statusline") {
        let mut next = raw.next();
        let mut of = Tapped::Claude;
        if next.as_ref().is_some_and(|a| a == "--agy") {
            of = Tapped::Agy;
            next = raw.next();
        }
        statusline(of, next.map(PathBuf::from));
    }
    let mut args = parse_args(std::env::args_os()).unwrap_or_else(|e| e.exit());
    run_command(&mut args)
}

/// The deck, on this terminal. With `starts` a daemon is started when there is none.
fn deck(args: &mut Args, starts: bool) -> Result<ExitCode> {
    let loaded = settle(args);
    // Printed before the screen is taken, where it stays to be read; the deck has it in its alert log. And
    // before anything is refused: an agent of one's own is unknown while the file that names it does not count.
    if let Some(why) = &loaded.error {
        eprintln!("stalldeck: {why}");
    }
    let start = &args.start;
    let prefix =
        Prefix::parse(&args.prefix).with_context(|| format!("bad --prefix `{}`: try ctrl-b or ctrl-]", args.prefix))?;
    if let Some(why) = config::clash(&loaded.config.keys, prefix) {
        bail!("{why}");
    }
    let cwd = std::env::current_dir().context("cannot read the current directory")?;
    let openings = openings(&args.specs, &args.run, &cwd, &loaded.config.agents)?;
    let saved = args.layout.as_deref().or(args.last.then_some(layout::LAST));
    if let Some(name) = saved {
        layout::check_name(name)?;
    }
    if !std::io::stdout().is_terminal() {
        bail!("stalldeck needs a terminal");
    }
    let wake = Arc::new(Wake::default());
    let (palette, depth) = look(args);
    theme::init(palette, depth);
    // crossterm honours NO_COLOR by printing every colour change as an empty `ESC [ m`, which
    // resets bold and reverse video too. NO_COLOR has already chosen the mono theme, which
    // draws with attributes, so the colour codes it still sends must go through as they are.
    crossterm::style::Colored::set_ansi_color_disabled(false);

    // All that can go wrong with the daemon does so before the screen changes, and is a plain error.
    let mut deck = Deck::new(prefix, cwd.clone());
    deck.keys = loaded.config.keys;
    deck.preset = loaded.config.preset.unwrap_or_default();
    deck.set_agents(loaded.config.agents);
    deck.wrong_config.clone_from(&loaded.error);
    deck.bell = !args.no_bell;
    deck.osc52 = args.osc52;
    let (env, left_out) = platform::client_env();
    deck.env = env;
    // Panes start at the size the first frame gives them.
    let (width, height) = crossterm::terminal::size().context("cannot tell the size of the terminal")?;
    let body = ui::layout(Rect::new(0, 0, width, height), &deck).body;
    let inside = ui::inside(body);
    deck.pane_size = (inside.height.max(2), inside.width.max(2));
    let way = Way {
        exe: std::env::current_exe().context("cannot find the program to start the daemon with")?,
        place: Place::find(&platform::process_env, start.socket.as_deref())?,
        starts,
        start: start.clone(),
        typed: args.typed,
        cwd,
        term: term_caps(palette, depth),
        wake,
        daemon_env: Vec::new(),
    };
    if way.place.is_around(&platform::process_env) {
        let help = deck.key_for(Act::Help);
        let help = help.map_or(String::new(), |key| format!("press {key} for its commands, "));
        bail!(
            "this is a pane of the running deck: {help}use --socket for another daemon, or unset {} if this is not \
             a pane",
            runtime::PANE_OF
        );
    }
    // Ctrl-C ends the program while it waits here.
    let (mut link, unheeded) = way.attach(&mut deck, || false)?;
    // Before the screen is taken, where it stays to be read.
    if let Some(said) = unheeded {
        eprintln!("stalldeck: {said}");
    }
    if let Err(e) = open_panes(
        &mut deck,
        &mut link,
        saved.map(|name| (name, args.resume)),
        openings,
        END,
    ) {
        link.detach(GOODBYE);
        return Err(e);
    }
    if !left_out.is_empty() {
        // Never the values, which can be secrets.
        let text = format!(
            "not passed on to new panes, since not UTF-8 or too long: {}",
            left_out.join(", ")
        );
        eprintln!("stalldeck: {text}");
        deck.flash(text);
    }

    // Not before: until here there is no screen to restore, and Ctrl-C or a signal ends the deck at once, also
    // while it waits for a daemon that hangs.
    let stop = Arc::new(AtomicBool::new(false));
    platform::register_shutdown(&stop).context("cannot listen for signals")?;
    // ratatui::try_init installs a panic hook that restores the terminal.
    let mut terminal = ratatui::try_init().context("cannot open the terminal")?;
    // What a terminal without the protocol sends for some chords is read as another key (see
    // [`keys::from_legacy_terminal`]). One that does not answer is taken to be such.
    let legacy = !matches!(crossterm::terminal::supports_keyboard_enhancement(), Ok(true));
    let _ = execute!(
        std::io::stdout(),
        EnableMouseCapture,
        EnableBracketedPaste,
        EnableFocusChange,
        PushKeyboardEnhancementFlags(keyboard_flags())
    );
    // That hook restores raw mode and the screen, but not the modes switched on above:
    // without this a panic would leave the shell printing mouse reports.
    // The hook runs on the thread that panics. Only the main thread's panic ends the deck: a
    // pane's reader that panics ends that pane alone, and restoring the terminal under a deck
    // that keeps drawing would leave it in cooked mode, echoing keys, with Ctrl-C reaching the
    // deck as a signal. Such a message would also land on top of the frame, so it waits until
    // the screen is back.
    let restore_screen = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().name() != Some("main") {
            if let Ok(mut late) = LATE_PANICS.lock() {
                late.push(info.to_string());
            }
            return;
        }
        restore_modes();
        restore_screen(info);
    }));
    let tty = TtyWatch::open();
    let result = run(&mut terminal, &mut deck, &mut link, &way, &stop, tty.as_ref(), legacy);
    restore_modes();
    // Not `ratatui::restore`, whose `eprintln!` would panic on a terminal that is gone.
    if let Err(e) = ratatui::try_restore() {
        let _ = writeln!(std::io::stderr(), "stalldeck: cannot restore the terminal: {e}");
    }
    for late in LATE_PANICS.lock().map(|l| l.lines()).unwrap_or_default() {
        let _ = writeln!(std::io::stderr(), "stalldeck: a thread panicked: {late}");
    }
    // Once the screen is back: also after a signal, which ends `run` too. With the terminal gone the writes
    // fail, and that is fine.
    let out = &mut std::io::stdout();
    if args.summary {
        let _ = ctl::write_summary(out, &deck.remote.summary());
    }
    match &deck.lost {
        Some(why) => {
            let after = way.what_became(&deck, &link).map(|what| format!("; {what}"));
            let _ = writeln!(std::io::stderr(), "stalldeck: {why}{}", after.unwrap_or_default());
        }
        None => {
            let (running, unsent) = (deck.running(), deck.holds_typing());
            let taken = deck.detach(link, GOODBYE);
            let _ = writeln!(out, "{}", detached(running, unsent, taken));
        }
    }
    result.map(|()| ExitCode::SUCCESS)
}

/// Has the terminal the deck runs in put `text` on the clipboard. It is encoded here again: nothing of what a
/// program in a pane wrote reaches that terminal as it was (spec §3.3).
fn copy_to_terminal(text: &str) {
    let mut out = std::io::stdout();
    let coded = stalldeck::reported::to_base64(text.as_bytes());
    let _ = write!(out, "\x1b]52;c;{coded}\x07").and_then(|()| out.flush());
}

/// Puts what the user has copied on their clipboard (see [`clip`]). This does not wait for `--osc52`, which is
/// about what programs ask.
fn copy_out(deck: &mut Deck, text: &str) {
    match clip::route(|name| std::env::var_os(name)) {
        clip::Route::Helper(helper) => {
            if let Err(e) = clip::feed(&helper, text, CLIPBOARD_WAIT) {
                deck.flash(format!("not copied by wl-copy: {e}"));
            }
        }
        clip::Route::Terminal => {}
        clip::Route::Ignored => deck.flash("not copied: this terminal ignores OSC 52, and wl-copy is not there"),
    }
    copy_to_terminal(text);
}

/// How long the clipboard program is waited for.
const CLIPBOARD_WAIT: Duration = Duration::from_secs(2);

/// What the terminal is asked for of the kitty keyboard protocol, so that keys such as Shift+Enter arrive as
/// themselves: codes that cannot be mistaken, and with them the shifted key, from which crossterm has the
/// capital or the sign that a chord names. A terminal that does not know the protocol ignores the request
/// (GNOME's VTE, which sends Enter for Shift+Enter whatever it is asked).
fn keyboard_flags() -> KeyboardEnhancementFlags {
    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
}

/// Switches off what the deck asked of the terminal beyond raw mode and its own screen.
fn restore_modes() {
    let _ = execute!(
        std::io::stdout(),
        PopKeyboardEnhancementFlags,
        DisableBracketedPaste,
        DisableFocusChange,
        DisableMouseCapture
    );
}

/// The event loop. `tty`, when the deck could open its terminal, is watched for a hang-up, which
/// ends the loop like `d` does; without it the deck relies on `SIGHUP` alone. `legacy` is whether the
/// terminal lacks the kitty keyboard protocol.
fn run(
    terminal: &mut ratatui::DefaultTerminal,
    deck: &mut Deck,
    link: &mut Link,
    way: &Way,
    stop: &AtomicBool,
    tty: Option<&TtyWatch>,
    legacy: bool,
) -> Result<()> {
    let gone = || is_gone(tty);
    // When what was drawn is out of date though nothing came: its times are, or an alert has been shown enough.
    let mut next_draw = Instant::now();
    // How often `wake` had been raised when the last frame was begun.
    let mut drawn = 0;
    // Whether the last turn left messages for this one.
    let mut more = false;
    // When something was last typed.
    let mut typed: Option<Instant> = None;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        // Read before what has come is taken: what comes after this is seen in the next turn.
        let raised = way.wake.count();
        let news = raised != drawn || more;
        more = deck.exchange(link);
        // Before the frame, which then says if the text went nowhere.
        if let Some(copied) = deck.copied.take() {
            copy_out(deck, &copied.text);
        }
        if deck.pending_detach {
            return Ok(());
        }
        if news || Instant::now() >= next_draw {
            drawn = raised;
            if let Err(e) = terminal.draw(|f| ui::render(f, deck, Utc::now())) {
                // A terminal that hung up mid-frame is an end, not an error.
                return if gone() { Ok(()) } else { Err(e.into()) };
            }
            next_draw = Instant::now() + ui::steady_for(deck, Utc::now());
            deck.report_view();
            deck.send(link);
            // After the frame, so the bell never lands in the middle of one.
            if std::mem::take(&mut deck.pending_bell) {
                let mut out = std::io::stdout();
                let _ = out.write_all(b"\x07").and_then(|()| out.flush());
            }
            if let Some(text) = deck.pending_copy.take() {
                copy_to_terminal(&text);
            }
        }
        // For a moment after a key its echo is what is waited for, and not the next key: the echo comes
        // from the daemon, and the wait for the terminal does not end for it.
        let echo_until = typed.map(|at| at + TURN).filter(|&until| Instant::now() < until);
        let limit = if more || echo_until.is_some() {
            Duration::ZERO
        } else {
            TURN
        };
        let ready = match tty {
            Some(tty) => match platform::tty_state(tty, limit)? {
                Tty::Gone => return Ok(()),
                // crossterm is asked even when the wait saw no input. A resize reaches it as a
                // wake-up of its own (a signal, which may also have cut the wait short), and its
                // reader returns the resize as soon as it sees it: left until keys arrive too,
                // their wake-up is dropped, and they stay unread until another key comes.
                Tty::Quiet => crossterm::event::poll(Duration::ZERO)?,
                // Bytes may be half an escape sequence: crossterm decides whether they are an
                // event. If it lost their wake-up anyway, the terminal keeps saying there is
                // input: a pause keeps the loop from spinning until more keys bring them in.
                Tty::Input => {
                    let ready = crossterm::event::poll(Duration::ZERO)?;
                    if !ready {
                        std::thread::sleep(TURN);
                    }
                    ready
                }
            },
            None => crossterm::event::poll(limit)?,
        };
        if !ready {
            if !more && echo_until.is_some() {
                way.wake.wait(raised, echo_until);
            }
            continue;
        }
        typed = Some(Instant::now());
        // Drain what is waiting so a burst of keys or paste draws once.
        loop {
            let action = match crossterm::event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => {
                    deck.on_key(if legacy { keys::from_legacy_terminal(k) } else { k })
                }
                Event::Mouse(m) => on_mouse(terminal.size()?.into(), deck, m),
                Event::Paste(text) => {
                    deck.on_paste(&text);
                    Action::None
                }
                Event::FocusGained => {
                    deck.looking(true);
                    Action::None
                }
                Event::FocusLost => {
                    deck.looking(false);
                    Action::None
                }
                _ => Action::None,
            };
            match action {
                Action::None => {}
                Action::Detach => return Ok(()),
                Action::Reconnect => {
                    let lost = deck.lost.take();
                    deck.lose("reconnecting…");
                    terminal.draw(|f| ui::render(f, deck, Utc::now()))?;
                    let mut left = false;
                    let mut leave = || {
                        // The key that leaves is read once.
                        left = left || stop.load(Ordering::Relaxed) || is_left(tty);
                        left
                    };
                    let attached = way.attach(deck, &mut leave);
                    // What was typed since it last asked is not for the panes either.
                    let leaves = leave();
                    match attached {
                        Ok((new, _)) => *link = new,
                        Err(_) if leaves => deck.lost = lost,
                        Err(e) => deck.lose(&way.not_attached(&e)),
                    }
                    if leaves {
                        return Ok(());
                    }
                }
            }
            way.wake.raise();
            if gone() || !crossterm::event::poll(Duration::ZERO)? {
                break;
            }
        }
    }
}

/// Whether the terminal has hung up. Nothing may be asked of crossterm then.
fn is_gone(tty: Option<&TtyWatch>) -> bool {
    tty.is_some_and(|tty| platform::tty_state(tty, Duration::ZERO).is_ok_and(|t| t == Tty::Gone))
}

/// Whether the user leaves a deck that has no daemon: by what they typed, or since the terminal is gone. All else
/// that was typed is dropped, up to there.
fn is_left(tty: Option<&TtyWatch>) -> bool {
    if is_gone(tty) {
        return true;
    }
    while let Ok(true) = crossterm::event::poll(Duration::ZERO) {
        match crossterm::event::read() {
            Ok(Event::Key(k)) if k.kind != KeyEventKind::Release && Deck::on_key_when_lost(k) == Action::Detach => {
                return true;
            }
            Ok(_) => {}
            Err(_) => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use stalldeck::front::ignored;
    use stalldeck::proto::DaemonOpts;
    use std::path::Path;

    #[test]
    fn late_panics_are_capped_and_counted() {
        let mut late = LatePanics::new();
        for n in 0..LATE_MAX + 5 {
            late.push(format!("panic {n}"));
        }
        // A repeat of one already kept only counts.
        late.push("panic 0".into());
        let lines = late.lines();
        assert_eq!(lines.len(), LATE_MAX + 1, "{lines:?}");
        assert_eq!(lines[0], "panic 0");
        assert_eq!(lines[LATE_MAX - 1], format!("panic {}", LATE_MAX - 1));
        assert_eq!(lines[LATE_MAX], "(+6 more)");
        let mut few = LatePanics::new();
        few.push("once".into());
        assert_eq!(few.lines(), ["once"]);
        assert!(LatePanics::new().lines().is_empty());
    }

    #[test]
    fn specs_take_a_directory_and_a_name() {
        let cwd = Path::new("/work");
        let home = platform::home_dir(&platform::process_env).unwrap();
        let spec = |s: &str| {
            let opening = parse_spec(s, cwd, &[]).unwrap();
            (opening.kind, opening.cwd, opening.name)
        };
        assert_eq!(
            spec("claude:~/api=review"),
            (Kind::Claude, home.join("api"), Some("review".into()))
        );
        assert_eq!(
            spec("shell=logs"),
            (Kind::Shell, cwd.to_path_buf(), Some("logs".into()))
        );
        assert_eq!(spec("shell:/a=b/c"), (Kind::Shell, PathBuf::from("/a=b/c"), None));
        assert_eq!(spec("codex"), (Kind::Codex, cwd.to_path_buf(), None));
        assert_eq!(spec("agy"), (Kind::Agy, cwd.to_path_buf(), None));
        assert_eq!(
            spec("opencode:/x=name"),
            (Kind::Opencode, PathBuf::from("/x"), Some("name".into()))
        );
        assert!(parse_spec("vim=x", cwd, &[]).is_err());

        // An agent of one's own is named like a built-in one.
        let aider = CommandLine {
            argv: vec!["aider".into(), "--model".into()],
            agent: Some("aider".into()),
        };
        let own = std::slice::from_ref(&aider);
        let opening = parse_spec("aider:/x=fix", cwd, own).unwrap();
        assert_eq!((opening.kind, opening.runs.as_ref()), (Kind::Command, Some(&aider)));
        assert_eq!(
            (opening.cwd, opening.name.as_deref()),
            (PathBuf::from("/x"), Some("fix"))
        );
        let refused = parse_spec("vim", cwd, own).err().map(|e| e.to_string());
        assert!(refused.is_some_and(|why| why.ends_with("shell, aider")));
    }

    #[test]
    fn a_command_after_the_dashes_is_a_pane_of_its_words() {
        let args = parse(&["shell", "--", "sh", "-c", "npm run dev", "--port=80"]).unwrap();
        assert_eq!(args.run, ["sh", "-c", "npm run dev", "--port=80"]);
        assert_eq!(args.specs, ["shell"]);
        let openings = openings(&args.specs, &args.run, Path::new("/work"), &[]).unwrap();
        assert_eq!(openings.len(), 2);
        assert_eq!(
            (openings[1].kind, openings[1].cwd.as_path()),
            (Kind::Command, Path::new("/work"))
        );
        assert_eq!(
            openings[1].runs.as_ref().map(|r| r.argv.clone()),
            Some(args.run.clone())
        );
        // A word after the dashes is never a subcommand or a flag of the deck.
        let args = parse(&["--", "ls", "--last"]).unwrap();
        assert_eq!((args.command, args.last, args.run.len()), (None, false, 2));
        assert_eq!(parse(&["attach", "--", "ls"]).err(), Some(ErrorKind::UnknownArgument));
    }

    #[test]
    fn what_was_typed_is_known_from_what_was_left_out() {
        let args = parse(&["--theme", "nord", "--history=900"]).unwrap();
        assert_eq!(args.given, ["theme", "history"]);
        // `config` says what these would make of the deck, on either side of its name.
        for line in [["--theme", "nord", "config"], ["config", "--theme", "nord"]] {
            let args = parse(&line).unwrap();
            assert_eq!(
                (args.command, args.given),
                (Some(Command::Config), vec!["theme"]),
                "{line:?}"
            );
        }
        assert_eq!(parse(&["config", "shell"]).err(), Some(ErrorKind::UnknownArgument));
        assert_eq!(parse(&["--last", "config"]).err(), Some(ErrorKind::ArgumentConflict));
    }

    #[test]
    fn leaving_says_how_many_go_on() {
        assert_eq!(detached(0, false, true), "detached");
        assert_eq!(detached(1, false, true), "detached · 1 agent running");
        assert_eq!(detached(3, false, true), "detached · 3 agents running");
        // What is lost for certain is said once.
        for taken in [true, false] {
            assert_eq!(
                detached(1, true, taken),
                "detached · 1 agent running · what you typed was still waiting for the daemon and is dropped"
            );
        }
        assert_eq!(
            detached(0, false, false),
            "detached · the daemon did not take all it was sent: what you typed last may be lost"
        );
    }

    #[test]
    fn history_flag_bounds() {
        let history = |extra: &[&str]| Args::try_parse_from([&["stalldeck"], extra].concat()).map(|a| a.start.history);
        assert_eq!(history(&[]).unwrap(), 5000);
        assert_eq!(history(&["--history", "100"]).unwrap(), 100);
        assert_eq!(history(&["--history", "100000"]).unwrap(), 100_000);
        assert!(history(&["--history", "99"]).is_err());
        assert!(history(&["--history", "100001"]).is_err());
        assert!(history(&["--history", "-1"]).is_err());
        assert!(history(&["--history", "lots"]).is_err());
    }

    fn parse(args: &[&str]) -> Result<Args, ErrorKind> {
        let args = ["stalldeck"].iter().chain(args).map(OsString::from);
        parse_args(args).map_err(|e| e.kind())
    }

    /// `stalldeck <name>` is to start the agent of that name, and would run the subcommand instead.
    #[test]
    fn no_agent_can_be_called_like_a_subcommand() {
        let mut command = Args::command();
        command.build();
        let names = command.get_subcommands().map(|sub| sub.get_name().to_string());
        for name in names.chain(["help".into(), "__statusline".into()]) {
            let file = format!("[[agents]]\nname = {name:?}\ncommand = \"x\"\n");
            let wrong = config::parse(&file).expect_err(&name);
            assert!(wrong.what.contains("subcommand"), "{name}: {wrong:?}");
        }
    }

    #[test]
    fn subcommands_parse() {
        let command = |args: &[&str]| parse(args).unwrap().command;
        assert_eq!(command(&[]), None);
        assert_eq!(command(&["attach"]), Some(Command::Attach));
        assert_eq!(command(&["ls"]), Some(Command::Ls));
        assert_eq!(command(&["kill-server"]), Some(Command::KillServer { yes: false }));
        assert_eq!(
            command(&["kill-server", "--yes"]),
            Some(Command::KillServer { yes: true })
        );
        let flags = "--home /h --interval 300 --history 700 --no-notify --socket /s";
        let line: Vec<&str> = ["__daemon"].into_iter().chain(flags.split(' ')).collect();
        let expected = Flags {
            interval: 300,
            history: 700,
            no_notify: true,
            home: Some("/h".into()),
            socket: Some("/s".into()),
        };
        assert_eq!(command(&line), Some(Command::Daemon(expected.clone())));
        // The same flags for the deck, which starts the daemon with them.
        assert_eq!(parse(&line[1..]).unwrap().start, expected);
        // One that both sides need can stand on either.
        for line in [["--socket", "/s", "ls"], ["ls", "--socket", "/s"]] {
            let args = parse(&line).unwrap();
            assert_eq!(args.command, Some(Command::Ls));
            assert_eq!(args.start.socket.as_deref(), Some(Path::new("/s")), "{line:?}");
        }
        assert!(parse(&["--summary"]).unwrap().command.is_none());

        // What v2 takes is taken as it was.
        let cwd = Path::new("/work");
        let kinds = Kind::ALL.map(Kind::label).into_iter().chain(["c", "g", "x", "sh", "s"]);
        for kind in kinds {
            let args = parse(&[kind, "--no-bell", "shell:/a=ls"]).unwrap();
            assert_eq!(args.command, None, "{kind}");
            assert_eq!(args.specs, [kind, "shell:/a=ls"]);
            assert!(args.specs.iter().all(|s| parse_spec(s, cwd, &[]).is_ok()), "{kind}");
        }
        let v2 =
            "--prefix ctrl-b --theme mono --color 16 --no-bell --no-notify --interval 200 --home /h -l work --resume";
        assert!(parse(&v2.split(' ').collect::<Vec<_>>()).is_ok());

        // Nothing that was typed is passed over.
        for stray in [
            vec!["--last", "kill-server"],
            vec!["--no-bell", "ls"],
            vec!["--home", "/h", "ls"],
        ] {
            assert_eq!(parse(&stray).err(), Some(ErrorKind::ArgumentConflict), "{stray:?}");
        }
        // `attach` is a deck as well: what a client does on its own is for it, and so are the flags that a
        // running daemon makes it ignore. What opens panes is not.
        let client = "--no-bell --prefix ctrl-b --theme mono --color 16 --summary --history 900 --no-notify attach";
        assert_eq!(command(&client.split(' ').collect::<Vec<_>>()), Some(Command::Attach));
        for stray in [vec!["--last", "attach"], vec!["-l", "work", "attach"]] {
            assert_eq!(parse(&stray).err(), Some(ErrorKind::ArgumentConflict), "{stray:?}");
        }
        // They can be typed after it as well.
        let words = |line: &'static str| line.split(' ').collect::<Vec<_>>();
        let line = "attach --no-bell --osc52 ask --summary --prefix ctrl-b --theme mono --color 16 --history 900 \
                    --no-notify";
        let after = parse(&words(line)).unwrap();
        assert_eq!(after.command, Some(Command::Attach));
        assert!(after.no_bell && after.summary && after.start.no_notify);
        assert_eq!(after.osc52, Osc52::Ask);
        assert_eq!(
            parse(&words("attach")).unwrap().osc52,
            Osc52::Off,
            "off unless asked for"
        );
        assert_eq!((after.prefix.as_str(), after.start.history), ("ctrl-b", 900));
        assert!(matches!(
            (after.theme, after.color),
            (Palette::Mono, Some(DepthArg::Ansi16))
        ));
        assert!(after.typed.history && after.typed.no_notify && !after.typed.interval);
        // What is typed there stands over what was typed before it, and nothing else changes.
        let both = parse(&words("--no-bell --prefix ctrl-b --interval 300 attach --interval 400")).unwrap();
        assert!(both.no_bell && both.typed.interval);
        assert_eq!((both.prefix.as_str(), both.start.interval), ("ctrl-b", 400));
        // Where the daemon is, typed on either side, is not lost: it would be the user's own that is attached to.
        for line in ["--socket /s attach --summary", "attach --socket /s"] {
            let args = parse(&words(line)).unwrap();
            assert_eq!(args.start.socket.as_deref(), Some(Path::new("/s")), "{line}");
        }
        for stray in ["attach --last", "attach -l work", "attach --resume", "attach shell"] {
            assert_eq!(parse(&words(stray)).err(), Some(ErrorKind::UnknownArgument), "{stray}");
        }
        for stray in ["ls --theme mono", "kill-server --summary"] {
            assert_eq!(parse(&words(stray)).err(), Some(ErrorKind::UnknownArgument), "{stray}");
        }
        assert_eq!(parse(&["ls", "shell"]).err(), Some(ErrorKind::UnknownArgument));
        let after_a_pane = parse(&["shell", "ls"]).unwrap();
        assert!(after_a_pane.command.is_none() && parse_spec(&after_a_pane.specs[1], cwd, &[]).is_err());
    }

    #[test]
    fn hidden_subcommands_are_not_in_the_help() {
        let help = Args::command().render_long_help().to_string();
        for listed in ["  attach ", "  ls ", "kill-server"] {
            assert!(help.contains(listed), "{listed}: {help}");
        }
        assert!(!help.contains("__daemon"), "{help}");
    }

    #[test]
    fn the_help_of_kill_server_says_what_outlives_it() {
        let mut command = Args::command();
        let kill = command.find_subcommand_mut("kill-server").unwrap();
        let help = kill.render_long_help().to_string();
        assert!(
            help.contains("nohup, disown, setsid") && help.contains("nothing lists it"),
            "{help}"
        );
    }

    #[test]
    fn daemon_args_carry_the_start_up_flags() {
        let line = |args: &[&str]| {
            let args = parse(args).unwrap();
            args.start.daemon_args(Path::new("/run/sock"), Path::new("/work"))
        };
        let client_only = [
            "--no-bell",
            "--summary",
            "--prefix",
            "ctrl-b",
            "--theme",
            "mono",
            "--color",
            "256",
            "shell",
        ];
        let started = [
            "--interval",
            "300",
            "--history",
            "700",
            "--no-notify",
            "--home",
            "-h/rel",
        ];
        // `=`, since the folder begins with a dash.
        let typed: Vec<String> = client_only
            .iter()
            .map(|a| a.to_string())
            .chain(started[..5].iter().map(|a| a.to_string()))
            .chain([format!("{}={}", started[5], started[6])])
            .collect();
        let typed: Vec<&str> = typed.iter().map(String::as_str).collect();
        let args = line(&typed);
        assert_eq!(
            args,
            [
                "__daemon",
                "--socket=/run/sock",
                "--interval=300",
                "--history=700",
                "--no-notify",
                "--home=/work/-h/rel",
            ]
        );
        // The daemon reads what was meant.
        let daemon = parse_args(["stalldeck".into()].into_iter().chain(args))
            .unwrap()
            .command;
        let expected = Flags {
            interval: 300,
            history: 700,
            no_notify: true,
            home: Some("/work/-h/rel".into()),
            socket: Some("/run/sock".into()),
        };
        assert_eq!(daemon, Some(Command::Daemon(expected)));
        // What nobody typed is told to the daemon all the same, but for what is off.
        assert_eq!(
            line(&["shell"]),
            ["__daemon", "--socket=/run/sock", "--interval=1000", "--history=5000"]
        );
    }

    #[test]
    fn only_a_typed_flag_that_differs_is_ignored() {
        let daemon = DaemonOpts {
            home: Some("/work/h".into()),
            interval_ms: 300,
            history: 500,
            notify: false,
        };
        let of = |line: &str, daemon: &DaemonOpts| {
            let args = parse(&line.split_whitespace().collect::<Vec<_>>()).unwrap();
            ignored(&args.start, args.typed, Path::new("/work"), daemon)
        };
        let none: [&str; 0] = [];
        // The defaults are not what the daemon has, but nobody typed them.
        assert_eq!(of("shell", &daemon), none);
        // The daemon was told the folder in full.
        assert_eq!(of("--history 500 --interval 300 --home h/ --no-notify", &daemon), none);
        assert_eq!(of("--history 900 --interval 300", &daemon), ["--history"]);
        assert_eq!(
            of("--interval 200 --home /other --history 500", &daemon),
            ["--interval", "--home"]
        );
        let loud = DaemonOpts {
            home: None,
            notify: true,
            ..daemon
        };
        assert_eq!(of("--no-notify --home h", &loud), ["--home", "--no-notify"]);
        // Another spelling of the folder is the same folder.
        let here = env!("CARGO_MANIFEST_DIR");
        let reads = DaemonOpts {
            home: Some(format!("{here}/tests")),
            ..loud
        };
        let typed = format!("--home {here}/src/../tests");
        assert_eq!(of(&typed, &reads), none);
    }

    #[test]
    fn resume_needs_a_layout() {
        assert!(Args::try_parse_from(["stalldeck", "--resume"]).is_err());
        assert!(Args::try_parse_from(["stalldeck", "--last", "--resume"]).is_ok());
        assert!(Args::try_parse_from(["stalldeck", "-l", "work", "--resume", "shell"]).is_ok());
        assert!(Args::try_parse_from(["stalldeck", "-l", "work", "--last"]).is_err());
    }
}
