use anyhow::{Context, Result, bail};
use chrono::Utc;
use clap::Parser;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyEventKind,
    MouseButton, MouseEventKind,
};
use crossterm::execute;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::flag;
use stalldeck::app::{Action, Deck, Prefix, clean_name};
use stalldeck::pty::Kind;
use stalldeck::stats::{self, Options};
use stalldeck::ui;
use stalldeck::ui::theme::{self, Depth, Palette};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Several AI coding agents in one terminal, with live context, cost and status for each.
#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Panes to open at start: `claude`, `gemini:~/proj`, `codex`, `shell`, each optionally
    /// followed by `=name` (`claude:~/api=review`). The directory defaults to the current one.
    specs: Vec<String>,
    /// Key that starts a deck command (Ctrl-] by default), like `ctrl-b`.
    #[arg(long, default_value = "ctrl-]")]
    prefix: String,
    /// Refresh interval of the stats in milliseconds.
    #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(200..))]
    interval: u64,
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

fn main() -> Result<()> {
    let args = Args::parse();
    let prefix =
        Prefix::parse(&args.prefix).with_context(|| format!("bad --prefix `{}`: try ctrl-b or ctrl-]", args.prefix))?;
    let cwd = std::env::current_dir().context("cannot read the current directory")?;
    let specs: Vec<_> = args.specs.iter().map(|s| parse_spec(s, &cwd)).collect::<Result<_>>()?;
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
    let restore_screen = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableMouseCapture);
        restore_screen(info);
    }));
    // Panes start at the size the first frame gives them.
    let size = terminal.size()?;
    deck.pane_size = (
        size.height.saturating_sub(4).max(2),
        size.width.saturating_sub(ui::SIDEBAR_W + 2).max(2),
    );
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
    deck.focus_index(0);

    let result = run(&mut terminal, &mut deck, &dirty, &stop);
    let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableMouseCapture);
    ratatui::restore();
    // What the run cost, once the screen is back: also after a signal, which ends `run` too.
    let summary = deck.summary();
    if !summary.is_empty() {
        println!("stalldeck · cost by session (API-equivalent)");
        for line in summary {
            println!("  {line}");
        }
    }
    result
}

fn run(terminal: &mut ratatui::DefaultTerminal, deck: &mut Deck, dirty: &AtomicBool, stop: &AtomicBool) -> Result<()> {
    let mut last_draw = Instant::now() - Duration::from_secs(1);
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        deck.poll_stats();
        // Animations (spinners, pulses) tick at ~7 fps even when nothing else changes.
        if dirty.swap(false, Ordering::AcqRel) || last_draw.elapsed() >= Duration::from_millis(140) {
            terminal.draw(|f| ui::render(f, deck, Utc::now()))?;
            last_draw = Instant::now();
            // After the frame, so the bell never lands in the middle of one.
            if std::mem::take(&mut deck.pending_bell) {
                let mut out = std::io::stdout();
                let _ = out.write_all(b"\x07").and_then(|()| out.flush());
            }
        }
        if !crossterm::event::poll(Duration::from_millis(25))? {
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
            if !crossterm::event::poll(Duration::ZERO)? {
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
}
