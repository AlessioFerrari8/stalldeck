use anyhow::{Context, Result, bail};
use chrono::{Local, Offset, Utc};
use clap::{ArgGroup, Parser};
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyEventKind,
    MouseButton, MouseEventKind,
};
use crossterm::execute;
use stalldeck::app::{Action, Deck, Prefix};
use stalldeck::hub::{LogLevel, clean_name};
use stalldeck::layout::{self, Layout};
use stalldeck::limits::launch::TapSetup;
use stalldeck::platform::{self, Tty, TtyWatch};
use stalldeck::pty::{DEFAULT_HISTORY, Kind};
use stalldeck::stats::{self, Options};
use stalldeck::ui;
use stalldeck::ui::theme::{self, Depth, Palette};
use std::io::{IsTerminal, Write};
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
            deck.hub.alert(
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
        // Two panes may have been saved with one session: only the first resumes it.
        let free = match &saved.session {
            Some(session) if resume => deck.hub.check_resume(kind, session),
            _ => Ok(()),
        };
        match free.and_then(|()| deck.add_pane_with_args(kind, &cwd, &args)) {
            Ok(()) => {
                if let Some(p) = deck.hub.panes.last_mut() {
                    p.name = pane_name;
                    // Kept even without --resume, so R can still continue it later.
                    p.last_session = saved.session.clone();
                }
                if at <= l.focus || focus.is_none() {
                    focus = Some(deck.hub.panes.len() - 1);
                }
            }
            Err(e) => deck.hub.alert(
                None,
                LogLevel::Warn,
                format!("layout {name}"),
                format!("{} skipped: {e:#}", kind.label()),
            ),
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

fn main() -> Result<()> {
    let mut raw = std::env::args_os().skip(1);
    if raw.next().is_some_and(|a| a == "__statusline") {
        statusline(raw.next().map(PathBuf::from));
    }
    let args = Args::parse();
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

    let dirty = Arc::new(AtomicBool::new(true));
    // Before any pane opens: Claude panes are tapped for their limits (spec §6.5.5), and the
    // stats thread reads what the tap writes.
    let (tap, notes) = TapSetup::from_env(args.home.as_deref());
    let stats = stats::start(
        Options {
            home: args.home.clone(),
            desktop: !args.no_notify,
            bell: !args.no_bell,
            interval: Duration::from_millis(args.interval),
            limits_dir: tap.enabled.then(|| tap.limits_dir.clone()),
        },
        dirty.clone(),
    );
    let mut deck = Deck::new(prefix, stats, dirty.clone(), cwd);
    deck.bell = !args.no_bell;
    deck.hub.history = args.history;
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
    let result = run(&mut terminal, &mut deck, &dirty, &stop, tty.as_ref());
    let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableMouseCapture);
    // Not `ratatui::restore`, whose `eprintln!` would panic on a terminal that is gone.
    if let Err(e) = ratatui::try_restore() {
        let _ = writeln!(std::io::stderr(), "stalldeck: cannot restore the terminal: {e}");
    }
    for late in LATE_PANICS.lock().map(|l| l.lines()).unwrap_or_default() {
        let _ = writeln!(std::io::stderr(), "stalldeck: a thread panicked: {late}");
    }
    // What the run cost, once the screen is back: also after a signal, which ends `run` too.
    // `writeln!`, not `println!`: with the terminal gone the write fails, and that is fine.
    let summary = deck.hub.summary();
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
        && !deck.hub.panes.is_empty()
        && let Err(e) = deck.save_layout(layout::LAST)
    {
        // Not `eprintln!`: after a hang-up stderr is the terminal that went away.
        let _ = writeln!(std::io::stderr(), "stalldeck: could not save the layout: {e:#}");
    }
    result
}

/// The event loop. `tty`, when the deck could open its terminal, is watched for a hang-up, which
/// ends the loop like `q` does; without it the deck relies on `SIGHUP` alone.
fn run(
    terminal: &mut ratatui::DefaultTerminal,
    deck: &mut Deck,
    dirty: &AtomicBool,
    stop: &AtomicBool,
    tty: Option<&TtyWatch>,
) -> Result<()> {
    let gone = || tty.is_some_and(|tty| platform::tty_state(tty, Duration::ZERO).is_ok_and(|t| t == Tty::Gone));
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        deck.poll_stats();
        // Limit messages on the agents' screens (spec §6.5.7): never waits for a pane.
        deck.hub
            .scan_screens(Instant::now(), Utc::now(), Local::now().offset().fix());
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
                limits_dir: None,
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
    fn a_session_is_resumed_by_one_pane() {
        // Its folder is none: whatever happens here, nothing starts the real program.
        let l = Layout {
            version: layout::VERSION,
            panes: vec![layout::SavedPane {
                kind: "claude".into(),
                cwd: "/definitely/not/here".into(),
                name: None,
                session: Some("abc".into()),
            }],
            focus: 0,
            grid: false,
            sidebar: true,
        };
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        // A shell stands in for a Claude that has the session open.
        d.hub.panes[0].kind = Kind::Claude;
        d.hub.panes[0].last_session = Some("abc".into());
        restore(&mut d, "work", &l, true);
        assert_eq!(d.hub.panes.len(), 1);
        let said = |d: &Deck| d.hub.log_entry(0).unwrap().body.clone();
        assert_eq!(said(&d), "claude skipped: its session is open in pane 1");
        restore(&mut d, "work", &l, false);
        let fresh = said(&d);
        assert!(fresh.ends_with("is not a directory"), "it asks for no session: {fresh}");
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
