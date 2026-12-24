//! What a deck does whatever it is drawn on: how it gets to its daemon, and what the mouse does. The terminal's
//! loop is in main.rs, and the window's in the crate `gui`.

use crate::app::{Action, Deck, Mode};
use crate::client::{self, Link};
use crate::ctl::ANSWER;
use crate::daemon::process::Flags;
use crate::platform;
use crate::proto::{DaemonOpts, TermCaps};
use crate::runtime::{self, Place, StartLimits};
use crate::ui;
use crate::wake::Wake;
use anyhow::{Context, Result, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

/// How long the daemon is given to take a goodbye: one that hangs must not hold up the shell.
pub const GOODBYE: Duration = Duration::from_secs(1);

/// How long the terminal's loop waits for the keyboard before it looks at what the daemon has sent.
pub const TURN: Duration = Duration::from_millis(25);

/// The start-up flags that were typed, which a daemon that runs already may not go by.
#[derive(Clone, Copy, Debug, Default)]
pub struct Typed {
    pub history: bool,
    pub interval: bool,
    pub home: bool,
    pub no_notify: bool,
}

/// The flags among those typed that say other than what `daemon` was started with (spec §4.1). A relative
/// `--home` counts from `cwd`, as it does for a daemon that is started with it.
pub fn ignored(flags: &Flags, typed: Typed, cwd: &Path, daemon: &DaemonOpts) -> Vec<&'static str> {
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

/// How this deck gets to its daemon, at the start and when that one is gone.
#[derive(Clone)]
pub struct Way {
    /// The program a daemon is started with. Asked for once: a system that is asked again after an update has
    /// replaced the file names the one that is gone.
    pub exe: PathBuf,
    pub place: Place,
    /// Whether it starts one when there is none, which `stalldeck attach` does not.
    pub starts: bool,
    pub start: Flags,
    pub typed: Typed,
    pub cwd: PathBuf,
    pub term: TermCaps,
    pub wake: Arc<Wake>,
    /// Variables a daemon that it starts gets instead of this process's own.
    pub daemon_env: Vec<(OsString, OsString)>,
}

impl Way {
    /// Attaches `deck` to the daemon, which is started when there is none and `starts`. Gives up as soon as
    /// `leave`, which is asked again and again, says so. Returns with the link what is to be said of the
    /// start-up flags that a daemon which was running already does not go by; it is in the deck's log by then.
    pub fn attach(&self, deck: &mut Deck, mut leave: impl FnMut() -> bool) -> Result<(Link, Option<String>)> {
        // On a thread of its own, which can be left alone: a daemon that hangs is waited for in many places.
        let (tell, attached) = channel();
        let reach = self.reach();
        // Nobody listens any more after it was given up.
        let work = move || drop(tell.send(reach()));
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
        let said = self.settle(deck, &mut link, started)?;
        Ok((link, said))
    }

    /// The part of attaching that takes long, to be called on a thread of its own: it touches no deck. Returns
    /// the link and whether the daemon was started for it, both of which [`Way::settle`] wants.
    pub fn reach(&self) -> impl FnOnce() -> Result<(Link, bool)> + Send + use<> {
        let args = self.start.daemon_args(self.place.socket(), &self.cwd);
        let way = self.clone();
        move || {
            let connect = || {
                if !way.starts {
                    return runtime::running(&way.place);
                }
                let mut daemon = Command::new(&way.exe);
                daemon.envs(way.daemon_env.iter().map(|(name, value)| (name, value)));
                runtime::autostart(&way.place, daemon.args(&args), StartLimits::default())
            };
            client::attach(&way.place, way.term, &way.wake, connect)
        }
    }

    /// Has `deck` start over with the daemon at the other end of `link`. Returns what is to be said of the
    /// start-up flags, as [`Way::attach`] does.
    pub fn settle(&self, deck: &mut Deck, link: &mut Link, started: bool) -> Result<Option<String>> {
        let died = deck.cut_off && deck.running() > 0;
        deck.attach(link, ANSWER, started)?;
        if died && started {
            // The log has room for little more than the command.
            deck.note(
                "the daemon died",
                "r reopens its panes · after a new one: stalldeck -l previous --resume",
            );
        }
        let said = self.unheeded(deck, started);
        if let Some(said) = &said {
            deck.note("start-up flags", said);
        }
        Ok(said)
    }

    /// Why [`Way::attach`] failed, for the footer, which cuts off the end: what to do comes first.
    pub fn not_attached(&self, e: &anyhow::Error) -> String {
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
    pub fn what_became(&self, deck: &Deck, link: &Link) -> Option<&'static str> {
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

/// What the mouse does on a deck of size `area`: a click on a hint of the footer or on `+ New agent` is its key.
pub fn on_mouse(area: Rect, deck: &mut Deck, m: MouseEvent) -> Action {
    let frames = ui::layout(area, deck);
    let at = Position::new(m.column, m.row);
    let pane = frames.panes.iter().find(|(_, r)| r.contains(at));
    match m.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            // A click on the hint that accepts a program's clipboard is its key; any other takes the question away.
            if deck.copy_question().is_some() {
                let key = frames
                    .footer
                    .contains(at)
                    .then(|| ui::footer_key(deck, frames.footer.width, at.x - frames.footer.x));
                if let Some(Some(key)) = key {
                    return deck.on_key(key);
                }
                deck.drop_copy();
            }
            if deck.mode == Mode::NewKind {
                // The dialog asks which one: a click in it answers, and one beside it takes it away.
                let (dialog, kinds) = ui::overlay::new_agent_places(area, deck);
                if let Some((key, _)) = kinds.into_iter().find(|(_, row)| row.contains(at)) {
                    return deck.on_key(key.into());
                }
                if dialog.contains(at) {
                    return Action::None;
                }
                // The footer is the dialog's: nothing there is read as a chord of the row it has without one.
                if frames.footer.contains(at) {
                    let key = ui::footer_key(deck, frames.footer.width, at.x - frames.footer.x);
                    return key.map_or(Action::None, |key| deck.on_key(key));
                }
                deck.mode = Mode::Normal;
            }
            let column = at.x - frames.footer.x;
            if let Some(i) = frames.focus_at(at) {
                deck.click(i);
                // On the program's screen a drag from here selects.
                if let Some(&(_, rect)) = pane.filter(|(index, _)| *index == i)
                    && ui::inside(rect).contains(at)
                {
                    let inside = ui::inside(rect);
                    deck.press(i, (at.y - inside.y, at.x - inside.x));
                }
            } else if frames.new.is_some_and(|new| new.contains(at)) {
                // A dialog keeps the keys, and without a daemon there is nothing to start one.
                if matches!(deck.mode, Mode::Normal | Mode::Scroll | Mode::Found { .. }) && deck.lost.is_none() {
                    return deck.on_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT));
                }
            } else if frames.footer.contains(at) && ui::is_alert_count(deck, frames.footer.width, column) {
                deck.open_log();
            } else if frames.footer.contains(at)
                && let Some(key) = ui::footer_key(deck, frames.footer.width, column)
            {
                return deck.on_key(key);
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            let held = deck.gripped();
            if let Some(&(_, rect)) = frames.panes.iter().find(|(i, _)| Some(*i) == held) {
                // Above or below the program's screen the history moves; beside it is its nearest column.
                let inside = ui::inside(rect);
                let row = i32::from(at.y) - i32::from(inside.y);
                let col = at.x.saturating_sub(inside.x).min(inside.width.saturating_sub(1));
                deck.drag(row, col);
            }
        }
        MouseEventKind::Up(MouseButton::Left) => deck.release(),
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            if let Some(&(i, rect)) = pane {
                // Over the title or a margin it is at the nearest cell of the program's screen.
                let inside = ui::inside(rect);
                let cell = (at.y.saturating_sub(inside.y), at.x.saturating_sub(inside.x));
                deck.scroll_pane(i, m.kind == MouseEventKind::ScrollUp, cell);
            }
        }
        _ => {}
    }
    Action::None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Prefix;
    use crate::client::Incoming;
    use crate::proto::COMMAND_MINOR;
    use crate::proto::{ClientMsg, DaemonMsg, PaneMeta, WHEEL_MINOR, WireKind};
    use crate::pty::Kind;
    use chrono::Utc;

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

    fn click(deck: &mut Deck, area: Rect, column: u16, row: u16) -> Action {
        let event = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        on_mouse(area, deck, event)
    }

    #[test]
    fn new_agent_in_the_list_opens_the_dialog_and_a_click_there_chooses() {
        let mut deck = Deck::new(Prefix::parse("ctrl-]").unwrap(), PathBuf::from("/"));
        let area = Rect::new(0, 0, 100, 30);
        let new = ui::layout(area, &deck).new.expect("a list");
        click(&mut deck, area, new.x + 3, new.y);
        assert_eq!(deck.mode, Mode::NewKind);

        let (dialog, kinds) = ui::overlay::new_agent_places(area, &deck);
        click(&mut deck, area, dialog.x, dialog.y);
        assert_eq!(deck.mode, Mode::NewKind, "its border is no kind");
        let (_, command) = kinds.last().unwrap();
        deck.remote.minor = COMMAND_MINOR;
        click(&mut deck, area, command.x, command.y);
        assert!(matches!(deck.mode, Mode::NewCommand { .. }), "{:?}", deck.mode);
        deck.mode = Mode::NewKind;
        let (_, shell) = &kinds[kinds.len() - 2];
        click(&mut deck, area, shell.x, shell.y);
        assert!(
            matches!(deck.mode, Mode::NewDir { kind: Kind::Shell, .. }),
            "{:?}",
            deck.mode
        );

        // While that takes the keys, a click on it types nothing.
        click(&mut deck, area, new.x + 3, new.y);
        assert!(matches!(&deck.mode, Mode::NewDir { input, .. } if input == "/"));
        deck.mode = Mode::NewKind;
        click(&mut deck, area, 0, 0);
        assert_eq!(deck.mode, Mode::Normal, "a click beside it takes it away");
        deck.lose("gone");
        click(&mut deck, area, new.x + 3, new.y);
        assert_eq!(deck.mode, Mode::Normal);
    }

    #[test]
    fn the_wheel_is_at_the_cell_of_the_pane_under_the_pointer() {
        let mut deck = Deck::new(Prefix::parse("ctrl-]").unwrap(), PathBuf::from("/"));
        deck.take(Incoming::Msg(DaemonMsg::Panes(vec![meta(1), meta(2)])));
        deck.grid = true;
        deck.remote.minor = WHEEL_MINOR;
        let area = Rect::new(0, 0, 100, 30);
        let (_, second) = ui::layout(area, &deck).panes[1];
        let inside = ui::inside(second);
        let mut turn = |column, row| {
            let kind = MouseEventKind::ScrollUp;
            let modifiers = KeyModifiers::NONE;
            on_mouse(
                area,
                &mut deck,
                MouseEvent {
                    kind,
                    column,
                    row,
                    modifiers,
                },
            );
            deck.take_outgoing()
        };
        let at = |row, col| ClientMsg::Wheel {
            pane: 2,
            up: true,
            row,
            col,
        };
        assert_eq!(turn(inside.x + 4, inside.y + 2), [at(2, 4)]);
        // Its title is above the program's screen, and the margin beside it.
        assert_eq!(turn(second.x, second.y), [at(0, 0)]);
    }

    #[test]
    fn a_click_on_the_count_of_alerts_opens_the_log() {
        let mut deck = Deck::new(Prefix::parse("ctrl-]").unwrap(), PathBuf::from("/"));
        deck.unread = 3;
        click(&mut deck, Rect::new(0, 0, 100, 30), 95, 29);
        assert_eq!((deck.mode, deck.unread), (Mode::Log { sel: 0 }, 0));
    }

    #[test]
    fn the_footer_of_the_new_agent_dialog_is_not_read_as_the_chords_under_it() {
        let area = Rect::new(0, 0, 100, 30);
        // Running, then exited: a shell closes at once, and an agent would be resumed.
        for exited in [None, Some(WireKind::Shell), Some(WireKind::Claude)] {
            let mut deck = Deck::new(Prefix::parse("ctrl-]").unwrap(), PathBuf::from("/"));
            let mut first = meta(1);
            if let Some(kind) = exited {
                (first.kind, first.exited) = (kind, true);
            }
            deck.take(Incoming::Msg(DaemonMsg::Panes(vec![first, meta(2)])));
            deck.unread = 3;
            deck.take_outgoing();
            let footer = ui::layout(area, &deck).footer;
            let cancels: Vec<u16> = (0..area.width)
                .filter(|&column| {
                    deck.mode = Mode::NewKind;
                    let action = click(&mut deck, area, column, footer.y);
                    assert!(matches!(action, Action::None), "{exited:?} {column}");
                    assert_eq!(deck.focus, 0, "{exited:?} {column}");
                    assert_eq!(deck.take_outgoing(), [], "{exited:?} {column}");
                    assert!(matches!(deck.mode, Mode::NewKind | Mode::Normal), "{exited:?} {column}");
                    deck.mode == Mode::Normal
                })
                .collect();
            // ` New agent   c g x a o s r start   Esc cancel`
            assert_eq!(cancels, (35..45).collect::<Vec<_>>(), "{exited:?}");
            assert_eq!(deck.unread, 3);
        }
    }

    #[test]
    fn a_second_click_on_what_opened_the_dialog_leaves_it_open() {
        let mut deck = Deck::new(Prefix::parse("ctrl-]").unwrap(), PathBuf::from("/"));
        let area = Rect::new(0, 0, 100, 30);
        let frames = ui::layout(area, &deck);
        let new = frames.new.expect("a list");
        for (column, row) in [(new.x + 3, new.y), (2, frames.footer.y)] {
            deck.mode = Mode::Normal;
            click(&mut deck, area, column, row);
            click(&mut deck, area, column, row);
            assert_eq!(deck.mode, Mode::NewKind, "{column} {row}");
        }
    }

    #[test]
    fn a_click_on_an_entry_does_not_move_a_list_that_is_too_long() {
        let mut deck = Deck::new(Prefix::parse("ctrl-]").unwrap(), PathBuf::from("/"));
        deck.take(Incoming::Msg(DaemonMsg::Panes((1..=30).map(meta).collect())));
        deck.focus = 29;
        let area = Rect::new(0, 0, 100, 24);
        let draw = |deck: &mut Deck| {
            let backend = ratatui::backend::TestBackend::new(area.width, area.height);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|f| ui::render(f, deck, Utc::now())).unwrap();
            ui::layout(area, deck).entries
        };
        let shown = draw(&mut deck);
        let (first, row) = shown[0];
        click(&mut deck, area, row.x + 3, row.y);
        assert_eq!(deck.focus, first);
        assert_eq!(draw(&mut deck), shown);
        // A focus that leaves what is shown takes the list along, no further than it has to.
        deck.focus = first - 1;
        assert_eq!(draw(&mut deck)[0].0, first - 1);
        deck.focus = 29;
        assert_eq!(draw(&mut deck), shown);
    }

    fn meta(id: u64) -> PaneMeta {
        PaneMeta {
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
        }
    }

    #[test]
    fn the_mouse_moves_the_focus_only_while_the_daemon_is_there() {
        let mut deck = Deck::new(Prefix::parse("ctrl-]").unwrap(), PathBuf::from("/"));
        deck.take(Incoming::Msg(DaemonMsg::Panes(vec![meta(1), meta(2)])));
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
}
