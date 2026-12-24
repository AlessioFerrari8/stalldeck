use anyhow::{Context, Result, bail};
use chrono::Utc;
use clap::error::ErrorKind;
use clap::parser::ValueSource;
use clap::{ArgGroup, ArgMatches, CommandFactory, FromArgMatches, Parser, Subcommand};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyEventKind,
    MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use ratatui::layout::{Position, Rect};
use stalldeck::app::{Action, Deck, Prefix};
use stalldeck::client::{self, Link};
use stalldeck::ctl::{self, ANSWER, END};
use stalldeck::daemon::process::{self, Flags};
use stalldeck::hub::clean_name;
use stalldeck::layout;
use stalldeck::platform::{self, Tty, TtyWatch};
use stalldeck::proto::{self, DaemonOpts, TermCaps};
use stalldeck::pty::Kind;
use stalldeck::runtime::{self, Place, StartLimits};
use stalldeck::ui;
use stalldeck::ui::theme::{self, Depth, Palette};
use stalldeck::wake::Wake;
use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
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
}

/// The start-up flags that were typed, which a daemon that runs already may not go by.
#[derive(Clone, Copy, Debug, Default)]
struct Typed {
    history: bool,
    interval: bool,
    home: bool,
    no_notify: bool,
}

/// The flags among those typed that say other than what `daemon` was started with (spec §4.1). A relative
/// `--home` counts from `cwd`, as it does for a daemon that is started with it.
fn ignored(flags: &Flags, typed: Typed, cwd: &Path, daemon: &DaemonOpts) -> Vec<&'static str> {
    // Two spellings of one folder are not two folders.
    let real = |path: PathBuf| std::fs::canonicalize(&path).unwrap_or(path);
    let home = flags.home.as_ref().map(|home| real(cwd.join(home)));
    let other_home = home != daemon.home.as_ref().map(|home| real(home.into()));
    let differs = [
        ("--history", typed.history && flags.history != daemon.history as usize),
        ("--interval", typed.interval && flags.interval != daemon.interval_ms),
        ("--home", typed.home && other_home),
        ("--no-notify", typed.no_notify && daemon.notify),
    ];
    differs
        .into_iter()
        .filter_map(|(flag, differs)| differs.then_some(flag))
        .collect()
}

/// What is asked for in words. The name of a pane's kind is never one of these.
#[derive(Subcommand, Debug, PartialEq)]
enum Command {
    /// Attach to the daemon that is running. Only `stalldeck` without a subcommand starts one.
    Attach,
    /// List the panes of the running daemon.
    Ls,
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

/// The arguments of the deck that `attach` does not take: they open panes.
const OPENS_PANES: [&str; 4] = ["specs", "layout", "last", "resume"];

/// The deck's arguments that `attach` takes: all that open no panes.
fn attach_takes(command: &clap::Command) -> impl Iterator<Item = &clap::Arg> {
    command
        .get_arguments()
        .filter(|a| !OPENS_PANES.contains(&a.get_id().as_str()))
}

/// The shape of the command line. What `attach` takes can be typed after its name as well as before it.
fn command() -> clap::Command {
    let command = Args::command();
    // `--socket` is global, and stands there already.
    let own: Vec<clap::Arg> = attach_takes(&command).filter(|a| !a.is_global_set()).cloned().collect();
    command.mut_subcommand("attach", |attach| attach.args(own))
}

/// The line of an `attach` with all that was typed before the name, which is how it is read. Of a flag typed
/// on both sides the one after the name counts.
fn all_before_attach(before: &ArgMatches, after: &ArgMatches) -> Vec<OsString> {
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
    line.push("attach".into());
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
        let taken = |id: &str| id == "socket" || subcommand == "attach" && !OPENS_PANES.contains(&id);
        let stray = command
            .get_arguments()
            .find(|a| !taken(a.get_id().as_str()) && was_typed(&matches, a.get_id().as_str()));
        if let Some(stray) = stray {
            let text = format!("`{stray}` cannot be used with `{subcommand}`");
            return Err(command.error(ErrorKind::ArgumentConflict, text));
        }
    }
    if let Some(after) = matches.subcommand_matches("attach") {
        let line = all_before_attach(&matches, after);
        matches = command.try_get_matches_from_mut(line)?;
    }
    let typed = |id: &str| was_typed(&matches, id);
    let typed = Typed {
        history: typed("history"),
        interval: typed("interval"),
        home: typed("home"),
        no_notify: typed("no_notify"),
    };
    let mut args = Args::from_arg_matches(&matches)?;
    args.typed = typed;
    Ok(args)
}

/// Does what the command line asks for. The exit code is 0 when it has been done, and 1 when not.
fn run_command(args: &Args) -> Result<ExitCode> {
    let place = || Place::find(&platform::process_env, args.start.socket.as_deref());
    let out = &mut std::io::stdout();
    let done = match &args.command {
        None => return deck(args, true),
        Some(Command::Attach) => return deck(args, false),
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

/// `kind[:dir][=name]`. What follows the last `=` is a name only when it holds no `/`, so a
/// directory with `=` in it still works (`shell:/a=b/c`).
fn parse_spec(spec: &str, cwd: &std::path::Path) -> Result<(Kind, PathBuf, Option<String>)> {
    let (spec, name) = match spec.rsplit_once('=') {
        Some((rest, name)) if !name.is_empty() && !name.contains('/') => (rest, clean_name(name)),
        _ => (spec, None),
    };
    let (kind, dir) = match spec.split_once(':') {
        Some((k, d)) => (k, Some(d)),
        None => (spec, None),
    };
    let Some(kind) = Kind::parse(kind) else {
        bail!("unknown pane `{kind}`: use claude, gemini, codex, agy, opencode or shell");
    };
    let dir = match dir {
        Some(d) => stalldeck::app::expand_home(d),
        None => cwd.to_path_buf(),
    };
    Ok((kind, dir, name))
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

/// How this deck gets to its daemon, at the start and when that one is gone.
struct Way {
    /// The program a daemon is started with. Asked for once: a system that is asked again after an update has
    /// replaced the file names the one that is gone.
    exe: PathBuf,
    place: Place,
    /// Whether it starts one when there is none, which `stalldeck attach` does not.
    starts: bool,
    start: Flags,
    typed: Typed,
    cwd: PathBuf,
    term: TermCaps,
    wake: Arc<Wake>,
}

impl Way {
    /// Attaches `deck` to the daemon, which is started when there is none and `starts`. Gives up as soon as
    /// `leave`, which is asked again and again, says so. Returns with the link what is to be said of the
    /// start-up flags that a daemon which was running already does not go by; it is in the deck's log by then.
    fn attach(&self, deck: &mut Deck, mut leave: impl FnMut() -> bool) -> Result<(Link, Option<String>)> {
        let exe = self.exe.clone();
        let args = self.start.daemon_args(self.place.socket(), &self.cwd);
        let (place, term, wake, starts) = (self.place.clone(), self.term, self.wake.clone(), self.starts);
        // On a thread of its own, which can be left alone: a daemon that hangs is waited for in many places.
        let (tell, attached) = channel();
        let work = move || {
            let connect = || {
                if !starts {
                    return runtime::running(&place);
                }
                let mut daemon = std::process::Command::new(&exe);
                runtime::autostart(&place, daemon.args(&args), StartLimits::default())
            };
            // Nobody listens any more after it was given up.
            let _ = tell.send(client::attach(&place, term, &wake, connect));
        };
        let spawned = std::thread::Builder::new().name("attach".into()).spawn(work);
        spawned.context("cannot start a thread to attach to the daemon")?;
        let (mut link, started) = loop {
            match attached.recv_timeout(TURN) {
                Ok(attached) => break attached?,
                Err(RecvTimeoutError::Timeout) if leave() => bail!("given up"),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => bail!("cannot attach to the daemon"),
            }
        };
        let died = deck.cut_off && deck.running() > 0;
        deck.attach(&mut link, ANSWER, started)?;
        if died && started {
            // The log has room for little more than the command.
            deck.note(
                "the daemon died",
                "leave and run stalldeck --last --resume to have its panes back; a new pane here replaces what that opens",
            );
        }
        let said = self.unheeded(deck, started);
        if let Some(said) = &said {
            deck.note("start-up flags", said);
        }
        Ok((link, said))
    }

    /// Why [`Way::attach`] failed, for the footer, which cuts off the end: what to do comes first.
    fn not_attached(&self, e: &anyhow::Error) -> String {
        let cause = e.root_cause().downcast_ref::<std::io::Error>();
        let not_found = cause.is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        if self.starts && not_found && !self.exe.exists() {
            format!("quit and start stalldeck again: its program was moved ({e:#})")
        } else {
            format!("{e:#}")
        }
    }

    /// What became of a daemon that went without a goodbye, and of its panes, as far as can be told. One that
    /// only dropped this client still listens at the socket that `link` was made to.
    fn what_became(&self, deck: &Deck, link: &Link) -> Option<&'static str> {
        if !deck.cut_off {
            return None;
        }
        match self.place.connect() {
            Ok(None) if deck.running() > 0 => {
                Some("the programs in its panes were hung up: stalldeck --last --resume opens them again")
            }
            Ok(Some(_)) if link.socket == platform::socket_id(self.place.socket()) => {
                Some("it still runs: stalldeck attaches again")
            }
            _ => None,
        }
    }

    /// What to say of the typed start-up flags that the daemon of `deck` does not go by, unless this client
    /// has just started it.
    fn unheeded(&self, deck: &Deck, started: bool) -> Option<String> {
        let daemon = deck.remote.options.as_ref().filter(|_| !started)?;
        let flags = ignored(&self.start, self.typed, &self.cwd, daemon);
        let why = "ignored: the running daemon was started with other values";
        (!flags.is_empty()).then(|| format!("{} {why}", flags.join(", ")))
    }
}

/// Opens what the command line asks for, before the first draw. A layout that is refused is an error, a pane
/// that is refused is only told of, and the others still open. The daemon has `limit` for each, and when it
/// does not answer one it is asked for no more.
fn open_panes(
    deck: &mut Deck,
    link: &mut Link,
    saved: Option<(&str, bool)>,
    specs: Vec<(Kind, PathBuf, Option<String>)>,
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
    for (kind, dir, name) in specs {
        let refused = match deck.open_pane(kind, &dir, name, focus) {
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

/// `stalldeck __statusline [LIMITS_DIR]`, which Claude's status line runs: before clap and
/// before the terminal check. It exits 0 and prints nothing, whatever happens, a panic
/// included.
fn statusline(dir: Option<PathBuf>) -> ! {
    std::panic::set_hook(Box::new(|_| {}));
    let _ = std::panic::catch_unwind(|| stalldeck::limits::tap::run_statusline(dir));
    std::process::exit(0)
}

fn main() -> Result<ExitCode> {
    let mut raw = std::env::args_os().skip(1);
    if raw.next().is_some_and(|a| a == "__statusline") {
        statusline(raw.next().map(PathBuf::from));
    }
    let args = parse_args(std::env::args_os()).unwrap_or_else(|e| e.exit());
    run_command(&args)
}

/// The deck, on this terminal. With `starts` a daemon is started when there is none.
fn deck(args: &Args, starts: bool) -> Result<ExitCode> {
    let start = &args.start;
    let prefix =
        Prefix::parse(&args.prefix).with_context(|| format!("bad --prefix `{}`: try ctrl-b or ctrl-]", args.prefix))?;
    let cwd = std::env::current_dir().context("cannot read the current directory")?;
    let specs: Vec<_> = args.specs.iter().map(|s| parse_spec(s, &cwd)).collect::<Result<_>>()?;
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
    deck.bell = !args.no_bell;
    let (env, left_out) = platform::client_env();
    deck.env = env;
    // Panes start at the size the first frame gives them.
    let (width, height) = crossterm::terminal::size().context("cannot tell the size of the terminal")?;
    deck.pane_size = (
        height.saturating_sub(4).max(2),
        width.saturating_sub(ui::SIDEBAR_W + 2).max(2),
    );
    let way = Way {
        exe: std::env::current_exe().context("cannot find the program to start the daemon with")?,
        place: Place::find(&platform::process_env, start.socket.as_deref())?,
        starts,
        start: start.clone(),
        typed: args.typed,
        cwd,
        term: term_caps(palette, depth),
        wake,
    };
    if way.place.is_around(&platform::process_env) {
        bail!(
            "this is a pane of the running deck: press Alt+H for its commands, use --socket for another daemon, \
             or unset {} if this is not a pane",
            runtime::PANE_OF
        );
    }
    // Ctrl-C ends the program while it waits here.
    let (mut link, unheeded) = way.attach(&mut deck, || false)?;
    // Before the screen is taken, where it stays to be read.
    if let Some(said) = unheeded {
        eprintln!("stalldeck: {said}");
    }
    if let Err(e) = open_panes(&mut deck, &mut link, saved.map(|name| (name, args.resume)), specs, END) {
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
    let _ = execute!(std::io::stdout(), EnableMouseCapture, EnableBracketedPaste);
    // That hook restores raw mode and the screen, but not the two modes switched on above:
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
        let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableMouseCapture);
        restore_screen(info);
    }));
    let tty = TtyWatch::open();
    let result = run(&mut terminal, &mut deck, &mut link, &way, &stop, tty.as_ref());
    let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableMouseCapture);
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

/// How long the daemon is given to take a goodbye: one that hangs must not hold up the shell.
const GOODBYE: Duration = Duration::from_secs(1);

/// How long the loop waits for the keyboard before it looks at what the daemon has sent.
const TURN: Duration = Duration::from_millis(25);

/// The event loop. `tty`, when the deck could open its terminal, is watched for a hang-up, which
/// ends the loop like `d` does; without it the deck relies on `SIGHUP` alone.
fn run(
    terminal: &mut ratatui::DefaultTerminal,
    deck: &mut Deck,
    link: &mut Link,
    way: &Way,
    stop: &AtomicBool,
    tty: Option<&TtyWatch>,
) -> Result<()> {
    let gone = || is_gone(tty);
    let mut last_draw = Instant::now() - Duration::from_secs(1);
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
        if deck.pending_detach {
            return Ok(());
        }
        // Animations (spinners, pulses) tick at ~7 fps even when nothing else changes.
        if news || last_draw.elapsed() >= Duration::from_millis(140) {
            drawn = raised;
            if let Err(e) = terminal.draw(|f| ui::render(f, deck, Utc::now())) {
                // A terminal that hung up mid-frame is an end, not an error.
                return if gone() { Ok(()) } else { Err(e.into()) };
            }
            last_draw = Instant::now();
            deck.report_view();
            deck.send(link);
            // After the frame, so the bell never lands in the middle of one.
            if std::mem::take(&mut deck.pending_bell) {
                let mut out = std::io::stdout();
                let _ = out.write_all(b"\x07").and_then(|()| out.flush());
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
                Event::Key(k) if k.kind != KeyEventKind::Release => deck.on_key(k),
                Event::Mouse(m) => on_mouse(terminal.size()?.into(), deck, m),
                Event::Paste(text) => {
                    deck.on_paste(&text);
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

/// What the mouse does on a terminal of size `area`: a click on a hint of the footer is its key.
fn on_mouse(area: Rect, deck: &mut Deck, m: MouseEvent) -> Action {
    let frames = ui::layout(area, deck);
    let at = Position::new(m.column, m.row);
    let pane = frames.panes.iter().find(|(_, r)| r.contains(at)).map(|(i, _)| *i);
    match m.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            if let Some(i) = frames.focus_at(at) {
                deck.click(i);
            } else if frames.footer.contains(at)
                && let Some(key) = ui::footer_key(deck, frames.footer.width, at.x - frames.footer.x)
            {
                return deck.on_key(key);
            }
        }
        MouseEventKind::ScrollUp => {
            if let Some(i) = pane {
                deck.scroll_pane(i, true);
            }
        }
        MouseEventKind::ScrollDown => {
            if let Some(i) = pane {
                deck.scroll_pane(i, false);
            }
        }
        _ => {}
    }
    Action::None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use stalldeck::app::Mode;
    use stalldeck::client::Incoming;
    use stalldeck::proto::{DaemonMsg, DaemonOpts, PaneMeta, WireKind};

    #[test]
    fn a_click_on_a_footer_hint_does_what_it_names() {
        let mut deck = Deck::new(Prefix::parse("ctrl-]").unwrap(), PathBuf::from("/"));
        let area = Rect::new(0, 0, 100, 30);
        let footer = ui::layout(area, &deck).footer;
        let click = MouseEventKind::Down(MouseButton::Left);
        let at = |deck: &mut Deck, column| {
            let event = MouseEvent {
                kind: click,
                column,
                row: footer.y,
                modifiers: KeyModifiers::NONE,
            };
            on_mouse(area, deck, event)
        };
        assert!(matches!(at(&mut deck, 1), Action::None));
        assert_eq!(deck.mode, Mode::NewKind, "the first hint is new");
        deck.mode = Mode::Normal;
        let left = (0..100).any(|x| {
            deck.mode = Mode::Normal;
            matches!(at(&mut deck, x), Action::Detach)
        });
        assert!(left, "quit is among them");
    }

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
        let spec = |s: &str| parse_spec(s, cwd).unwrap();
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
        assert!(parse_spec("vim=x", cwd).is_err());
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
    fn the_mouse_moves_the_focus_only_while_the_daemon_is_there() {
        let pane = |id| PaneMeta {
            id,
            kind: WireKind::Shell,
            cwd: "/".into(),
            name: None,
            title: String::new(),
            pid: None,
            exited: false,
            exit_code: None,
            rows: 24,
            cols: 80,
            history: 0,
            last_session: None,
            spawned_at: Utc::now(),
            workspace: None,
            busy: None,
        };
        let mut deck = Deck::new(Prefix::parse("ctrl-]").unwrap(), PathBuf::from("/"));
        deck.take(Incoming::Msg(DaemonMsg::Panes(vec![pane(1), pane(2)])));
        deck.grid = true;
        let area = Rect::new(0, 0, 100, 30);
        let frames = ui::layout(area, &deck);
        let (_, second) = *frames.panes.iter().find(|(i, _)| *i == 1).unwrap();
        let mouse = |kind| MouseEvent {
            kind,
            column: second.x + 1,
            row: second.y + 1,
            modifiers: KeyModifiers::NONE,
        };
        let click = MouseEventKind::Down(MouseButton::Left);
        on_mouse(area, &mut deck, mouse(click));
        assert_eq!(deck.focus, 1);
        deck.focus = 0;
        deck.lose("gone");
        for kind in [click, MouseEventKind::ScrollUp, MouseEventKind::ScrollDown] {
            on_mouse(area, &mut deck, mouse(kind));
            assert_eq!(deck.focus, 0, "{kind:?}");
        }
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
            assert!(args.specs.iter().all(|s| parse_spec(s, cwd).is_ok()), "{kind}");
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
        let line = "attach --no-bell --summary --prefix ctrl-b --theme mono --color 16 --history 900 --no-notify";
        let after = parse(&words(line)).unwrap();
        assert_eq!(after.command, Some(Command::Attach));
        assert!(after.no_bell && after.summary && after.start.no_notify);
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
        assert!(after_a_pane.command.is_none() && parse_spec(&after_a_pane.specs[1], cwd).is_err());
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
