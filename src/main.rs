use anyhow::{Context, Result, bail};
use chrono::{Local, Offset, Utc};
use clap::error::ErrorKind;
use clap::parser::ValueSource;
use clap::{ArgGroup, CommandFactory, FromArgMatches, Parser, Subcommand};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyEventKind,
    MouseButton, MouseEventKind,
};
use crossterm::execute;
use stalldeck::app::{Action, Deck, Prefix};
use stalldeck::ctl;
use stalldeck::daemon::process::{self, Flags};
use stalldeck::hub::{LogLevel, clean_name};
use stalldeck::layout::{self, Layout};
use stalldeck::limits::launch::TapSetup;
use stalldeck::platform::{self, Tty, TtyWatch};
use stalldeck::pty::Kind;
use stalldeck::runtime::Place;
use stalldeck::stats::{self, Options};
use stalldeck::ui;
use stalldeck::ui::theme::{self, Depth, Palette};
use stalldeck::wake::Wake;
use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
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
    /// Panes to open at start: `claude`, `gemini:~/proj`, `codex`, `shell`, each optionally
    /// followed by `=name` (`claude:~/api=review`). The directory defaults to the current one.
    /// With a layout, these open after its panes.
    specs: Vec<String>,
    /// Open the panes of a saved layout (saved with the prefix and `w`).
    #[arg(long, short = 'l', value_name = "NAME", conflicts_with = "last")]
    layout: Option<String>,
    /// Open the panes the deck had when it last ended.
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
    /// Print what each session cost when the deck ends.
    // Hidden, since for now the deck does that in any case.
    #[arg(long, hide = true)]
    #[expect(dead_code, reason = "read once the deck is a client that can also just detach")]
    summary: bool,
    /// Colour theme. NO_COLOR, when set, forces mono.
    #[arg(long, value_enum, env = "STALLDECK_THEME", default_value = "ember")]
    theme: Palette,
    /// Colours the terminal can show. Detected from $COLORTERM and $TERM when left out.
    #[arg(long, value_enum)]
    color: Option<DepthArg>,
}

/// What is not a deck. The name of a pane's kind is never one of these.
#[derive(Subcommand, Debug, PartialEq)]
enum Command {
    /// Attach to the running daemon.
    // Hidden, since it does nothing yet but say so.
    #[command(hide = true)]
    Attach,
    /// List the panes of the running daemon.
    Ls,
    /// End the running daemon and the programs in its panes.
    KillServer {
        /// Do not ask when programs are still running.
        #[arg(long)]
        yes: bool,
    },
    /// The daemon itself, which a client starts.
    #[command(name = "__daemon", hide = true)]
    Daemon(Flags),
}

/// The command line. A flag of the deck beside a subcommand is a mistake that is not passed over: only
/// `--socket` means something to both.
fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Args, clap::Error> {
    let mut command = Args::command();
    let matches = command.try_get_matches_from_mut(args)?;
    if let Some(subcommand) = matches.subcommand_name() {
        let typed = |id: &str| matches.value_source(id) == Some(ValueSource::CommandLine);
        let stray = command
            .get_arguments()
            .find(|a| a.get_id() != "socket" && typed(a.get_id().as_str()));
        if let Some(stray) = stray {
            let text = format!("`{stray}` cannot be used with `{subcommand}`");
            return Err(command.error(ErrorKind::ArgumentConflict, text));
        }
    }
    Args::from_arg_matches(&matches)
}

/// Runs a subcommand. The exit code is 0 when it has done what it was asked for, and 1 when not.
fn run_command(command: &Command, socket: Option<&Path>) -> Result<ExitCode> {
    let place = || Place::find(&platform::process_env, socket);
    let out = &mut std::io::stdout();
    let done = match command {
        Command::Attach => bail!("this stalldeck cannot attach to a daemon yet: `stalldeck ls` lists its panes"),
        Command::Ls => ctl::ls(&place()?, out).map(|()| true),
        Command::KillServer { yes } => ctl::kill_server(&place()?, *yes, &mut std::io::stdin().lock(), out),
        Command::Daemon(flags) => process::run(flags).map(|()| true),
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
        bail!("unknown pane `{kind}`: use claude, gemini, codex or shell");
    };
    let dir = match dir {
        Some(d) => stalldeck::app::expand_home(d),
        None => cwd.to_path_buf(),
    };
    Ok((kind, dir, name))
}

/// Opens the panes of `l` (named `name`) in `deck`, then sets its focus and view. A pane that
/// cannot start (unknown kind, missing directory, missing program) is skipped and noted in
/// the alert log; the others still open.
fn restore(deck: &mut Deck, name: &str, l: &Layout, resume: bool) {
    // The saved focus, or the nearest pane before it that did open.
    let mut focus = None;
    for (at, saved) in l.panes.iter().enumerate() {
        match deck.add_saved_pane(name, saved, resume) {
            Ok(()) => {
                if at <= l.focus || focus.is_none() {
                    focus = Some(deck.focus);
                }
            }
            Err(e) => {
                let pane = Kind::parse(&saved.kind).map_or(format!("pane {}", at + 1), |k| k.label().into());
                deck.hub.alert(
                    None,
                    LogLevel::Warn,
                    format!("layout {name}"),
                    format!("{pane} skipped: {e:#}"),
                );
            }
        }
    }
    deck.apply_events();
    deck.grid = l.grid;
    deck.sidebar = l.sidebar;
    deck.focus_index(focus.unwrap_or(0));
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
    if let Some(command) = &args.command {
        return run_command(command, args.start.socket.as_deref());
    }
    let start = &args.start;
    let prefix =
        Prefix::parse(&args.prefix).with_context(|| format!("bad --prefix `{}`: try ctrl-b or ctrl-]", args.prefix))?;
    let cwd = std::env::current_dir().context("cannot read the current directory")?;
    let specs: Vec<_> = args.specs.iter().map(|s| parse_spec(s, &cwd)).collect::<Result<_>>()?;
    let layouts_dir = platform::config_dir(&platform::process_env).map(|c| layout::dir(&c));
    // Read before the screen changes, so a bad name is a plain error.
    let saved = match args.layout.as_deref().or(args.last.then_some(layout::LAST)) {
        Some(name) => {
            let dir = layouts_dir
                .as_deref()
                .with_context(|| format!("cannot find layouts: {}", platform::config_dir_missing()))?;
            Some((name.to_string(), layout::load(dir, name)?))
        }
        None => None,
    };
    if !std::io::stdout().is_terminal() {
        bail!("stalldeck needs a terminal");
    }
    let stop = Arc::new(AtomicBool::new(false));
    platform::register_shutdown(&stop).context("cannot listen for signals")?;

    let wake = Arc::new(Wake::default());
    // Before any pane opens: Claude panes are tapped for their limits (spec §6.5.5), and the
    // stats thread reads what the tap writes.
    let (tap, notes) = TapSetup::from_env(start.home.as_deref());
    let stats = stats::start(
        Options {
            home: start.home.clone(),
            desktop: !start.no_notify,
            interval: Duration::from_millis(start.interval),
            limits_dir: tap.enabled.then(|| tap.limits_dir.clone()),
        },
        wake.clone(),
    );
    let mut deck = Deck::new(prefix, stats, wake.clone(), cwd);
    deck.bell = !args.no_bell;
    deck.hub.history = start.history;
    deck.hub.layouts_dir = layouts_dir;
    deck.hub.tap = tap;
    for note in notes {
        deck.hub.limits_note(note);
    }
    deck.apply_events();
    let (palette, depth) = look(&args);
    theme::init(palette, depth);
    // crossterm honours NO_COLOR by printing every colour change as an empty `ESC [ m`, which
    // resets bold and reverse video too. NO_COLOR has already chosen the mono theme, which
    // draws with attributes, so the colour codes it still sends must go through as they are.
    crossterm::style::Colored::set_ansi_color_disabled(false);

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
    // Panes start at the size the first frame gives them.
    let size = terminal.size()?;
    deck.pane_size = (
        size.height.saturating_sub(4).max(2),
        size.width.saturating_sub(ui::SIDEBAR_W + 2).max(2),
    );
    if let Some((name, l)) = &saved {
        restore(&mut deck, name, l, args.resume);
    }
    let focus = deck.focus;
    for (kind, dir, name) in specs {
        match deck.add_pane(kind, &dir) {
            Ok(()) => {
                if let Some(p) = deck.hub.panes.last_mut() {
                    p.name = name;
                }
            }
            Err(e) => deck.flash(format!("{e:#}")),
        }
    }
    deck.focus_index(if saved.is_some() { focus } else { 0 });

    let tty = TtyWatch::open();
    let result = run(&mut terminal, &mut deck, &wake, &stop, tty.as_ref());
    let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableMouseCapture);
    // Not `ratatui::restore`, whose `eprintln!` would panic on a terminal that is gone.
    if let Err(e) = ratatui::try_restore() {
        let _ = writeln!(std::io::stderr(), "stalldeck: cannot restore the terminal: {e}");
    }
    for late in LATE_PANICS.lock().map(|l| l.lines()).unwrap_or_default() {
        let _ = writeln!(std::io::stderr(), "stalldeck: a thread panicked: {late}");
    }
    // What the run cost, once the screen is back: also after a signal, which ends `run` too.
    // With the terminal gone the write fails, and that is fine.
    let _ = ctl::write_summary(&mut std::io::stdout(), &deck.hub.summary());
    // What was open, for `--last`. Only after a normal end (a signal is one too: `run` returns
    // for it), never from the signal handler itself, and never an empty deck over a real one.
    if result.is_ok()
        && !deck.hub.panes.is_empty()
        && let Err(e) = deck.save_layout(layout::LAST)
    {
        // Not `eprintln!`: after a hang-up stderr is the terminal that went away.
        let _ = writeln!(std::io::stderr(), "stalldeck: could not save the layout: {e:#}");
    }
    result.map(|()| ExitCode::SUCCESS)
}

/// The event loop. `tty`, when the deck could open its terminal, is watched for a hang-up, which
/// ends the loop like `q` does; without it the deck relies on `SIGHUP` alone.
fn run(
    terminal: &mut ratatui::DefaultTerminal,
    deck: &mut Deck,
    wake: &Wake,
    stop: &AtomicBool,
    tty: Option<&TtyWatch>,
) -> Result<()> {
    let gone = || tty.is_some_and(|tty| platform::tty_state(tty, Duration::ZERO).is_ok_and(|t| t == Tty::Gone));
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    // How often `wake` had been raised when the last frame was begun.
    let mut drawn = 0;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        deck.poll_stats();
        // Limit messages on the agents' screens (spec §6.5.7): never waits for a pane.
        deck.hub
            .scan_screens(Instant::now(), Utc::now(), Local::now().offset().fix());
        // Animations (spinners, pulses) tick at ~7 fps even when nothing else changes.
        let raised = wake.count();
        if raised != drawn || last_draw.elapsed() >= Duration::from_millis(140) {
            drawn = raised;
            if let Err(e) = terminal.draw(|f| ui::render(f, deck, Utc::now())) {
                // A terminal that hung up mid-frame is an end, not an error.
                return if gone() { Ok(()) } else { Err(e.into()) };
            }
            last_draw = Instant::now();
            // After the frame, so the bell never lands in the middle of one.
            if std::mem::take(&mut deck.pending_bell) {
                let mut out = std::io::stdout();
                let _ = out.write_all(b"\x07").and_then(|()| out.flush());
            }
        }
        let ready = match tty {
            Some(tty) => match platform::tty_state(tty, Duration::from_millis(25))? {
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
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    ready
                }
            },
            None => crossterm::event::poll(Duration::from_millis(25))?,
        };
        if !ready {
            continue;
        }
        // Drain what is waiting so a burst of keys or paste draws once.
        loop {
            match crossterm::event::read()? {
                Event::Key(k) if k.kind != KeyEventKind::Release => {
                    if deck.on_key(k) == Action::Quit {
                        return Ok(());
                    }
                }
                Event::Paste(text) => deck.on_paste(&text),
                Event::Mouse(m) => on_mouse(terminal, deck, m)?,
                _ => {}
            }
            wake.raise();
            if gone() || !crossterm::event::poll(Duration::ZERO)? {
                break;
            }
        }
    }
}

fn on_mouse(terminal: &ratatui::DefaultTerminal, deck: &mut Deck, m: crossterm::event::MouseEvent) -> Result<()> {
    let frames = ui::layout(terminal.size()?.into(), deck);
    let at = ratatui::layout::Position::new(m.column, m.row);
    let pane = frames.panes.iter().find(|(_, r)| r.contains(at)).map(|(i, _)| *i);
    match m.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            if let Some(i) = frames.focus_at(at) {
                deck.focus_index(i);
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert!(parse_spec("vim=x", cwd).is_err());
    }

    fn deck() -> Deck {
        let wake = Arc::new(Wake::default());
        let stats = stats::start(
            Options {
                home: Some(PathBuf::from("/nonexistent")),
                desktop: false,
                interval: Duration::from_secs(3600),
                limits_dir: None,
            },
            wake.clone(),
        );
        Deck::new(Prefix(']'), stats, wake, PathBuf::from("/tmp"))
    }

    #[test]
    fn a_missing_directory_skips_only_its_pane() {
        let pane = |kind: &str, cwd: &str, name: &str| layout::SavedPane {
            kind: kind.into(),
            cwd: cwd.into(),
            name: Some(name.into()),
            session: Some("s1".into()),
        };
        let l = Layout {
            version: layout::VERSION,
            panes: vec![
                pane("shell", "/tmp", "a"),
                pane("vim", "/tmp", "b"),
                pane("shell", "/definitely/not/here", "c"),
                pane("shell", "/", "d"),
            ],
            focus: 2,
            grid: true,
            sidebar: false,
        };
        let mut d = deck();
        restore(&mut d, "work", &l, false);
        let names: Vec<_> = d.hub.panes.iter().map(|p| p.name.clone().unwrap()).collect();
        assert_eq!(names, ["a", "d"]);
        assert_eq!(d.focus, 0, "the focused pane is gone: the one before it");
        assert!(d.grid && !d.sidebar);
        assert_eq!(d.hub.panes[1].last_session.as_deref(), Some("s1"));
        assert_eq!(d.hub.log.len(), 2, "one entry per skipped pane");
        assert!(d.hub.log.iter().any(|e| e.body.contains("unknown kind `vim`")));
        assert!(d.hub.log.iter().any(|e| e.body.contains("/definitely/not/here")));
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
        assert_eq!(parse(&["ls", "shell"]).err(), Some(ErrorKind::UnknownArgument));
        let after_a_pane = parse(&["shell", "ls"]).unwrap();
        assert!(after_a_pane.command.is_none() && parse_spec(&after_a_pane.specs[1], cwd).is_err());
    }

    #[test]
    fn hidden_subcommands_are_not_in_the_help() {
        let help = Args::command().render_long_help().to_string();
        assert!(help.contains("kill-server") && help.contains("  ls "), "{help}");
        assert!(!help.contains("__daemon") && !help.contains("attach"), "{help}");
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
    fn resume_needs_a_layout() {
        assert!(Args::try_parse_from(["stalldeck", "--resume"]).is_err());
        assert!(Args::try_parse_from(["stalldeck", "--last", "--resume"]).is_ok());
        assert!(Args::try_parse_from(["stalldeck", "-l", "work", "--resume", "shell"]).is_ok());
        assert!(Args::try_parse_from(["stalldeck", "-l", "work", "--last"]).is_err());
    }
}
