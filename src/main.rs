use anyhow::{Context, Result, bail};
use chrono::Utc;
use clap::{ArgGroup, Parser};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyEventKind,
    MouseButton, MouseEventKind,
};
use crossterm::execute;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::flag;
use stalldeck::app::{Action, Deck, LogLevel, Prefix, clean_name};
use stalldeck::layout::{self, Layout};
use stalldeck::pty::{DEFAULT_HISTORY, Kind};
use stalldeck::stats::{self, Options};
use stalldeck::ui;
use stalldeck::ui::theme::{self, Depth, Palette};
use std::io::{IsTerminal, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Several AI coding agents in one terminal, with live context, cost and status for each.
#[derive(Parser)]
#[command(version, about)]
#[command(group(ArgGroup::new("saved").args(["layout", "last"])))]
struct Args {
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
    /// Refresh interval of the stats in milliseconds.
    #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(200..))]
    interval: u64,
    /// Lines of scrollback each pane keeps, from 100 to 100000. A full history of 5000 lines at
    /// 200 columns takes about 24 MB per pane.
    #[arg(
        long,
        value_name = "N",
        default_value_t = DEFAULT_HISTORY,
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(100..=100_000)
    )]
    history: usize,
    /// Do not send desktop notifications.
    #[arg(long)]
    no_notify: bool,
    /// Do not ring the terminal bell on alerts.
    #[arg(long)]
    no_bell: bool,
    /// Read agent data from this directory instead of $HOME.
    #[arg(long)]
    home: Option<PathBuf>,
    /// Colour theme. NO_COLOR, when set, forces mono.
    #[arg(long, value_enum, env = "STALLDECK_THEME", default_value = "ember")]
    theme: Palette,
    /// Colours the terminal can show. Detected from $COLORTERM and $TERM when left out.
    #[arg(long, value_enum)]
    color: Option<DepthArg>,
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

/// What to start for each pane of `l`: kind, directory, name, and the program's arguments.
/// Without `resume` every agent starts afresh; with it, an agent that had a session is asked
/// to continue it. A pane of a kind this stalldeck does not know is left out.
fn restore_plan(l: &Layout, resume: bool) -> Vec<(Kind, PathBuf, Option<String>, Vec<String>)> {
    l.panes
        .iter()
        .filter_map(|p| {
            let kind = Kind::parse(&p.kind)?;
            let args = match (&p.session, resume) {
                (Some(id), true) => kind.resume_args(Some(id)),
                _ => Vec::new(),
            };
            Some((kind, p.cwd.clone(), p.name.clone(), args))
        })
        .collect()
}

/// Opens the panes of `l` (named `name`) in `deck`, then sets its focus and view. A pane that
/// cannot start (unknown kind, missing directory, missing program) is skipped and noted in
/// the alert log; the others still open.
fn restore(deck: &mut Deck, name: &str, l: &Layout, resume: bool) {
    for (i, p) in l.panes.iter().enumerate() {
        if Kind::parse(&p.kind).is_none() {
            deck.alert(
                None,
                LogLevel::Warn,
                format!("layout {name}"),
                format!("pane {} skipped: unknown kind `{}`", i + 1, p.kind),
            );
        }
    }
    // `restore_plan` keeps the known panes in order: pair them with where they were saved.
    let known = l
        .panes
        .iter()
        .enumerate()
        .filter(|(_, p)| Kind::parse(&p.kind).is_some());
    // The saved focus, or the nearest pane before it that did open.
    let mut focus = None;
    for ((kind, cwd, pane_name, args), (at, saved)) in restore_plan(l, resume).into_iter().zip(known) {
        match deck.add_pane_with_args(kind, &cwd, &args) {
            Ok(()) => {
                if let Some(p) = deck.panes.last_mut() {
                    p.name = pane_name;
                    // Kept even without --resume, so R can still continue it later.
                    p.last_session = saved.session.clone();
                }
                if at <= l.focus || focus.is_none() {
                    focus = Some(deck.panes.len() - 1);
                }
            }
            Err(e) => deck.alert(
                None,
                LogLevel::Warn,
                format!("layout {name}"),
                format!("{} skipped: {e:#}", kind.label()),
            ),
        }
    }
    deck.grid = l.grid;
    deck.sidebar = l.sidebar;
    deck.focus_index(focus.unwrap_or(0));
}

/// Turns true when a signal asks the deck to end. Raw mode hides Ctrl-C from the kernel, so
/// these come from `kill`, a closing terminal or a shutdown; without a handler they would end
/// the process with the terminal still in raw mode, on the alternate screen, reporting the mouse.
/// A second signal ends the process at once, in case the first finds the loop stuck.
fn stop_on_signals() -> Result<Arc<AtomicBool>> {
    let stop = Arc::new(AtomicBool::new(false));
    for sig in [SIGTERM, SIGHUP, SIGINT] {
        flag::register_conditional_shutdown(sig, 1, stop.clone())?;
        flag::register(sig, stop.clone())?;
    }
    Ok(stop)
}

/// Panics of threads other than the main one, printed once the terminal is restored.
static LATE_PANICS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn main() -> Result<()> {
    let args = Args::parse();
    let prefix =
        Prefix::parse(&args.prefix).with_context(|| format!("bad --prefix `{}`: try ctrl-b or ctrl-]", args.prefix))?;
    let cwd = std::env::current_dir().context("cannot read the current directory")?;
    let specs: Vec<_> = args.specs.iter().map(|s| parse_spec(s, &cwd)).collect::<Result<_>>()?;
    let layouts_dir = layout::dir(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    );
    // Read before the screen changes, so a bad name is a plain error.
    let saved = match args.layout.as_deref().or(args.last.then_some(layout::LAST)) {
        Some(name) => {
            let dir = layouts_dir
                .as_deref()
                .context("cannot find layouts: neither XDG_CONFIG_HOME nor HOME is set")?;
            Some((name.to_string(), layout::load(dir, name)?))
        }
        None => None,
    };
    if !std::io::stdout().is_terminal() {
        bail!("stalldeck needs a terminal");
    }
    let stop = stop_on_signals().context("cannot listen for signals")?;

    let dirty = Arc::new(AtomicBool::new(true));
    let stats = stats::start(
        Options {
            home: args.home.clone(),
            desktop: !args.no_notify,
            bell: !args.no_bell,
            interval: Duration::from_millis(args.interval),
        },
        dirty.clone(),
    );
    let mut deck = Deck::new(prefix, stats, dirty.clone(), cwd);
    deck.bell = !args.no_bell;
    deck.history = args.history;
    deck.layouts_dir = layouts_dir;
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
                if let Some(p) = deck.panes.last_mut() {
                    p.name = name;
                }
            }
            Err(e) => deck.flash(format!("{e:#}")),
        }
    }
    deck.focus_index(if saved.is_some() { focus } else { 0 });

    // The deck's own handle on its terminal, only to notice when it goes away (see `wait_tty`).
    let tty = std::fs::File::open("/dev/tty").ok();
    let result = run(&mut terminal, &mut deck, &dirty, &stop, tty.as_ref().map(|t| t.as_fd()));
    let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableMouseCapture);
    // Not `ratatui::restore`, whose `eprintln!` would panic on a terminal that is gone.
    if let Err(e) = ratatui::try_restore() {
        let _ = writeln!(std::io::stderr(), "stalldeck: cannot restore the terminal: {e}");
    }
    for late in LATE_PANICS.lock().map(|l| l.clone()).unwrap_or_default() {
        let _ = writeln!(std::io::stderr(), "stalldeck: a thread panicked: {late}");
    }
    // What the run cost, once the screen is back: also after a signal, which ends `run` too.
    // `writeln!`, not `println!`: with the terminal gone the write fails, and that is fine.
    let summary = deck.summary();
    if !summary.is_empty() {
        let mut out = std::io::stdout();
        let _ = writeln!(out, "stalldeck · cost by session (API-equivalent)");
        for line in summary {
            let _ = writeln!(out, "  {line}");
        }
    }
    // What was open, for `--last`. Only after a normal end (a signal is one too: `run` returns
    // for it), never from the signal handler itself, and never an empty deck over a real one.
    if result.is_ok()
        && !deck.panes.is_empty()
        && let Err(e) = deck.save_layout(layout::LAST)
    {
        // Not `eprintln!`: after a hang-up stderr is the terminal that went away.
        let _ = writeln!(std::io::stderr(), "stalldeck: could not save the layout: {e:#}");
    }
    result
}

/// What the terminal has for the deck.
#[derive(Debug, PartialEq)]
enum Tty {
    /// Bytes to read.
    Input,
    /// Nothing within the timeout.
    Quiet,
    /// Hung up: the window was closed or the multiplexer killed.
    Gone,
}

/// Waits up to `timeout` for the terminal behind `fd`. crossterm cannot be asked this: on a
/// terminal that hung up, its event reader loops forever on reads that return nothing, so the
/// deck must find out first and never call it then.
fn wait_tty(fd: BorrowedFd, timeout: Duration) -> std::io::Result<Tty> {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: one valid `pollfd` that lives across the call, and a count of 1.
    let n = unsafe { libc::poll(&mut p, 1, ms) };
    if n < 0 {
        let e = std::io::Error::last_os_error();
        // A signal (a resize, or one that ends the deck): the loop looks at it next.
        return if e.kind() == std::io::ErrorKind::Interrupted {
            Ok(Tty::Quiet)
        } else {
            Err(e)
        };
    }
    Ok(if p.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        Tty::Gone
    } else if p.revents & libc::POLLIN != 0 {
        Tty::Input
    } else {
        Tty::Quiet
    })
}

/// The event loop. `tty`, when the deck could open `/dev/tty`, is watched for a hang-up, which
/// ends the loop like `q` does; without it the deck relies on `SIGHUP` alone.
fn run(
    terminal: &mut ratatui::DefaultTerminal,
    deck: &mut Deck,
    dirty: &AtomicBool,
    stop: &AtomicBool,
    tty: Option<BorrowedFd>,
) -> Result<()> {
    let gone = || tty.is_some_and(|fd| wait_tty(fd, Duration::ZERO).is_ok_and(|t| t == Tty::Gone));
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        deck.poll_stats();
        // Animations (spinners, pulses) tick at ~7 fps even when nothing else changes.
        if dirty.swap(false, Ordering::AcqRel) || last_draw.elapsed() >= Duration::from_millis(140) {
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
            Some(fd) => match wait_tty(fd, Duration::from_millis(25))? {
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
            dirty.store(true, Ordering::Release);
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
            if let Some((i, _)) = frames.tabs.iter().find(|(_, r)| r.contains(at)) {
                deck.focus_index(*i);
            } else if let Some((i, _, _)) = frames.cards.iter().find(|(_, r, _)| r.contains(at)) {
                deck.focus_index(*i);
            } else if let Some(i) = pane {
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
    use std::path::Path;

    #[test]
    fn specs_take_a_directory_and_a_name() {
        let cwd = Path::new("/work");
        let home = PathBuf::from(std::env::var("HOME").unwrap());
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

    #[test]
    fn a_layout_is_restored_fresh_unless_resumed() {
        let pane = |kind: &str, session: Option<&str>| layout::SavedPane {
            kind: kind.into(),
            cwd: "/work".into(),
            name: Some("n".into()),
            session: session.map(String::from),
        };
        let l = Layout {
            version: layout::VERSION,
            panes: vec![pane("claude", Some("abc")), pane("foo", None), pane("shell", None)],
            focus: 0,
            grid: false,
            sidebar: true,
        };
        let fresh = restore_plan(&l, false);
        assert_eq!(fresh.len(), 2, "the unknown kind is left out");
        assert!(fresh.iter().all(|p| p.3.is_empty()), "{fresh:?}");
        assert_eq!(fresh[0].0, Kind::Claude);
        assert_eq!(fresh[1].0, Kind::Shell);
        assert_eq!(fresh[0].2.as_deref(), Some("n"));
        let resumed = restore_plan(&l, true);
        assert_eq!(resumed[0].3, ["--resume", "abc"]);
        assert!(resumed[1].3.is_empty(), "a shell has nothing to resume");
    }

    fn deck() -> Deck {
        let dirty = Arc::new(AtomicBool::new(false));
        let stats = stats::start(
            Options {
                home: Some(PathBuf::from("/nonexistent")),
                desktop: false,
                bell: false,
                interval: Duration::from_secs(3600),
            },
            dirty.clone(),
        );
        Deck::new(Prefix(']'), stats, dirty, PathBuf::from("/tmp"))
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
        let names: Vec<_> = d.panes.iter().map(|p| p.name.clone().unwrap()).collect();
        assert_eq!(names, ["a", "d"]);
        assert_eq!(d.focus, 0, "the focused pane is gone: the one before it");
        assert!(d.grid && !d.sidebar);
        assert_eq!(d.panes[1].last_session.as_deref(), Some("s1"));
        assert_eq!(d.log.len(), 2, "one entry per skipped pane");
        assert!(d.log.iter().any(|e| e.body.contains("unknown kind `vim`")));
        assert!(d.log.iter().any(|e| e.body.contains("/definitely/not/here")));
    }

    #[test]
    fn a_hang_up_is_told_apart_from_quiet() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let wait = |t| wait_tty(reader.as_fd(), t).unwrap();
        assert_eq!(wait(Duration::from_millis(10)), Tty::Quiet);
        writer.write_all(b"x").unwrap();
        assert_eq!(wait(Duration::ZERO), Tty::Input);
        drop(writer);
        // Another test's pane may fork between `pipe` and the drop: the child holds a copy of
        // the write end until it execs, and the hang-up shows only once that copy closes.
        let end = Instant::now() + Duration::from_secs(5);
        while wait(Duration::from_millis(20)) != Tty::Gone && Instant::now() < end {}
        assert_eq!(wait(Duration::ZERO), Tty::Gone, "the other end is closed");
    }

    #[test]
    fn history_flag_bounds() {
        let history = |extra: &[&str]| Args::try_parse_from([&["stalldeck"], extra].concat()).map(|a| a.history);
        assert_eq!(history(&[]).unwrap(), 5000);
        assert_eq!(history(&["--history", "100"]).unwrap(), 100);
        assert_eq!(history(&["--history", "100000"]).unwrap(), 100_000);
        assert!(history(&["--history", "99"]).is_err());
        assert!(history(&["--history", "100001"]).is_err());
        assert!(history(&["--history", "-1"]).is_err());
        assert!(history(&["--history", "lots"]).is_err());
    }

    #[test]
    fn resume_needs_a_layout() {
        assert!(Args::try_parse_from(["stalldeck", "--resume"]).is_err());
        assert!(Args::try_parse_from(["stalldeck", "--last", "--resume"]).is_ok());
        assert!(Args::try_parse_from(["stalldeck", "-l", "work", "--resume", "shell"]).is_ok());
        assert!(Args::try_parse_from(["stalldeck", "-l", "work", "--last"]).is_err());
    }
}
