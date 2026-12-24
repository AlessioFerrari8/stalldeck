//! Deck state and key handling. The terminal and the event loop live in main.rs.

use crate::client::{self, AHEAD, Effect, End, Incoming, Link, Remote};
use crate::command::{self, CommandLine};
use crate::emu::PICK_MAX;
use crate::hub::{self, LogEntry, LogLevel, View, plain};
use crate::kept::COMMAND_MAX;
use crate::keymap::{Act, Keymap};
use crate::keys;
use crate::layout;
use crate::model::PaneState;
use crate::platform;
use crate::proto::{
    COMMAND_MINOR, ClientMsg, DaemonMsg, LayoutCommandView, Leftover, MARK_MINOR, MOVE_MINOR, MarkOp, Motion, PaneId,
    PickUnit, REPORT_MINOR, ReplyBody, Request, UiState, WHEEL_MINOR, WireLeftoverEnd,
};
use crate::pty::Kind;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Whether copy mode selects, and then whether by whole lines.
pub type Selecting = Option<bool>;

/// What the user has copied, on its way to the clipboard.
#[derive(Debug, PartialEq, Eq)]
pub struct Copied {
    pub text: String,
    /// Selected with the mouse: a window keeps that for its middle click too.
    pub by_mouse: bool,
}

/// A button held down on a pane, and what a drag from there takes.
struct Grip {
    pane: PaneId,
    /// The cell the pointer was last at, as (row, column) of the pane's screen.
    at: (i32, u16),
    unit: PickUnit,
    /// Whether the daemon has been told: a click that goes nowhere selects nothing.
    started: bool,
}

/// How close in time the clicks on one cell come to count as one double or triple click.
const DOUBLE_CLICK: Duration = Duration::from_millis(500);

/// The longest text that can be searched for, in characters.
const SEARCH_CHARS: usize = 200;

/// How long an alert or error stays in the footer.
const FLASH_FOR: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    Normal,
    /// The prefix key was pressed: the next key is a deck command.
    Prefix,
    /// Scrolling the focused pane's history.
    Scroll,
    /// Choosing what to start.
    NewKind,
    /// Typing the directory for the new pane. `cands` are what Tab or ↑↓ offer and `sel` the
    /// one taken from them; `recent` tells which: folder names that complete the last segment
    /// of the input, or whole recent directories.
    NewDir {
        kind: Kind,
        /// What it is to run, for a [`Kind::Command`].
        runs: Option<CommandLine>,
        input: String,
        cands: Vec<String>,
        sel: Option<usize>,
        recent: bool,
    },
    /// Typing a new name for the focused pane.
    Rename {
        input: String,
    },
    /// Typing the command a new pane is to run.
    NewCommand {
        input: String,
    },
    /// Asking before a layout runs `commands` of its own. `first` is the first line of the list that is shown,
    /// `seen` how many lines from its top have been on the screen, after the width they were wrapped to, and
    /// `read` once that is all of them: only then does `y` count.
    Confirm {
        name: String,
        resume: bool,
        commands: Vec<LayoutCommandView>,
        first: usize,
        seen: (u16, usize),
        read: bool,
    },
    /// Typing the name to save the deck's layout under.
    SaveLayout {
        input: String,
    },
    /// The cost of every session seen so far.
    Costs,
    /// The alert log, newest first; `sel` counts from the newest.
    Log {
        sel: usize,
    },
    /// Everything known about the focused pane's session.
    Inspect,
    /// The programs a daemon that is gone has left running. The first `listed` of them are on the screen:
    /// those are what `y` ends.
    Leftovers {
        left: Vec<Leftover>,
        listed: usize,
        ending: Ending,
    },
    Help,
    /// Typing what to look for in the text of this pane.
    Search {
        pane: PaneId,
        input: String,
        /// Set when it was opened from copy mode, which it goes back to.
        from_copy: Option<Selecting>,
    },
    /// Moving a cursor in the text of this pane, to select and copy.
    Copy {
        pane: PaneId,
        selecting: Selecting,
        /// What was last searched for from here, and which match of how many the cursor went to.
        pattern: Option<String>,
        found: Option<(u32, u32)>,
    },
    /// At a match of `pattern` in the history of this pane. `found` is which one, counted from the newest, of
    /// how many, both 0 with none, once the daemon has said.
    Found {
        pane: PaneId,
        pattern: String,
        found: Option<(u32, u32)>,
    },
    /// Asking before the program of this pane, still running, is ended by closing it. `seen` once the question
    /// is on the screen: only then does `y` count.
    Close {
        pane: PaneId,
        seen: bool,
    },
}

/// How far the dialog of the programs left running is.
#[derive(Debug, Clone, PartialEq)]
pub enum Ending {
    /// The user has not said `y`.
    Offered,
    /// The daemon has been asked to end those on the screen.
    Sent,
    /// What it said became of each of them.
    Answered(Vec<(u32, WireLeftoverEnd)>),
}

/// What is said of a program the daemon was asked to end.
pub(crate) fn outcome(end: WireLeftoverEnd) -> &'static str {
    match end {
        WireLeftoverEnd::Ended => "ended",
        WireLeftoverEnd::Gone => "had ended already",
        WireLeftoverEnd::Recycled => "refused: the pid is another program's now",
        WireLeftoverEnd::Refused => "not ended: the daemon refused",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    /// Leave the daemon and its panes as they are, and end.
    Detach,
    /// Attach to a daemon again, after the last one has gone.
    Reconnect,
}

/// The key that starts a deck command, `Ctrl-]` by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Prefix(pub char);

impl Prefix {
    /// "ctrl-b", "C-b", "^b" or "ctrl-]".
    pub fn parse(s: &str) -> Option<Prefix> {
        let s = s.trim().to_ascii_lowercase();
        let rest = s
            .strip_prefix("ctrl-")
            .or_else(|| s.strip_prefix("c-"))
            .or_else(|| s.strip_prefix('^'))?;
        let mut chars = rest.chars();
        let c = chars.next()?;
        (chars.next().is_none() && (c.is_ascii_lowercase() || "[\\]^_@".contains(c))).then_some(Prefix(c))
    }

    pub fn label(self) -> String {
        format!("Ctrl-{}", self.0.to_ascii_uppercase())
    }

    pub fn matches(self, key: &KeyEvent) -> bool {
        if !key.modifiers.contains(KeyModifiers::CONTROL) {
            return false;
        }
        let KeyCode::Char(c) = key.code else { return false };
        let c = c.to_ascii_lowercase();
        // crossterm reports the bytes 0x1c-0x1f (Ctrl-\ ] ^ _) as the digits 4-7.
        let alias = match self.0 {
            '\\' => '4',
            ']' => '5',
            '^' => '6',
            '_' => '7',
            other => other,
        };
        c == self.0 || c == alias
    }

    /// The key typed to the program when the prefix is pressed twice.
    pub fn key(self) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(self.0), KeyModifiers::CONTROL)
    }
}

/// What a request that is on its way will change here when its answer comes.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Asked {
    /// A new pane, which a restarted one is too: whether it is to be focused, and whether it is to be marked,
    /// as the one it takes the place of was.
    NewPane {
        focus: bool,
        marked: bool,
    },
    /// A layout, whose view this deck takes on.
    Load {
        name: String,
        resume: bool,
    },
    /// Another change of the panes.
    Panes,
    Rename,
    /// The layout is saved under this name. `replaces` when one of that name was there.
    Save {
        name: String,
        replaces: bool,
    },
    /// Which programs a daemon that is gone has left running, for the dialog.
    Leftovers,
    EndLeftovers,
}

impl Asked {
    /// Whether what is typed next waits for the answer: it may be meant for the panes as they are after it,
    /// or for the dialog that the answer opens.
    fn holds_input(&self) -> bool {
        matches!(
            self,
            Asked::NewPane { .. } | Asked::Load { .. } | Asked::Panes | Asked::Leftovers
        )
    }
}

/// How the grid places the panes it shows, the first of them in the order of the list first.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Preset {
    /// Rows and columns, as even as they come.
    #[default]
    Grid,
    /// The first pane large on the left, the others one above the other beside it.
    Main,
    /// Side by side.
    Columns,
    /// One above the other.
    Rows,
}

impl Preset {
    /// The one after this, round again after the last.
    fn next(self) -> Preset {
        match self {
            Preset::Grid => Preset::Main,
            Preset::Main => Preset::Columns,
            Preset::Columns => Preset::Rows,
            Preset::Rows => Preset::Grid,
        }
    }

    /// What the configuration file calls it.
    pub fn name(self) -> &'static str {
        match self {
            Preset::Grid => "grid",
            Preset::Main => "main",
            Preset::Columns => "columns",
            Preset::Rows => "rows",
        }
    }
}

/// Whether `key` says yes to what a dialog asks before it ends a program.
fn is_yes(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char('y' | 'Y')) && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// How long what is typed waits for a change of the panes (see [`Deck::holds_input`]) before the user is
/// told so.
const HOLD_QUIETLY: Duration = Duration::from_secs(2);

/// Something typed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Typed {
    Key(KeyEvent),
    Paste(String),
}

/// The key of the new pane dialog that asks for a command to run.
pub const COMMAND_KEY: char = 'r';

/// How many lines of the commands of a layout a page is at most: the drawing keeps it from skipping any.
const CONFIRM_PAGE: usize = 8;

/// The longest reason for a lost connection, in characters.
const LOST_MAX: usize = 300;

/// What this client shows: each pane on the screen with its rows and columns, and the rest of the view.
type Shown = (Vec<(PaneId, u16, u16)>, UiState);

/// What one person at one terminal sees and does. The panes and all that is known about them are the
/// daemon's: here is a copy of it, [`Deck::remote`], and what changes it is a message.
///
/// The deck itself has no connection. It takes what came with [`Deck::take`], and what it wants to send
/// waits until [`Deck::take_outgoing`]; [`Deck::exchange`] does both over a [`Link`].
pub struct Deck {
    pub remote: Remote,
    /// The place of the focused pane among the panes.
    pub focus: usize,
    /// All panes tiled, instead of only the focused one.
    pub grid: bool,
    /// In the grid, the focused pane shown alone for a while; `z` or `Enter` tiles again.
    pub zoom: bool,
    pub sidebar: bool,
    /// How the grid places its panes.
    pub preset: Preset,
    /// Show only the marked panes, while the focused one is marked: going to another pane shows all of them
    /// until a marked one has the focus again.
    pub only_marked: bool,
    /// The panes this client has marked.
    marked: HashSet<PaneId>,
    /// The first pane among the entries of the list, as the last draw had it: it stays while the focus is in
    /// what is shown of a list that is too long.
    pub list_first: usize,
    pub mode: Mode,
    pub prefix: Prefix,
    /// Which key does what, after the prefix and without it.
    pub keys: Keymap,
    /// Why the configuration file does not count, to be said at each attach.
    pub wrong_config: Option<String>,
    pub flash: Option<(String, Instant)>,
    pub launch_cwd: PathBuf,
    /// Inner size (rows, cols) a new pane starts with; refreshed on every draw.
    pub pane_size: (u16, u16),
    /// The panes the last draw had on the screen, with the rows and columns each has there. Drawing
    /// resizes nothing: [`Deck::report_view`] tells the daemon.
    pub shown: Vec<(PaneId, u16, u16)>,
    /// Whether each of `Kind::ALL` can be started: its program is on `PATH`. Read once, at
    /// start; a shell is always available.
    pub available: [bool; 6],
    /// The agents of the configuration file, each with whether its program was found.
    agents: Vec<(CommandLine, bool)>,
    /// The variables of this client that the panes it starts get (see [`platform::client_env`]).
    pub env: Vec<(String, String)>,
    /// Alerts that arrived since the log was last opened.
    pub unread: usize,
    /// Whether an alert rings the terminal bell (`--no-bell` turns it off).
    pub bell: bool,
    /// A bell is due: the main loop rings it after the next frame and clears this.
    pub pending_bell: bool,
    /// What a program's wish to set the clipboard gets (`--osc52`).
    pub osc52: Osc52,
    /// Text that is to go to the clipboard: the main loop sees to it and takes it.
    pub pending_copy: Option<String>,
    /// What the user has selected and copied, for the client to put on the clipboard.
    pub copied: Option<Copied>,
    /// The copies asked for and not answered yet, each with its pane and whether the mouse made it. One of a pane
    /// that was closed meanwhile may never be answered.
    copy_asked: VecDeque<(PaneId, bool)>,
    grip: Option<Grip>,
    /// The clicks that came in a row on one cell, and when and where the last one was.
    clicks: (u32, Option<(Instant, PaneId, u16, u16)>),
    /// The pane in which what the mouse selected is still marked.
    highlight: Option<PaneId>,
    /// The request the user is asked about, under `--osc52 ask`.
    wish: Option<Wish>,
    /// Leaving was found in what had been held, once it was let go: the main loop leaves.
    pub pending_detach: bool,
    /// Whether this client is before its user, as far as its window can tell.
    looking: bool,
    /// The daemon is gone, and why. What it had last stays on the screen.
    pub lost: Option<String>,
    /// It went without a goodbye: whether it lives, and its panes with it, is not known.
    pub cut_off: bool,
    /// Whether the daemon has said which panes there are.
    listed: bool,
    /// As `offer_last` found it.
    last_panes: usize,
    /// What the daemon was last told of the view.
    reported: Option<Shown>,
    outgoing: Vec<ClientMsg>,
    asked: HashMap<u32, (Asked, Instant)>,
    /// The error of the last request that was refused, for [`Deck::wait_for_answers`].
    refusal: Option<String>,
    /// What was typed since the panes began to change, for the panes as they are after that.
    held: Vec<Typed>,
    /// A pane to be focused as soon as it is in the list.
    awaited: Option<PaneId>,
    /// The panes asked for together with a layout that waits to be confirmed: a layout opens only where there
    /// are none, so they come after it.
    after_load: Vec<Opening>,
    /// The pane the rename dialog was opened for: another client can close it meanwhile.
    renaming: Option<PaneId>,
}

/// A pane that is to be opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opening {
    pub kind: Kind,
    /// What it runs, for a [`Kind::Command`].
    pub runs: Option<CommandLine>,
    pub cwd: PathBuf,
    pub name: Option<String>,
}

/// A program's request to set the clipboard that waits for the user's word.
struct Wish {
    pane: PaneId,
    text: String,
    /// The question has been on the screen: only then can a key answer it.
    seen: bool,
}

/// What `--osc52` says of the programs' clipboard (spec §3.3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Osc52 {
    /// Nothing is copied.
    #[default]
    Off,
    /// Each request is asked about in the footer.
    Ask,
    /// Every request is copied.
    On,
}

impl Deck {
    /// The pane that asks to set the clipboard, by its number, and what it wants there, while that is a question
    /// to the user. The text is as the program sent it: who shows it cleans it first.
    pub fn copy_question(&self) -> Option<(usize, &str)> {
        let wish = self.wish.as_ref()?;
        let at = self.remote.panes.iter().position(|p| p.state.id == wish.pane)?;
        Some((at + 1, &wish.text))
    }

    /// The question is on the screen from now on.
    pub fn copy_question_shown(&mut self) {
        if let Some(wish) = &mut self.wish {
            wish.seen = true;
        }
    }

    /// Something else than an answer was done: a question that was seen goes, and nothing is copied.
    pub fn drop_copy(&mut self) {
        self.wish.take_if(|wish| wish.seen);
    }

    /// Whether `key` answered the question, with `Alt+Y`. Any other takes it away and is not used up.
    fn answer_copy(&mut self, key: &KeyEvent) -> bool {
        let Some(wish) = self.wish.take_if(|wish| wish.seen) else {
            return false;
        };
        let modifiers = key.modifiers & (KeyModifiers::ALT | KeyModifiers::CONTROL);
        let accepted = matches!(key.code, KeyCode::Char('y' | 'Y')) && modifiers == KeyModifiers::ALT;
        if accepted {
            self.pending_copy = Some(wish.text);
        }
        accepted
    }

    fn copy_wanted(&mut self, pane: PaneId, text: String) {
        if !self.remote.panes.iter().any(|p| p.state.id == pane) {
            return;
        }
        match self.osc52 {
            Osc52::Off => {}
            Osc52::On => self.pending_copy = Some(text),
            // The first question stays until it is answered: a later one that took its place as the key went
            // down would be accepted unread.
            Osc52::Ask if self.copy_question().is_some() => {}
            Osc52::Ask => {
                self.wish = Some(Wish {
                    pane,
                    text,
                    seen: false,
                });
            }
        }
    }

    pub fn new(prefix: Prefix, launch_cwd: PathBuf) -> Self {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let available = Kind::ALL.map(|k| k == Kind::Shell || platform::on_path(&k.program(), &path));
        Self {
            remote: Remote::new(),
            focus: 0,
            grid: false,
            zoom: false,
            sidebar: true,
            list_first: 0,
            mode: Mode::Normal,
            prefix,
            keys: Keymap::default(),
            wrong_config: None,
            preset: Preset::default(),
            only_marked: false,
            marked: HashSet::new(),
            flash: None,
            launch_cwd,
            pane_size: (24, 80),
            shown: Vec::new(),
            available,
            agents: Vec::new(),
            env: Vec::new(),
            unread: 0,
            bell: false,
            pending_bell: false,
            osc52: Osc52::Off,
            pending_copy: None,
            copied: None,
            copy_asked: VecDeque::new(),
            grip: None,
            clicks: (0, None),
            highlight: None,
            wish: None,
            pending_detach: false,
            looking: true,
            lost: None,
            cut_off: false,
            listed: false,
            last_panes: 0,
            reported: None,
            outgoing: Vec::new(),
            asked: HashMap::new(),
            refusal: None,
            held: Vec::new(),
            awaited: None,
            after_load: Vec::new(),
            renaming: None,
        }
    }

    /// Starts over with the daemon at the other end of `link`, and returns when it has said all it says
    /// to a client that attaches, so that the first draw has the panes. With `news`, for who started
    /// that daemon, its alerts so far are news: they were raised before anybody could see them. What was
    /// there before stays when this fails.
    pub fn attach(&mut self, link: &mut Link, limit: Duration, news: bool) -> Result<()> {
        let before = (std::mem::take(&mut self.remote), self.focus, self.cut_off);
        (self.mode, self.unread) = (Mode::Normal, 0);
        (self.lost, self.flash, self.refusal) = (None, None, None);
        (self.awaited, self.renaming) = (None, None);
        self.after_load.clear();
        (self.wish, self.pending_copy) = (None, None);
        (self.grip, self.highlight, self.copied) = (None, None, None);
        self.copy_asked.clear();
        (self.listed, self.reported) = (false, None);
        self.shown.clear();
        self.outgoing.clear();
        self.asked.clear();
        self.held.clear();
        self.remote.minor = link.minor;
        if let Err(e) = self.take_first(link, limit) {
            (self.remote, self.focus, self.cut_off) = before;
            return Err(e);
        }
        self.cut_off = false;
        // A daemon takes every client that attaches to be looked at.
        if !self.looking {
            self.tell_looking();
        }
        if news && let Some(entry) = self.remote.log.back().cloned() {
            self.flash_alert(&entry);
            self.unread = self.remote.log.len();
        }
        Ok(())
    }

    fn take_first(&mut self, link: &mut Link, limit: Duration) -> Result<()> {
        let until = Instant::now() + limit;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let incoming = link.recv(left).context("the daemon does not say which panes it has")?;
            // The first messages end with the limits.
            let last = matches!(incoming, Incoming::Msg(DaemonMsg::Limits(_)));
            self.take(incoming);
            if let Some(why) = &self.lost {
                bail!("{why}");
            }
            if last {
                return Ok(());
            }
        }
    }

    /// Sends what is to be sent, and takes what has come, but for a limited number of messages: a pane that
    /// floods its screen must not keep the deck from drawing or from the keyboard. Returns whether there
    /// may be more.
    pub fn exchange(&mut self, link: &mut Link) -> bool {
        self.send(link);
        let mut taken = 0;
        while taken < AHEAD
            && self.lost.is_none()
            && let Some(incoming) = link.recv(Duration::ZERO)
        {
            self.take(incoming);
            taken += 1;
        }
        // What came may have to be answered.
        self.send(link);
        taken == AHEAD
    }

    /// Sends what is to be sent, which never waits.
    pub fn send(&mut self, link: &Link) {
        for msg in self.take_outgoing() {
            // A request that fits no frame is never sent, so no answer comes for it: it is refused here.
            let unsendable = match &msg {
                ClientMsg::Req { id, .. } if client::fits(&msg).is_err() => Some(*id),
                _ => None,
            };
            // That a connection is over, and why, comes over the link.
            if let Err(e) = link.send(msg) {
                match unsendable {
                    Some(id) => {
                        let result = Err(format!("{e:#}"));
                        self.take(Incoming::Msg(DaemonMsg::Reply { id, result }));
                    }
                    None => self.flash(format!("{e:#}")),
                }
            }
        }
    }

    /// Exchanges messages until every request has its answer, for `limit` at most: for the panes opened
    /// before the first draw. Returns why the last one was refused, if one was. That there is no answer, or
    /// no daemon any more, is an error.
    pub fn wait_for_answers(&mut self, link: &mut Link, limit: Duration) -> Result<Option<String>> {
        let until = Instant::now() + limit;
        self.refusal = None;
        while !self.asked.is_empty() {
            self.send(link);
            // What could not be sent has been answered by that.
            if self.asked.is_empty() {
                break;
            }
            let left = until.saturating_duration_since(Instant::now());
            let incoming = link.recv(left).context("the daemon does not answer")?;
            self.take(incoming);
        }
        match &self.lost {
            Some(why) => bail!("{why}"),
            None => Ok(self.refusal.take()),
        }
    }

    /// Says goodbye, with the view as it is now for the next client to start from. Whether the daemon took all
    /// that it was sent within `limit`.
    pub fn detach(mut self, link: Link, limit: Duration) -> bool {
        self.report_view();
        self.send(&link);
        link.detach(limit)
    }

    /// The messages for the daemon since the last call, in their order.
    pub fn take_outgoing(&mut self) -> Vec<ClientMsg> {
        std::mem::take(&mut self.outgoing)
    }

    /// How many panes have a program that has not ended, as far as this client was told.
    pub fn running(&self) -> usize {
        self.remote.panes.iter().filter(|p| !p.state.exited).count()
    }

    /// Whether a request has no answer yet.
    pub fn is_waiting(&self) -> bool {
        !self.asked.is_empty()
    }

    /// Whether what is typed has to wait, since the panes are about to change: what follows `Enter` in the
    /// new pane dialog is meant for the new pane, and until the answer is here it would go to the old one.
    /// There is no limit: the daemon does one thing after the other, so what went to the old pane meanwhile
    /// would not get there before the answer either.
    pub fn holds_input(&self) -> bool {
        self.asked.values().any(|(asked, _)| asked.holds_input())
    }

    /// Whether something typed still waits for the panes to change, and would be lost by leaving now.
    pub fn holds_typing(&self) -> bool {
        !self.held.is_empty()
    }

    /// Keeps `typed` until the panes have changed. Only leaving does not wait for that.
    fn hold(&mut self, typed: Typed) -> Action {
        let prefixed = self.held_prefix();
        // After the prefix a chord is for the program, so it does not leave.
        let leaves = |key: &KeyEvent| match self.keys.chord(key) {
            Some(act) => !prefixed && act == Act::Detach,
            None => prefixed && self.keys.command(key) == Some(Act::Detach),
        };
        if matches!(&typed, Typed::Key(key) if leaves(key)) {
            // A prefix that waits was part of leaving, and is not typing that is lost.
            if prefixed {
                self.held.pop();
            }
            return Action::Detach;
        }
        self.held.push(typed);
        let late = |(asked, at): &(Asked, Instant)| asked.holds_input() && at.elapsed() >= HOLD_QUIETLY;
        if self.asked.values().any(late) {
            let waits = "what you type waits until the daemon answers";
            self.flash(match self.key_for(Act::Detach) {
                Some(key) => format!("{waits} · {key} leaves"),
                None => waits.into(),
            });
        }
        Action::None
    }

    /// Whether what is held ends with a prefix that waits for its command, and not with one that is the
    /// command of another.
    fn held_prefix(&self) -> bool {
        let is_prefix = |typed: &&Typed| matches!(typed, Typed::Key(key) if self.prefix.matches(key));
        self.held.iter().rev().take_while(is_prefix).count() % 2 == 1
    }

    /// Does what was typed meanwhile, now that the panes have changed, up to what changes them again or
    /// leaves.
    fn release_held(&mut self) {
        let mut held = std::mem::take(&mut self.held).into_iter();
        while !self.holds_input()
            && !self.pending_detach
            && let Some(typed) = held.next()
        {
            match typed {
                // It was pressed on the pane that was focused then, and most likely is a repeat of the press
                // that changed the panes: it never closes another one.
                Typed::Key(key) if self.mode != Mode::Prefix && self.closes(&key) => {}
                // Not all that leaves is known to when it is typed: the first prefix after `?` closes the help.
                Typed::Key(key) => self.pending_detach = self.on_key(key) == Action::Detach,
                Typed::Paste(text) => self.on_paste(&text),
            }
        }
        self.held.extend(held);
    }

    /// Flashes `why` the panes are not as they were to be, and forgets what was typed for that: no other pane
    /// is to get it.
    fn drop_held(&mut self, why: &str) {
        if self.held.is_empty() {
            self.flash(why);
        } else {
            self.held.clear();
            // What is lost first: a long reason is cut off at the end.
            self.flash(format!("what you typed is dropped · {why}"));
        }
    }

    /// Takes one thing that came from the daemon.
    pub fn take(&mut self, incoming: Incoming) {
        let lists = matches!(incoming, Incoming::Msg(DaemonMsg::Panes(_)));
        // Where `last` is comes with the one, and that no pane is left with the other.
        let empties = lists || matches!(incoming, Incoming::Msg(DaemonMsg::Attached { .. }));
        let focused = self.focused();
        let effect = self.remote.take(incoming);
        if lists {
            self.listed = true;
            self.follow(focused);
            self.keep_to_marked_pane();
            self.forget_gone_marks();
            self.forget_mouse_of_gone_panes();
        }
        if empties {
            self.offer_last();
        }
        match effect {
            None => {}
            Some(Effect::Attached(view)) => {
                // The numbers of the panes are those of this daemon.
                (self.only_marked, self.marked) = (false, HashSet::new());
                self.start_from(view);
                self.say_wrong_config();
            }
            Some(Effect::Alert(entry)) => self.alerted(&entry),
            Some(Effect::Bell) => self.pending_bell |= self.bell,
            Some(Effect::Clipboard { pane, text }) => self.copy_wanted(pane, text),
            Some(Effect::Found { pane: of_pane, at, of }) => {
                if let Mode::Found { pane, found, .. } | Mode::Copy { pane, found, .. } = &mut self.mode
                    && *pane == of_pane
                {
                    *found = Some((at, of));
                }
            }
            Some(Effect::Copied { pane, text, cut }) => self.copy_came(pane, text, cut),
            Some(Effect::Unmarked(pane)) => self.marks_dropped(pane),
            Some(Effect::Reply { id, result }) => {
                if let Some((asked, _)) = self.asked.remove(&id) {
                    self.answered(asked, result);
                    if !self.holds_input() {
                        self.release_held();
                    }
                }
            }
            Some(Effect::Resync(pane)) => self.outgoing.push(ClientMsg::Resync { pane }),
            Some(Effect::End(end)) => {
                self.cut_off = !matches!(end, End::Bye(_));
                self.lose(&end.to_string());
            }
        }
    }

    /// Looks up, for an empty deck, how many panes `last` has, which `r` then opens again. It is read when the
    /// deck becomes empty, not at each frame that shows the offer.
    pub(crate) fn offer_last(&mut self) {
        let dir = self
            .remote
            .layouts_dir
            .as_ref()
            .filter(|_| self.remote.panes.is_empty());
        let last = dir.and_then(|dir| layout::load(dir, layout::LAST).ok());
        self.last_panes = last.map_or(0, |last| last.panes.len());
    }

    /// How many panes of last time an empty deck has to offer.
    pub fn last_panes(&self) -> usize {
        if self.remote.panes.is_empty() {
            self.last_panes
        } else {
            0
        }
    }

    /// Flashes an alert that is in the log by now, and counts it as unread.
    fn alerted(&mut self, entry: &LogEntry) {
        self.flash_alert(entry);
        match &mut self.mode {
            // It counts from the newest: it moves down with the entry it was on, and when that was
            // the oldest and fell off, it stays on the oldest.
            Mode::Log { sel } => *sel = (*sel + 1).min(self.remote.log.len().saturating_sub(1)),
            _ => self.unread += 1,
        }
    }

    /// Something this client has to say, to be found in the log later: an alert of its own, until the next
    /// attach takes the daemon's log.
    pub fn note(&mut self, title: &str, body: &str) {
        let entry = LogEntry {
            at: Local::now(),
            pane: None,
            level: LogLevel::Warn,
            title: title.into(),
            body: body.into(),
        };
        self.remote.keep(entry.clone());
        self.alerted(&entry);
    }

    /// Puts what is wrong with the configuration file in the log, unless the daemon, which reads it as well, has.
    fn say_wrong_config(&mut self) {
        let Some(why) = self.wrong_config.clone() else {
            return;
        };
        let said = |e: &LogEntry| e.title == "configuration" && e.body == why;
        if !self.remote.log.iter().any(said) {
            self.note("configuration", &why);
        }
    }

    /// The connection is over: nothing more is asked or sent, and the picture stays.
    pub fn lose(&mut self, why: &str) {
        self.lost = Some(plain(why, LOST_MAX));
        self.mode = Mode::Normal;
        self.asked.clear();
        self.held.clear();
        self.outgoing.clear();
        (self.wish, self.pending_copy) = (None, None);
        (self.grip, self.highlight, self.copied) = (None, None, None);
        self.copy_asked.clear();
    }

    /// Takes on a view that was saved, as soon as its pane is in the list.
    fn start_from(&mut self, view: View) {
        (self.grid, self.sidebar, self.zoom) = (view.grid, view.sidebar, false);
        if let Some(pane) = view.focus {
            self.focus_when_there(pane);
        }
    }

    fn answered(&mut self, asked: Asked, result: Result<ReplyBody, String>) {
        match (asked, result) {
            (Asked::NewPane { focus: true, marked }, Ok(ReplyBody::Pane(pane))) => {
                if marked {
                    self.marked.insert(pane);
                }
                self.focus_when_there(pane);
                // The daemon sends the list first, so it was closed again already.
                if self.awaited.is_some() && !self.held.is_empty() {
                    self.drop_held("the new pane is closed");
                }
            }
            (Asked::Load { .. }, Ok(ReplyBody::Loaded { ui })) => {
                self.start_from(ui.into());
                self.open_after_load(false);
            }
            (Asked::Load { name, resume }, Ok(ReplyBody::Confirm(commands))) => {
                // Typed before the commands could be read: none of it is an answer, and no pane is to get it.
                if !self.held.is_empty() {
                    self.held.clear();
                    self.flash("what you typed is dropped: it was before the commands");
                }
                self.mode = Mode::Confirm {
                    name,
                    resume,
                    commands,
                    first: 0,
                    seen: (0, 0),
                    read: false,
                };
            }
            (Asked::Save { name, replaces: false }, Ok(_)) => self.flash(format!("layout saved as {name}")),
            (Asked::Save { name, replaces: true }, Ok(_)) => {
                self.flash(format!("layout {name} saved over the one of that name"))
            }
            (Asked::Leftovers, Ok(ReplyBody::Leftovers(left))) => self.offer_to_end(left),
            (Asked::EndLeftovers, Ok(ReplyBody::LeftoversEnded(ended))) => self.tell_ended(ended),
            (_, Ok(_)) => {}
            (asked, Err(why)) => {
                match asked.holds_input() {
                    true => self.drop_held(&why),
                    false => self.flash(why.clone()),
                }
                self.refusal = Some(why);
                if matches!(asked, Asked::Load { .. }) {
                    self.open_after_load(true);
                }
            }
        }
    }

    /// Opens the dialog of the programs `left` running, or says that there are none.
    fn offer_to_end(&mut self, left: Vec<Leftover>) {
        if left.is_empty() {
            self.flash("no program is left running");
            return;
        }
        // Typed before the list could be read: none of it is an answer to it, and no pane is to get it.
        if !self.held.is_empty() {
            self.held.clear();
            self.flash("what you typed is dropped: it was before the list");
        }
        let cleaned = |l: Leftover| Leftover {
            command: plain(&l.command, COMMAND_MAX),
            ..l
        };
        let left = left.into_iter().map(cleaned).collect();
        self.mode = Mode::Leftovers {
            left,
            listed: 0,
            ending: Ending::Offered,
        };
    }

    /// Shows in the dialog what became of each program, or flashes it when that dialog is closed by now.
    fn tell_ended(&mut self, ended: Vec<(u32, WireLeftoverEnd)>) {
        if let Mode::Leftovers {
            left,
            listed,
            ending: ending @ Ending::Sent,
        } = &mut self.mode
            && left
                .iter()
                .take(*listed)
                .map(|l| l.pid)
                .eq(ended.iter().map(|&(pid, _)| pid))
        {
            *ending = Ending::Answered(ended);
            return;
        }
        let said: Vec<String> = ended
            .iter()
            .map(|&(pid, end)| format!("{pid} {}", outcome(end)))
            .collect();
        self.flash(said.join(" · "));
    }

    /// Keeps the focus where it was after the list of panes has changed: on the pane `focused`, or, when
    /// that was closed or restarted by whomever, on the one now in its place, or else on the last.
    fn follow(&mut self, focused: Option<PaneId>) {
        let awaited = self.awaited.is_some_and(|id| self.focus_pane(id));
        if awaited {
            self.awaited = None;
        } else if !focused.is_some_and(|id| self.focus_pane(id)) {
            self.focus = self.focus.min(self.remote.panes.len().saturating_sub(1));
        }
        // These are about a pane.
        if self.remote.panes.is_empty() && matches!(self.mode, Mode::Scroll | Mode::Inspect | Mode::Rename { .. }) {
            self.mode = Mode::Normal;
        }
        if let Mode::Close { pane, .. } = self.mode
            && !self.remote.panes.iter().any(|p| p.state.id == pane)
        {
            self.mode = Mode::Normal;
        }
        let panes = &self.remote.panes;
        self.wish.take_if(|wish| !panes.iter().any(|p| p.state.id == wish.pane));
    }

    /// Queues a request, whose answer is dealt with as `asked` says.
    fn ask(&mut self, asked: Asked, req: Request) {
        let (id, msg) = self.remote.request(req);
        self.asked.insert(id, (asked, Instant::now()));
        self.outgoing.push(msg);
    }

    /// Tells the daemon which panes this client shows, at which sizes, and the view that is saved, when any
    /// of it is not what it was last told. To be called after each draw.
    pub fn report_view(&mut self) {
        // Before the list has come there is no focus to tell, and the daemon would keep that for the next
        // client.
        if !self.listed || self.lost.is_some() {
            return;
        }
        let ui = UiState {
            focus: self.focused(),
            grid: self.grid,
            sidebar: self.sidebar,
        };
        let view = (self.shown.clone(), ui);
        if self.reported.as_ref() != Some(&view) {
            let panes = view.0.clone();
            self.outgoing.push(ClientMsg::View { panes, ui });
            self.reported = Some(view);
        }
    }

    /// The window of this client has got or lost the focus: what a pane finishes meanwhile is marked.
    pub fn looking(&mut self, looking: bool) {
        if self.looking != looking {
            self.looking = looking;
            self.tell_looking();
        }
    }

    fn tell_looking(&mut self) {
        if self.lost.is_none() && self.remote.minor >= REPORT_MINOR {
            self.outgoing.push(ClientMsg::Looking(self.looking));
        }
    }

    /// Whether `kind`'s program was found on `PATH`.
    pub fn available(&self, kind: Kind) -> bool {
        Kind::ALL
            .iter()
            .position(|&k| k == kind)
            .is_some_and(|i| self.available[i])
    }

    /// The agents of the user's own, each with whether its program was found.
    pub fn agents(&self) -> &[(CommandLine, bool)] {
        &self.agents
    }

    /// Offers these agents beside the built-in ones. One whose program is named from the pane's folder counts as
    /// found: the folder is chosen later, and a start that fails says so.
    pub fn set_agents(&mut self, agents: Vec<CommandLine>) {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let found = |agent: &CommandLine| {
            agent.argv.first().is_some_and(|program| {
                let in_the_folder = program.contains(std::path::is_separator) && Path::new(program).is_relative();
                in_the_folder || platform::on_path(program, &path)
            })
        };
        self.agents = agents
            .into_iter()
            .map(|a| (found(&a), a))
            .map(|(f, a)| (a, f))
            .collect();
    }

    /// The agent of the user's own that the digit `key` of the new pane dialog stands for.
    fn own_agent(&self, key: char) -> Option<(CommandLine, bool)> {
        let place = usize::try_from(key.to_digit(10)?).ok()?.checked_sub(1)?;
        self.agents.get(place).cloned()
    }

    pub fn flash(&mut self, text: impl Into<String>) {
        self.flash = Some((text.into(), Instant::now()));
    }

    fn flash_alert(&mut self, entry: &LogEntry) {
        self.flash(format!("{}: {}", entry.title, entry.body));
    }

    pub fn current_flash(&self) -> Option<&str> {
        self.flash
            .as_ref()
            .filter(|(_, at)| at.elapsed() < FLASH_FOR)
            .map(|(t, _)| t.as_str())
    }

    /// How long [`Deck::current_flash`] still has something, when it does.
    pub fn flash_left(&self) -> Option<Duration> {
        let (_, at) = self.flash.as_ref()?;
        FLASH_FOR.checked_sub(at.elapsed())
    }

    /// Has `opening` done at once, or after the layout that waits to be confirmed.
    pub fn open_when_loaded(&mut self, opening: Opening) {
        self.after_load.push(opening);
    }

    /// Whether a layout waits for the user to say that its commands may run.
    pub fn asks_to_run(&self) -> bool {
        matches!(self.mode, Mode::Confirm { .. })
    }

    /// Opens the panes that were asked for beside a layout, now that it is loaded or is not going to be.
    /// With `focus` the first of them gets it.
    fn open_after_load(&mut self, mut focus: bool) {
        for opening in std::mem::take(&mut self.after_load) {
            match self.open(opening, focus) {
                Ok(()) => focus = false,
                Err(e) => self.flash(format!("{e:#}")),
            }
        }
    }

    /// Has `opening` done, in a pane that is focused when it is there, with `focus`.
    pub fn open(&mut self, opening: Opening, focus: bool) -> Result<()> {
        let Opening { kind, runs, cwd, name } = opening;
        match runs {
            Some(runs) => self.open_command(runs, &cwd, name, focus),
            None => self.open_pane(kind, &cwd, name, focus),
        }
    }

    /// The folder `cwd` as the daemon is sent it. A relative one is taken from the folder the deck was started in.
    fn folder_to_send(&self, cwd: &Path) -> Result<String> {
        let joined = self.launch_cwd.join(cwd);
        let cwd = std::path::absolute(&joined).unwrap_or(joined);
        let Some(cwd) = cwd.to_str() else {
            let shown = plain(&cwd.to_string_lossy(), usize::MAX);
            bail!("{shown} cannot be sent to the daemon: its name is not UTF-8");
        };
        Ok(cwd.into())
    }

    /// Has `runs` started in `cwd`, as `open_pane` does with a kind.
    pub fn open_command(&mut self, runs: CommandLine, cwd: &Path, name: Option<String>, focus: bool) -> Result<()> {
        self.runs_commands()?;
        runs.check()?;
        let req = Request::NewCommand {
            cwd: self.folder_to_send(cwd)?,
            argv: runs.argv,
            agent: runs.agent,
            name,
            env: self.env.clone(),
            size: self.pane_size,
        };
        self.ask(Asked::NewPane { focus, marked: false }, req);
        Ok(())
    }

    /// That the daemon can start a command of its own.
    fn runs_commands(&self) -> Result<()> {
        if self.remote.minor < COMMAND_MINOR {
            bail!("the running daemon is too old to run commands: end it with stalldeck kill-server");
        }
        Ok(())
    }

    /// Has `kind` started in `cwd`, in a pane called `name` which, with `focus`, is focused when it is there.
    /// A relative `cwd` is taken from the folder the deck was started in and sent absolute: the daemon has
    /// another one, and a saved layout opens the same folders wherever it is restored from.
    pub fn open_pane(&mut self, kind: Kind, cwd: &Path, name: Option<String>, focus: bool) -> Result<()> {
        let req = Request::NewPane {
            kind: kind.into(),
            cwd: self.folder_to_send(cwd)?,
            name,
            args: Vec::new(),
            env: self.env.clone(),
            size: self.pane_size,
        };
        self.ask(Asked::NewPane { focus, marked: false }, req);
        Ok(())
    }

    /// Has the panes of the layout `name` opened, and takes on its view.
    pub fn load_layout(&mut self, name: &str, resume: bool) {
        let req = Request::LoadLayout {
            name: name.into(),
            resume,
            env: self.env.clone(),
            size: self.pane_size,
        };
        let name = name.into();
        self.ask(Asked::Load { name, resume }, req);
    }

    /// The keys of the question whether the commands of a layout may run: ↑↓ and the pages move through them,
    /// `y` says yes once the last line has been seen, and any other key says no.
    fn on_confirm_key(&mut self, key: KeyEvent) {
        let yes = is_yes(&key);
        let Mode::Confirm {
            name,
            resume,
            commands,
            first,
            read,
            ..
        } = &mut self.mode
        else {
            return;
        };
        match key.code {
            // The drawing keeps it from going past the last line, and past what has not been seen.
            KeyCode::Down => *first = first.saturating_add(1),
            KeyCode::Up => *first = first.saturating_sub(1),
            KeyCode::PageDown => *first = first.saturating_add(CONFIRM_PAGE),
            KeyCode::PageUp => *first = first.saturating_sub(CONFIRM_PAGE),
            _ if yes && !*read => {}
            _ if yes => {
                let req = Request::LoadConfirmed {
                    name: name.clone(),
                    resume: *resume,
                    env: self.env.clone(),
                    size: self.pane_size,
                    commands: std::mem::take(commands),
                };
                let asked = Asked::Load {
                    name: std::mem::take(name),
                    resume: *resume,
                };
                self.mode = Mode::Normal;
                self.ask(asked, req);
            }
            _ => {
                self.mode = Mode::Normal;
                self.flash("the layout was not opened");
                self.open_after_load(true);
            }
        }
    }

    pub fn close_focused(&mut self) {
        if let Some(pane) = self.focused() {
            self.ask(Asked::Panes, Request::Close { pane });
        }
    }

    /// `r` and `R`: restarts the focused pane once its program has exited. A pane that still
    /// runs is left alone: closing it is `x`, never a side effect.
    fn restart_focused(&mut self, resume: bool) {
        let Some(pane) = self.focused_pane() else {
            self.flash("no pane to restart");
            return;
        };
        if !pane.exited {
            let running = "still running";
            self.flash(match self.key_for(Act::Close) {
                Some(key) => format!("{running} · {key} closes it"),
                None => running.into(),
            });
            return;
        }
        let req = Request::Restart {
            pane: pane.id,
            resume,
            env: self.env.clone(),
        };
        // What is typed meanwhile is for the pane that takes this one's place, wherever the focus is then.
        let marked = self.is_marked(pane.id);
        self.ask(Asked::NewPane { focus: true, marked }, req);
    }

    pub fn focused_pane(&self) -> Option<&PaneState> {
        self.remote.panes.get(self.focus).map(|p| &p.state)
    }

    /// The id of the focused pane.
    fn focused(&self) -> Option<PaneId> {
        self.focused_pane().map(|p| p.id)
    }

    /// Focuses pane `id`, when it is still open. Returns whether it is.
    fn focus_pane(&mut self, id: PaneId) -> bool {
        let place = self.remote.panes.iter().position(|p| p.state.id == id);
        self.focus = place.unwrap_or(self.focus);
        place.is_some()
    }

    /// Focuses pane `id` now, or when a list has it: an answer that names it can come before that.
    fn focus_when_there(&mut self, id: PaneId) {
        self.awaited = (!self.focus_pane(id)).then_some(id);
    }

    pub fn focus_index(&mut self, i: usize) {
        if i < self.remote.panes.len() {
            self.focus = i;
        }
    }

    /// Goes `step` places on in the list, past the panes that are not shown while only the marked ones are.
    pub fn focus_next(&mut self, step: isize) {
        let shown = self.visible();
        let n = shown.len() as isize;
        let at = shown.iter().position(|&i| i == self.focus).unwrap_or(0) as isize;
        if n > 0 {
            self.focus = shown[(at + step).rem_euclid(n) as usize];
        }
    }

    /// Has the daemon move the focused pane up or down the list. The focus goes with it.
    fn move_focused(&mut self, up: bool) {
        let Some(pane) = self.focused() else { return };
        if self.remote.minor < MOVE_MINOR {
            let why = "the running daemon is too old to move panes";
            self.flash(format!("{why} · stalldeck kill-server ends it and its panes"));
            return;
        }
        self.ask(Asked::Panes, Request::Move { pane, up });
    }

    pub fn is_marked(&self, pane: PaneId) -> bool {
        self.marked.contains(&pane)
    }

    /// Whether the marked panes are shown and no others.
    pub fn filtering(&self) -> bool {
        let focused = self.focused_pane().is_some_and(|p| self.is_marked(p.id));
        self.only_marked && focused
    }

    /// The places in the list of the panes that there are to see.
    pub fn visible(&self) -> Vec<usize> {
        let all = self.filtering();
        let panes = self.remote.panes.iter().enumerate();
        panes
            .filter(|(_, p)| !all || self.is_marked(p.state.id))
            .map(|(i, _)| i)
            .collect()
    }

    fn forget_gone_marks(&mut self) {
        let panes = &self.remote.panes;
        self.marked.retain(|&pane| panes.iter().any(|p| p.state.id == pane));
        self.only_marked &= !self.marked.is_empty();
    }

    fn toggle_mark(&mut self) {
        let Some(pane) = self.focused_pane().map(|p| p.id) else {
            self.flash("no pane to mark");
            return;
        };
        if !self.marked.remove(&pane) {
            self.marked.insert(pane);
        }
        self.only_marked &= !self.marked.is_empty();
    }

    fn toggle_only_marked(&mut self) {
        if self.only_marked && self.filtering() {
            self.only_marked = false;
            return;
        }
        let first = self.remote.panes.iter().position(|p| self.is_marked(p.state.id));
        let Some(first) = first else {
            let how = self.key_for(Act::Mark);
            let how = how.map_or(String::new(), |key| format!(" · {key} marks one"));
            self.flash(format!("no pane is marked{how}"));
            return;
        };
        (self.only_marked, self.grid, self.zoom) = (true, true, false);
        if !self.filtering() {
            self.focus = first;
        }
    }

    /// The next way of placing the panes of the grid; from one pane, the grid as it was.
    fn next_preset(&mut self) {
        if self.grid && !self.zoom {
            self.preset = self.preset.next();
        }
        (self.grid, self.zoom) = (true, false);
        self.flash(format!("layout: {}", self.preset.name()));
    }

    /// Has the daemon save the layout as `name`.
    fn save_layout(&mut self, name: &str) {
        if self.remote.layouts_dir.is_none() {
            self.flash(format!("no place to save layouts: {}", platform::config_dir_missing()));
            return;
        }
        // The view that is saved is the one the daemon was last told.
        self.report_view();
        let replaces = self
            .remote
            .layouts_dir
            .as_deref()
            .is_some_and(|dir| layout::exists(dir, name));
        let req = Request::SaveLayout { name: name.into() };
        let name = name.into();
        self.ask(Asked::Save { name, replaces }, req);
    }

    /// The directories the new pane dialog offers.
    pub fn recent_dirs(&self) -> Vec<PathBuf> {
        hub::existing_dirs(self.remote.recent_dirs())
    }

    /// The place and the state of the pane that the rename dialog is about. `None` when it is closed by now.
    pub fn renamed(&self) -> Option<(usize, &PaneState)> {
        let id = self.renaming.or(self.focused())?;
        let mut panes = self.remote.panes.iter().map(|p| &p.state).enumerate();
        panes.find(|(_, p)| p.id == id)
    }

    /// Focuses the next pane that waits: the one that has needed you longest first, then
    /// the rate-limited ones, round again from the top.
    pub fn focus_waiting(&mut self) {
        match next_waiting(&self.remote.waiting(), self.focus) {
            Some(i) => self.focus_index(i),
            None => self.flash("nobody is waiting"),
        }
    }

    /// What a key does once the daemon is gone.
    pub fn on_key_when_lost(key: KeyEvent) -> Action {
        match key.code {
            _ if key.modifiers.contains(KeyModifiers::CONTROL) => Action::None,
            KeyCode::Char('r') => Action::Reconnect,
            KeyCode::Char('q') => Action::Detach,
            _ => Action::None,
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        if self.lost.is_some() {
            return Self::on_key_when_lost(key);
        }
        if self.answer_copy(&key) {
            return Action::None;
        }
        self.unhighlight();
        if self.holds_input() {
            return self.hold(Typed::Key(key));
        }
        // A chord acts where the prefix would, and while scrolling: not where a dialog takes the keys. After
        // the prefix it is for the program, as the prefix twice is.
        if let Some(act) = self.keys.chord(&key) {
            match self.mode {
                Mode::Normal => return self.on_chord(act),
                Mode::Prefix => {
                    self.mode = Mode::Normal;
                    self.send_key(key);
                    return Action::None;
                }
                Mode::Scroll => {
                    // Back to the live screen first, as `Esc` does.
                    self.on_scroll_key(KeyCode::Esc.into());
                    return self.on_chord(act);
                }
                Mode::Found { .. } | Mode::Copy { .. } => {
                    self.leave_marks();
                    return self.on_chord(act);
                }
                _ => {}
            }
        }
        match self.mode.clone() {
            Mode::Normal => {
                if key.code == KeyCode::Char('r') && key.modifiers.is_empty() && self.last_panes() > 0 {
                    self.load_layout(layout::LAST, true);
                } else if self.prefix.matches(&key) {
                    self.mode = Mode::Prefix;
                } else {
                    self.send_key(key);
                }
                Action::None
            }
            Mode::Prefix => {
                self.mode = Mode::Normal;
                self.on_command(key)
            }
            Mode::Scroll => {
                self.on_scroll_key(key);
                Action::None
            }
            Mode::NewKind => {
                self.mode = Mode::Normal;
                if key.code == KeyCode::Char(COMMAND_KEY) {
                    match self.runs_commands() {
                        Ok(()) => self.mode = Mode::NewCommand { input: String::new() },
                        Err(e) => self.flash(format!("{e:#}")),
                    }
                } else if let KeyCode::Char(c) = key.code
                    && let Some((agent, found)) = self.own_agent(c)
                {
                    if !found {
                        self.flash(format!("{} is not on PATH", agent.label()));
                    } else if let Err(e) = self.runs_commands() {
                        self.flash(format!("{e:#}"));
                    } else {
                        self.ask_folder(Kind::Command, Some(agent));
                    }
                } else if let KeyCode::Char(c) = key.code
                    && let Some(kind) = Kind::parse(&c.to_string())
                {
                    if !self.available(kind) {
                        self.flash(format!("{} is not on PATH", kind.label()));
                        return Action::None;
                    }
                    self.ask_folder(kind, None);
                }
                Action::None
            }
            Mode::NewCommand { mut input } => {
                match key.code {
                    KeyCode::Esc => self.mode = Mode::Normal,
                    KeyCode::Enter => match command::split(&input) {
                        Ok(argv) => {
                            let runs = CommandLine { argv, agent: None };
                            match runs.check() {
                                Ok(()) => self.ask_folder(Kind::Command, Some(runs)),
                                // The dialog stays open, so the line can be fixed.
                                Err(e) => self.flash(format!("{e:#}")),
                            }
                        }
                        Err(e) => self.flash(format!("{e:#}")),
                    },
                    KeyCode::Backspace => {
                        input.pop();
                        self.mode = Mode::NewCommand { input };
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        self.mode = Mode::NewCommand { input: String::new() };
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) && !c.is_control() => {
                        input.push(c);
                        self.mode = Mode::NewCommand { input };
                    }
                    _ => {}
                }
                Action::None
            }
            Mode::Confirm { .. } => {
                self.on_confirm_key(key);
                Action::None
            }
            Mode::NewDir { .. } => {
                self.on_new_dir_key(key);
                Action::None
            }
            Mode::SaveLayout { mut input } => {
                match key.code {
                    KeyCode::Esc => self.mode = Mode::Normal,
                    KeyCode::Enter => {
                        let name = input.trim();
                        if !layout::valid_name(name) {
                            // The dialog stays open, so the name can be fixed.
                            self.flash("use letters, digits, . _ -");
                            return Action::None;
                        }
                        if layout::is_kept(name) {
                            self.flash(layout::KEPT_BY_DAEMON);
                            return Action::None;
                        }
                        self.mode = Mode::Normal;
                        self.save_layout(name);
                    }
                    KeyCode::Backspace => {
                        input.pop();
                        self.mode = Mode::SaveLayout { input };
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        self.mode = Mode::SaveLayout { input: String::new() };
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) && !c.is_control() => {
                        input.push(c);
                        self.mode = Mode::SaveLayout { input };
                    }
                    _ => {}
                }
                Action::None
            }
            Mode::Rename { mut input } => {
                match key.code {
                    KeyCode::Esc => self.mode = Mode::Normal,
                    KeyCode::Enter => {
                        self.mode = Mode::Normal;
                        if let Some(pane) = self.renaming.take().or(self.focused()) {
                            let name = Some(input);
                            self.ask(Asked::Rename, Request::Rename { pane, name });
                        }
                    }
                    KeyCode::Backspace => {
                        input.pop();
                        self.mode = Mode::Rename { input };
                    }
                    KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                        self.mode = Mode::Rename { input: String::new() };
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) && !c.is_control() => {
                        input.push(c);
                        self.mode = Mode::Rename { input };
                    }
                    _ => {}
                }
                Action::None
            }
            Mode::Log { sel } => {
                self.on_log_key(key, sel);
                Action::None
            }
            Mode::Leftovers { .. } => {
                self.on_leftovers_key(key);
                Action::None
            }
            Mode::Help | Mode::Costs | Mode::Inspect => {
                self.mode = Mode::Normal;
                Action::None
            }
            Mode::Search { pane, input, from_copy } => {
                self.on_search_key(key, pane, input, from_copy);
                Action::None
            }
            Mode::Copy {
                pane,
                selecting,
                pattern,
                found,
            } => {
                self.on_copy_key(key, pane, selecting, pattern, found);
                Action::None
            }
            Mode::Found { pane, pattern, .. } => {
                self.on_found_key(key, pane, pattern);
                Action::None
            }
            Mode::Close { pane, seen } => {
                // The chord again keeps asking: a key that is held down cannot be told from one pressed twice.
                if !self.closes(&key) {
                    self.mode = Mode::Normal;
                    if seen && is_yes(&key) {
                        self.ask(Asked::Panes, Request::Close { pane });
                    }
                }
                Action::None
            }
        }
    }

    /// Opens the dialog that asks in which folder the new pane starts, that of the focused pane to begin with.
    fn ask_folder(&mut self, kind: Kind, runs: Option<CommandLine>) {
        let dir = self
            .focused_pane()
            .map(|p| p.cwd.clone())
            .unwrap_or_else(|| self.launch_cwd.clone());
        self.mode = Mode::NewDir {
            kind,
            runs,
            input: dir.display().to_string(),
            cands: Vec::new(),
            sel: None,
            recent: false,
        };
    }

    /// The dialog of the programs left running: `y` ends those on the screen, once, and any other key
    /// closes it.
    fn on_leftovers_key(&mut self, key: KeyEvent) {
        let yes = is_yes(&key);
        match &mut self.mode {
            Mode::Leftovers {
                left,
                listed,
                ending: ending @ Ending::Offered,
            } if yes => {
                let pids: Vec<u32> = left.iter().take(*listed).map(|l| l.pid).collect();
                // Nothing is ended that has not been on the screen.
                if !pids.is_empty() {
                    *ending = Ending::Sent;
                    self.ask(Asked::EndLeftovers, Request::EndLeftovers { pids });
                }
            }
            Mode::Leftovers {
                ending: Ending::Sent, ..
            } if yes => {}
            _ => self.mode = Mode::Normal,
        }
    }

    /// The new pane dialog: typing edits the directory, Tab completes it (then cycles through
    /// the folders that match), ↑↓ go through the recent directories, Ctrl-U clears and
    /// Ctrl-W drops the last segment, Enter starts the pane.
    fn on_new_dir_key(&mut self, key: KeyEvent) {
        let Mode::NewDir {
            kind,
            runs,
            mut input,
            mut cands,
            mut sel,
            mut recent,
        } = self.mode.clone()
        else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        // Any edit makes what Tab or ↑↓ offered stale.
        let mut edited = true;
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Normal;
                return;
            }
            KeyCode::Enter => {
                self.mode = Mode::Normal;
                let cwd = expand_home(input.trim());
                let opening = Opening {
                    kind,
                    runs,
                    cwd,
                    name: None,
                };
                if let Err(e) = self.open(opening, true) {
                    self.flash(format!("{e:#}"));
                }
                return;
            }
            KeyCode::Tab if !cands.is_empty() && !recent => {
                let next = sel.map_or(0, |s| (s + 1) % cands.len());
                let parent = input.rfind('/').map_or("", |i| &input[..=i]).to_string();
                input = parent + &cands[next];
                sel = Some(next);
                edited = false;
            }
            KeyCode::Tab => {
                let (new, found) = complete(&input);
                if new == input && found.is_empty() {
                    self.flash("no folder matches");
                }
                (input, cands, sel, recent) = (new, found, None, false);
                edited = false;
            }
            KeyCode::Up | KeyCode::Down => {
                if !recent {
                    cands = self.recent_dirs().iter().map(|d| d.display().to_string()).collect();
                    (sel, recent) = (None, true);
                }
                if !cands.is_empty() {
                    let last = cands.len() - 1;
                    // The list is drawn newest first from the top: ↓ goes down it, back in time.
                    let s = match (key.code == KeyCode::Down, sel) {
                        (_, None) => 0,
                        (true, Some(s)) => (s + 1).min(last),
                        (false, Some(s)) => s.saturating_sub(1),
                    };
                    input = cands[s].clone();
                    sel = Some(s);
                }
                edited = false;
            }
            // Before the plain characters, which would take these as `u` and `w`.
            KeyCode::Char('u') if ctrl => input.clear(),
            KeyCode::Char('w') if ctrl => input = drop_segment(&input),
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char(c) if !ctrl => input.push(c),
            _ => edited = false,
        }
        if edited {
            (cands, sel, recent) = (Vec::new(), None, false);
        }
        self.mode = Mode::NewDir {
            kind,
            runs,
            input,
            cands,
            sel,
            recent,
        };
    }

    /// The log dialog: move with ↑↓ (or k j), Enter goes to the pane of the entry if it is
    /// still open, Esc or q closes.
    fn on_log_key(&mut self, key: KeyEvent, sel: usize) {
        let last = self.remote.log.len().saturating_sub(1);
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.mode = Mode::Log {
                    sel: sel.saturating_sub(1),
                }
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.mode = Mode::Log {
                    sel: (sel + 1).min(last),
                }
            }
            KeyCode::Enter => {
                if let Some(pane) = self.remote.log_entry(sel).map(|e| e.pane)
                    && !pane.is_some_and(|id| self.focus_pane(id))
                {
                    self.flash("that pane is closed");
                }
                self.mode = Mode::Normal;
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('!') => self.mode = Mode::Normal,
            _ => {}
        }
    }

    /// Whether `key` is the chord that closes a pane.
    fn closes(&self, key: &KeyEvent) -> bool {
        self.keys.chord(key) == Some(Act::Close)
    }

    /// Whether the keymap has something on `key` where the deck is now, which a window is then not to keep.
    pub fn takes(&self, key: &KeyEvent) -> bool {
        let after_prefix = self.mode == Mode::Prefix && self.keys.commands.chord_of(key).is_some();
        after_prefix || self.keys.chords.chord_of(key).is_some()
    }

    /// What names the keys of `act`: its chord, else the prefix and its key. None when it has neither.
    pub fn key_for(&self, act: Act) -> Option<String> {
        let after_prefix = || Some(format!("{} {}", self.prefix.label(), self.keys.commands.label(act)?));
        self.keys.chords.label(act).map(String::from).or_else(after_prefix)
    }

    /// A click on `+ New agent`, which does what its chord does.
    pub fn click_new_agent(&mut self) {
        // While something is on its way what is typed waits for it, and a click is not typed again.
        if self.lost.is_some() || self.holds_input() {
            return;
        }
        self.drop_copy();
        self.unhighlight();
        match self.mode {
            // Back to the live screen first, as `Esc` does.
            Mode::Scroll => {
                self.on_scroll_key(KeyCode::Esc.into());
            }
            Mode::Found { .. } | Mode::Copy { .. } => self.leave_marks(),
            Mode::Normal => {}
            _ => return,
        }
        self.mode = Mode::NewKind;
    }

    fn on_chord(&mut self, act: Act) -> Action {
        // One pane or all: from a pane zoomed out of the grid, this chord is for all of them again.
        if act == Act::Grid && self.zoom {
            self.zoom = false;
            return Action::None;
        }
        // One chord is too easily pressed, or read from an `Esc` and the key after it, to end a program.
        if act == Act::Close
            && let Some(pane) = self.focused_pane().filter(|p| !p.exited)
        {
            self.mode = Mode::Close {
                pane: pane.id,
                seen: false,
            };
            return Action::None;
        }
        self.run(act)
    }

    fn on_command(&mut self, key: KeyEvent) -> Action {
        if self.prefix.matches(&key) {
            // Prefix twice sends the key itself to the program.
            self.send_key(self.prefix.key());
            return Action::None;
        }
        match self.keys.command(&key) {
            Some(act) => self.run(act),
            None => Action::None,
        }
    }

    fn run(&mut self, act: Act) -> Action {
        match act {
            Act::New => self.mode = Mode::NewKind,
            Act::Pane(place) => self.focus_index(usize::from(place) - 1),
            Act::Next => self.focus_next(1),
            Act::Previous => self.focus_next(-1),
            Act::MoveUp => self.move_focused(true),
            Act::MoveDown => self.move_focused(false),
            Act::Close => self.close_focused(),
            Act::Restart => self.restart_focused(false),
            Act::Resume => self.restart_focused(true),
            Act::Rename => {
                if let Some(pane) = self.focused_pane() {
                    let (id, input) = (pane.id, pane.name.clone().unwrap_or_default());
                    self.renaming = Some(id);
                    self.mode = Mode::Rename { input };
                }
            }
            Act::Costs => self.mode = Mode::Costs,
            Act::Save => self.mode = Mode::SaveLayout { input: String::new() },
            Act::Log => self.open_log(),
            Act::Inspect => {
                if self.remote.panes.is_empty() {
                    self.flash("no pane to inspect");
                } else {
                    self.mode = Mode::Inspect;
                }
            }
            Act::Waiting => self.focus_waiting(),
            Act::Grid => {
                self.grid = !self.grid;
                self.zoom = false;
            }
            Act::Zoom => {
                if self.grid {
                    self.zoom = !self.zoom;
                } else {
                    let grid = self.keys.commands.label(Act::Grid);
                    let how = grid.map_or(String::new(), |key| format!(" ({key})"));
                    self.flash(format!("zoom works in grid{how}"));
                }
            }
            Act::Sidebar => self.sidebar = !self.sidebar,
            Act::Layout => self.next_preset(),
            Act::Mark => self.toggle_mark(),
            Act::Marked => self.toggle_only_marked(),
            Act::Scroll => {
                if !self.remote.panes.is_empty() {
                    self.mode = Mode::Scroll;
                }
            }
            Act::Search => self.open_search(),
            Act::Copy => self.open_copy(),
            Act::Help => self.mode = Mode::Help,
            Act::Leftovers => self.ask(Asked::Leftovers, Request::Leftovers),
            Act::Detach => return Action::Detach,
        }
        Action::None
    }

    /// The keys of the scroll mode ask for steps. The daemon has the place, and stops at the oldest row.
    fn on_scroll_key(&mut self, key: KeyEvent) {
        let Some(pane) = self.remote.panes.get(self.focus) else {
            self.mode = Mode::Normal;
            return;
        };
        let rows = pane.picture.as_ref().map_or(pane.state.size.0, |p| p.frame.rows);
        // What is seen of them, when another client has made the pane higher than it is here.
        let here = self.shown.iter().find(|(id, ..)| *id == pane.state.id);
        let seen = here.map_or(rows, |&(_, here, _)| rows.min(here));
        let page = i32::from(seen.saturating_sub(1).max(1));
        let by = match key.code {
            KeyCode::Char('/') => return self.open_search(),
            KeyCode::Char('v') => return self.open_copy(),
            KeyCode::Up | KeyCode::Char('k') => 1,
            KeyCode::Down | KeyCode::Char('j') => -1,
            KeyCode::PageUp => page,
            KeyCode::PageDown => -page,
            KeyCode::Home | KeyCode::Char('g') => i32::MAX,
            KeyCode::End | KeyCode::Char('G') => i32::MIN,
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                self.mode = Mode::Normal;
                i32::MIN
            }
            _ => return,
        };
        let pane = pane.state.id;
        self.outgoing.push(ClientMsg::Scroll { pane, by });
    }

    /// The focused pane, when the daemon can keep marks in it: one from before protocol 2.4 cannot, and then
    /// the footer says so.
    fn markable(&mut self) -> Option<PaneId> {
        let pane = self.focused()?;
        if self.remote.minor < MARK_MINOR {
            let why = "the running daemon is too old to search or copy";
            self.flash(format!("{why} · stalldeck kill-server ends it and its panes"));
            return None;
        }
        Some(pane)
    }

    /// Whether what the mouse selects is selected by the daemon, which an older one cannot.
    pub fn selects(&self) -> bool {
        self.remote.minor >= MARK_MINOR
    }

    /// Opens the search line for the focused pane.
    fn open_search(&mut self) {
        let Some(pane) = self.markable() else { return };
        self.mode = Mode::Search {
            pane,
            input: String::new(),
            from_copy: None,
        };
    }

    /// Puts a cursor in the text of the focused pane, to select and copy with the keys.
    fn open_copy(&mut self) {
        let Some(pane) = self.markable() else { return };
        self.unhighlight();
        self.mark(pane, MarkOp::Cursor);
        self.mode = Mode::Copy {
            pane,
            selecting: None,
            pattern: None,
            found: None,
        };
    }

    fn mark(&mut self, pane: PaneId, op: MarkOp) {
        self.outgoing.push(ClientMsg::Mark { pane, op });
    }

    fn on_search_key(&mut self, key: KeyEvent, pane: PaneId, mut input: String, from_copy: Option<Selecting>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Enter if key.code == KeyCode::Esc || input.is_empty() => {
                match from_copy {
                    Some(selecting) => {
                        self.mode = Mode::Copy {
                            pane,
                            selecting,
                            pattern: None,
                            found: None,
                        };
                    }
                    None => self.leave_marks(),
                }
                return;
            }
            KeyCode::Enter => {
                self.find(pane, &input, true);
                self.mode = match from_copy {
                    Some(selecting) => Mode::Copy {
                        pane,
                        selecting,
                        pattern: Some(input),
                        found: None,
                    },
                    None => Mode::Found {
                        pane,
                        pattern: input,
                        found: None,
                    },
                };
                return;
            }
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char('u') if ctrl => input.clear(),
            KeyCode::Char(c) if !ctrl && !c.is_control() && input.chars().count() < SEARCH_CHARS => input.push(c),
            _ => {}
        }
        self.mode = Mode::Search { pane, input, from_copy };
    }

    /// At a match: `n` or ↑ goes to the older one, `N` or ↓ to the newer, `/` searches anew, `v` selects from
    /// there, and `Esc`, `q` or `Enter` goes back to the live screen. No key reaches the program.
    fn on_found_key(&mut self, key: KeyEvent, pane: PaneId, pattern: String) {
        match key.code {
            KeyCode::Char('n') | KeyCode::Up => self.find(pane, &pattern, true),
            KeyCode::Char('N') | KeyCode::Down => self.find(pane, &pattern, false),
            KeyCode::Char('/') => {
                self.mode = Mode::Search {
                    pane,
                    input: String::new(),
                    from_copy: None,
                };
            }
            KeyCode::Char('v') => {
                self.open_copy();
                if let Mode::Copy { pattern: kept, .. } = &mut self.mode {
                    *kept = Some(pattern);
                }
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => self.leave_marks(),
            _ => {}
        }
    }

    /// Copy mode: the arrows or `hjkl` and their kin move the cursor, `v` and `V` select, `y` copies. No key
    /// reaches the program.
    fn on_copy_key(
        &mut self,
        key: KeyEvent,
        pane: PaneId,
        mut selecting: Selecting,
        pattern: Option<String>,
        found: Option<(u32, u32)>,
    ) {
        // The prefix, say, is not the `b` it has on it.
        if key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) {
            return;
        }
        let motion = match key.code {
            KeyCode::Left | KeyCode::Char('h') => Some(Motion::Left),
            KeyCode::Right | KeyCode::Char('l') => Some(Motion::Right),
            KeyCode::Up | KeyCode::Char('k') => Some(Motion::Up),
            KeyCode::Down | KeyCode::Char('j') => Some(Motion::Down),
            KeyCode::PageUp => Some(Motion::PageUp),
            KeyCode::PageDown => Some(Motion::PageDown),
            KeyCode::Char('g') => Some(Motion::Top),
            KeyCode::Char('G') => Some(Motion::Bottom),
            KeyCode::Home | KeyCode::Char('0') => Some(Motion::LineStart),
            KeyCode::End | KeyCode::Char('$') => Some(Motion::LineEnd),
            KeyCode::Char('w') => Some(Motion::WordNext),
            KeyCode::Char('b') => Some(Motion::WordBack),
            _ => None,
        };
        if let Some(motion) = motion {
            return self.mark(pane, MarkOp::Move(motion));
        }
        match key.code {
            KeyCode::Char(c @ ('v' | 'V' | ' ')) => {
                let lines = c == 'V';
                selecting = (selecting != Some(lines)).then_some(lines);
                self.mark(pane, MarkOp::Select { lines });
            }
            KeyCode::Char('y') | KeyCode::Enter => {
                self.ask_copy(pane, false);
                return self.leave_marks();
            }
            KeyCode::Esc if selecting.is_some() => {
                selecting = None;
                self.mark(pane, MarkOp::Unselect);
            }
            KeyCode::Esc | KeyCode::Char('q') => return self.leave_marks(),
            KeyCode::Char('/') => {
                self.mode = Mode::Search {
                    pane,
                    input: String::new(),
                    from_copy: Some(selecting),
                };
                return;
            }
            KeyCode::Char(c @ ('n' | 'N')) => {
                if let Some(pattern) = &pattern {
                    self.find(pane, pattern, c == 'n');
                }
            }
            _ => {}
        }
        self.mode = Mode::Copy {
            pane,
            selecting,
            pattern,
            found,
        };
    }

    /// The daemon has dropped the marks in `pane`, whose screen is another one. A mode that is about them keeps
    /// the keys, which would else reach the program, and begins them anew, with nothing selected.
    fn marks_dropped(&mut self, pane: PaneId) {
        let dragged = self.grip.take_if(|grip| grip.pane == pane && grip.started).is_some();
        let anew = match &mut self.mode {
            Mode::Copy {
                pane: of,
                selecting,
                found,
                ..
            } if *of == pane => {
                (*selecting, *found) = (None, None);
                Some(MarkOp::Cursor)
            }
            Mode::Search {
                pane: of,
                from_copy: Some(selecting),
                ..
            } if *of == pane => {
                *selecting = None;
                Some(MarkOp::Cursor)
            }
            Mode::Found {
                pane: of,
                pattern,
                found,
            } if *of == pane => {
                *found = None;
                Some(MarkOp::Find {
                    pattern: pattern.clone(),
                    older: true,
                })
            }
            _ if dragged => None,
            _ => return,
        };
        // What was asked for between the two, which may have begun marks of its own, goes as well.
        self.mark(pane, MarkOp::Clear);
        if let Some(op) = anew {
            self.mark(pane, op);
        }
        self.flash("the pane's screen changed: what was marked is gone");
    }

    fn find(&mut self, pane: PaneId, pattern: &str, older: bool) {
        let pattern = pattern.into();
        self.mark(pane, MarkOp::Find { pattern, older });
    }

    fn ask_copy(&mut self, pane: PaneId, by_mouse: bool) {
        self.copy_asked.push_back((pane, by_mouse));
        self.mark(pane, MarkOp::Copy);
    }

    /// The text of a selection has come: it goes to the clipboard, if it was asked for.
    fn copy_came(&mut self, pane: PaneId, text: String, cut: bool) {
        let asked = self.copy_asked.iter().position(|&(of, _)| of == pane);
        let Some((_, by_mouse)) = asked.and_then(|at| self.copy_asked.remove(at)) else {
            return;
        };
        if text.is_empty() {
            self.flash("nothing to copy");
            return;
        }
        let many = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
        let size = match text.lines().count() {
            1 => many(text.chars().count(), "character"),
            lines => many(lines, "line"),
        };
        let cut = match cut {
            false => "",
            // The daemon cuts at a whole character, which can be some bytes short.
            true if text.len() > PICK_MAX - 4 => " · cut at 1 MiB",
            true => " · the oldest lines are gone",
        };
        self.flash(format!("copied {size}{cut}"));
        self.copied = Some(Copied { text, by_mouse });
    }

    /// The left button went down at the cell `(row, col)` of the screen of the pane at `index`. A second and a
    /// third click there take a word and a line at once; otherwise a drag from here selects.
    pub fn press(&mut self, index: usize, (row, col): (u16, u16)) {
        self.unhighlight();
        self.grip = None;
        let open = matches!(
            self.mode,
            Mode::Normal | Mode::Scroll | Mode::Found { .. } | Mode::Copy { .. }
        );
        let Some(pane) = self.remote.panes.get(index).map(|p| p.state.id) else {
            return;
        };
        if self.lost.is_some() || !self.selects() || !open {
            return;
        }
        let now = Instant::now();
        let (count, last) = self.clicks;
        let again = last.is_some_and(|(when, p, r, c)| (p, r, c) == (pane, row, col) && now - when < DOUBLE_CLICK);
        let count = if again { count % 3 + 1 } else { 1 };
        self.clicks = (count, Some((now, pane, row, col)));
        let unit = match count {
            1 => PickUnit::Cell,
            2 => PickUnit::Word,
            _ => PickUnit::Line,
        };
        self.grip = Some(Grip {
            pane,
            at: (row.into(), col),
            unit,
            started: false,
        });
        if unit != PickUnit::Cell {
            self.grab();
        }
    }

    /// The pane in whose screen the button that is held went down.
    pub fn gripped(&self) -> Option<usize> {
        let pane = self.grip.as_ref()?.pane;
        self.remote.panes.iter().position(|p| p.state.id == pane)
    }

    /// The pointer is at `(row, col)` of the gripped pane's screen with the button held; a row outside it is
    /// above or below.
    pub fn drag(&mut self, row: i32, col: u16) {
        let Some(grip) = &self.grip else { return };
        if grip.at == (row, col) {
            return;
        }
        self.grab();
        if let Some(grip) = &mut self.grip {
            grip.at = (row, col);
            let pane = grip.pane;
            self.mark(pane, MarkOp::Drag { row, col });
        }
    }

    /// The button is up: what was selected is copied, and stays marked until the next key or click.
    pub fn release(&mut self) {
        if let Some(grip) = self.grip.take().filter(|grip| grip.started) {
            self.ask_copy(grip.pane, true);
            self.highlight = Some(grip.pane);
        }
    }

    /// Tells the daemon where the selection starts, once.
    fn grab(&mut self) {
        let Some(grip) = self.grip.as_mut().filter(|grip| !grip.started) else {
            return;
        };
        grip.started = true;
        let (pane, unit, (row, col)) = (grip.pane, grip.unit, grip.at);
        // The keys' cursor and a search give way to the mouse, without a way back to the live screen first.
        if matches!(self.mode, Mode::Found { .. } | Mode::Copy { .. }) {
            self.mode = Mode::Normal;
        }
        let row = u16::try_from(row).unwrap_or(0);
        self.mark(pane, MarkOp::Press { row, col, unit });
    }

    /// A button that is down on a pane that is gone, and a selection left marked in one, are over with it.
    fn forget_mouse_of_gone_panes(&mut self) {
        let panes = &self.remote.panes;
        let gone = |pane| panes.iter().all(|p| p.state.id != pane);
        self.grip.take_if(|grip| gone(grip.pane));
        self.highlight.take_if(|&mut pane| gone(pane));
    }

    /// Takes away the mark of what the mouse selected.
    fn unhighlight(&mut self) {
        if let Some(pane) = self.highlight.take() {
            self.mark(pane, MarkOp::Clear);
        }
    }

    /// The pane whose text the mode is about: its search line, a match in it, or a cursor.
    fn marked_pane(&self) -> Option<PaneId> {
        match self.mode {
            Mode::Search { pane, .. } | Mode::Found { pane, .. } | Mode::Copy { pane, .. } => Some(pane),
            _ => None,
        }
    }

    /// Takes the marks away and the view back to the live screen.
    pub fn leave_marks(&mut self) {
        if let Some(pane) = self.marked_pane() {
            self.mark(pane, MarkOp::Clear);
            // A search line has marked nothing of its own, so the daemon would leave the view where it is, and
            // scroll mode, from which it may have been opened, may have moved it.
            if matches!(self.mode, Mode::Search { .. }) {
                self.outgoing.push(ClientMsg::Scroll { pane, by: i32::MIN });
            }
            self.mode = Mode::Normal;
        }
    }

    /// A search and a cursor are about the pane on which they were opened: once another has the focus, or that
    /// one is gone, they are over.
    fn keep_to_marked_pane(&mut self) {
        if self.marked_pane().is_some_and(|pane| Some(pane) != self.focused()) {
            self.leave_marks();
        }
    }

    /// Shows the alert log, whose entries count as read from then on.
    pub fn open_log(&mut self) {
        self.unread = 0;
        self.mode = Mode::Log { sel: 0 };
    }

    /// A click on a pane or on its entry in the list. Without a daemon there is no picture of another one to show.
    pub fn click(&mut self, index: usize) {
        self.drop_copy();
        if self.lost.is_none() {
            self.point_at(index);
        }
    }

    /// Focuses the pane the mouse points at. Another pane chosen so before anything is typed also gets the
    /// typing: a pane that is still on its way does not take the focus back when it comes.
    fn point_at(&mut self, index: usize) {
        let was = self.focus;
        self.focus_index(index);
        self.keep_to_marked_pane();
        // The question was about the pane that was focused.
        if matches!(self.mode, Mode::Close { .. }) {
            self.mode = Mode::Normal;
        }
        if self.focus != was && self.held.is_empty() {
            for (asked, _) in self.asked.values_mut() {
                if matches!(asked, Asked::NewPane { focus: true, .. }) {
                    *asked = Asked::Panes;
                }
            }
        }
    }

    /// Mouse wheel over a pane, at the cell `(row, col)` of its program's screen. The daemon knows what that
    /// program has asked for: it tells one that wants to hear of the wheel, and scrolls the history otherwise.
    pub fn scroll_pane(&mut self, index: usize, up: bool, (row, col): (u16, u16)) {
        if self.lost.is_some() {
            return;
        }
        self.drop_copy();
        self.point_at(index);
        let Some(pane) = self.remote.panes.get(index) else {
            return;
        };
        let id = pane.state.id;
        let screen = pane.picture.as_ref().map(|p| (p.frame.rows, p.frame.cols));
        let (rows, cols) = screen.unwrap_or((u16::MAX, u16::MAX));
        // A dialog keeps the input, and scroll mode is for the history. An older daemon knows only the view.
        let msg = if self.mode == Mode::Normal && self.remote.minor >= WHEEL_MINOR {
            ClientMsg::Wheel {
                pane: id,
                up,
                row: row.min(rows.saturating_sub(1)),
                col: col.min(cols.saturating_sub(1)),
            }
        } else {
            let by = i32::from(keys::WHEEL_ROWS);
            ClientMsg::Scroll {
                pane: id,
                by: if up { by } else { -by },
            }
        };
        self.outgoing.push(msg);
    }

    fn send_key(&mut self, key: KeyEvent) {
        self.send_input(|pane| ClientMsg::Key { pane, key: key.into() });
    }

    /// Sends an input for the focused pane, which takes the view back to the live screen. With nothing
    /// running there the daemon drops an input, and only the view is moved: the daemon takes that for
    /// typing and gives the pane the size it has here.
    fn send_input(&mut self, input: impl FnOnce(PaneId) -> ClientMsg) {
        let msg = self.focused_pane().map(|p| match p.exited {
            false => input(p.id),
            true => ClientMsg::Scroll {
                pane: p.id,
                by: i32::MIN,
            },
        });
        self.outgoing.extend(msg);
    }

    pub fn on_paste(&mut self, text: &str) {
        if self.lost.is_some() {
            return;
        }
        self.drop_copy();
        self.unhighlight();
        if self.holds_input() {
            self.hold(Typed::Paste(text.into()));
            return;
        }
        match &mut self.mode {
            Mode::NewDir {
                input,
                cands,
                sel,
                recent,
                ..
            } => {
                input.push_str(text.trim());
                (*cands, *sel, *recent) = (Vec::new(), None, false);
            }
            Mode::SaveLayout { input } => input.extend(text.trim().chars().filter(|c| !c.is_control())),
            // A command of several lines is one line: without the `\` that join them, and then with blanks, which
            // part words the same.
            Mode::NewCommand { input } => {
                let text = command::joined(text);
                input.extend(text.trim().chars().map(|c| if c.is_control() { ' ' } else { c }))
            }
            Mode::Rename { input } => input.extend(text.chars().filter(|c| !c.is_control())),
            Mode::Search { input, .. } => {
                let room = SEARCH_CHARS.saturating_sub(input.chars().count());
                input.extend(text.chars().filter(|c| !c.is_control()).take(room));
            }
            Mode::Normal | Mode::Prefix => {
                self.mode = Mode::Normal;
                self.send_input(|pane| ClientMsg::Paste {
                    pane,
                    text: text.into(),
                });
            }
            _ => {}
        }
    }
}

/// Candidates are (pane index, status rank, since when); only ranks 0 (needs you) and 1
/// (rate-limited) count. They are visited by rank, then oldest first, then by index: from
/// the focused one to the one after it, round again at the end; from anywhere else, to the
/// first.
pub fn next_waiting(cands: &[(usize, u8, Option<DateTime<Utc>>)], focus: usize) -> Option<usize> {
    let mut order: Vec<_> = cands.iter().filter(|c| c.1 <= 1).collect();
    order.sort_by_key(|&&(i, rank, since)| (rank, since, i));
    let next = match order.iter().position(|c| c.0 == focus) {
        Some(k) => order.get(k + 1).or(order.first()),
        None => order.first(),
    };
    next.map(|c| c.0)
}

/// `/a/b/c` without its last segment: `/a/b/`. A trailing `/` does not count as a segment,
/// so `/a/b/` gives `/a/`.
pub fn drop_segment(s: &str) -> String {
    let s = s.trim_end_matches('/');
    match s.rfind('/') {
        Some(i) => s[..=i].to_string(),
        None => String::new(),
    }
}

/// Tab in the new pane dialog. The input is split on its last `/` into a parent and a prefix,
/// and the parent's folders that start with the prefix are the candidates, sorted; hidden ones
/// only when the prefix starts with a dot. One candidate gives its whole path and a `/`; more
/// give their longest common prefix and the list; none gives the input back. The parent is
/// kept as typed, so a `~` stays a `~`.
pub fn complete(input: &str) -> (String, Vec<String>) {
    if input == "~" {
        return ("~/".into(), Vec::new());
    }
    let (parent, prefix) = match input.rfind('/') {
        Some(i) => (&input[..=i], &input[i + 1..]),
        None => ("", input),
    };
    let dir = if parent.is_empty() {
        PathBuf::from(".")
    } else {
        expand_home(parent)
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return (input.to_string(), Vec::new());
    };
    let mut found: Vec<String> = entries
        .filter_map(|e| e.ok())
        // `metadata` follows links, so a link to a folder counts as one.
        .filter(|e| std::fs::metadata(e.path()).is_ok_and(|m| m.is_dir()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with(prefix) && (prefix.starts_with('.') || !n.starts_with('.')))
        .collect();
    found.sort();
    match found.len() {
        0 => (input.to_string(), Vec::new()),
        1 => (format!("{parent}{}/", found[0]), Vec::new()),
        _ => {
            let common = found.iter().skip(1).fold(found[0].as_str(), |acc, n| {
                let len = acc
                    .char_indices()
                    .zip(n.chars())
                    .take_while(|((_, a), b)| a == b)
                    .last()
                    .map_or(0, |((i, a), _)| i + a.len_utf8());
                &acc[..len]
            });
            (format!("{parent}{common}"), found)
        }
    }
}

pub fn expand_home(s: &str) -> PathBuf {
    match s.strip_prefix("~") {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            let home = platform::home_dir(&platform::process_env).unwrap_or_default();
            home.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{End, Opened, attach};
    use crate::frame::{Attrs, Rgbish, Row, Run};
    use crate::hub::LOG_CAP;
    use crate::layout::{Layout, SavedPane};
    use crate::platform::testing::{self, TempDir, in_thread};
    use crate::proto::PaneCommandView;
    use crate::proto::{
        FRAME_MAX, FrameMsg, HandshakeAnswer, LimitsView, LogEntryView, PRE_WELCOME_MAX, PROTO_MAJOR, PROTO_MINOR,
        PaneMeta, StatsView, WireKind, WireLevel, read_frame, write_frame,
    };
    use crate::runtime::{Connected, Place};
    use crate::transport::{Conn, Listener};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::sync::Arc;

    /// A deck whose daemon has no panes yet. The tests are the daemon: they hand it messages, and look at
    /// what it wants to send.
    fn deck() -> Deck {
        let mut d = Deck::new(Prefix('b'), PathBuf::from("/tmp"));
        d.list(&[]);
        d
    }

    /// As [`deck`], with panes of these numbers, each a shell in the temporary directory.
    fn deck_with(panes: &[PaneId]) -> Deck {
        let mut d = deck();
        d.list(panes);
        d
    }

    fn meta(id: PaneId) -> PaneMeta {
        PaneMeta {
            id,
            kind: WireKind::Shell,
            cwd: "/tmp".into(),
            name: None,
            title: String::new(),
            pid: Some(4242),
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

    /// A whole picture of `pane` with `text` in its first row, `offset` rows back.
    fn frame(pane: PaneId, seq: u64, text: &str, offset: u32) -> FrameMsg {
        let run = |text: &str| Run {
            text: format!("{text:80}"),
            fg: Rgbish::Default,
            bg: Rgbish::Default,
            attrs: Attrs::default(),
            width: 80,
            wide: false,
        };
        let row = |y| Row {
            runs: vec![run(if y == 0 { text } else { "" })],
        };
        let rows = (0..24).map(|y| (y, row(y)));
        FrameMsg {
            pane,
            seq,
            rows: 24,
            cols: 80,
            others_size: false,
            full: true,
            lines: rows.collect(),
            cursor: None,
            history: 200,
            offset,
        }
    }

    impl Deck {
        fn hears(&mut self, msg: DaemonMsg) {
            self.take(Incoming::Msg(msg));
        }

        fn list(&mut self, panes: &[PaneId]) {
            self.hears(DaemonMsg::Panes(panes.iter().copied().map(meta).collect()));
        }

        /// The one request that is on its way, with its number.
        fn request(&mut self) -> (u32, Request) {
            match self.take_outgoing().as_slice() {
                [ClientMsg::Req { id, req }] => (*id, req.clone()),
                other => panic!("not one request: {other:?}"),
            }
        }

        /// Takes the one request and answers it.
        fn answer(&mut self, result: Result<ReplyBody, &str>) -> Request {
            let (id, req) = self.request();
            let result = result.map_err(String::from);
            self.hears(DaemonMsg::Reply { id, result });
            req
        }

        /// Types the prefix and then `code`.
        fn command(&mut self, code: KeyCode) -> Action {
            self.on_key(ctrl('b'));
            self.on_key(KeyEvent::new(code, KeyModifiers::NONE))
        }

        fn draw(&mut self, w: u16, h: u16) -> String {
            let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
            t.draw(|f| crate::ui::render(f, self, Utc::now())).unwrap();
            t.backend().to_string()
        }

        fn ids(&self) -> Vec<PaneId> {
            self.remote.panes.iter().map(|p| p.state.id).collect()
        }

        /// The message of a view, as the daemon is told of it.
        fn views(&mut self) -> Vec<Shown> {
            self.report_view();
            let views = self.take_outgoing().into_iter().map(|msg| match msg {
                ClientMsg::View { panes, ui } => (panes, ui),
                other => panic!("no view: {other:?}"),
            });
            views.collect()
        }
    }

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn prefix_parsing() {
        assert_eq!(Prefix::parse("ctrl-b"), Some(Prefix('b')));
        assert_eq!(Prefix::parse("C-]"), Some(Prefix(']')));
        assert_eq!(Prefix::parse("^A"), Some(Prefix('a')));
        assert_eq!(Prefix::parse("b"), None);
        assert_eq!(Prefix::parse("ctrl-bb"), None);
        assert!(Prefix(']').matches(&ctrl('5')));
        assert!(Prefix(']').matches(&ctrl(']')));
        assert!(!Prefix(']').matches(&key(']')));
        assert_eq!(keys::encode(Prefix(']').key(), false), [0x1d]);
        assert_eq!(keys::encode(Prefix('b').key(), false), [2]);
    }

    #[test]
    fn commands_open_dialogs_and_toggle_layout() {
        let mut d = deck();
        d.on_key(ctrl('b'));
        assert_eq!(d.mode, Mode::Prefix);
        d.on_key(key('z'));
        assert!(d.grid && d.mode == Mode::Normal);
        d.on_key(ctrl('b'));
        d.on_key(key('s'));
        assert!(!d.sidebar);
        d.on_key(ctrl('b'));
        d.on_key(key('n'));
        assert_eq!(d.mode, Mode::NewKind);
        d.on_key(key('s'));
        assert!(matches!(&d.mode, Mode::NewDir { kind: Kind::Shell, input, .. } if input == "/tmp"));
        d.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(d.mode, Mode::Normal);
    }

    #[test]
    fn a_pane_is_created_focused_and_closed() {
        let mut d = deck();
        d.env = vec![("VIRTUAL_ENV".into(), "/venv".into())];
        d.pane_size = (30, 100);
        d.command(KeyCode::Char('n'));
        d.on_key(key('s'));
        d.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(d.mode, Mode::Normal);
        let asked = d.answer(Ok(ReplyBody::Pane(1)));
        let expected = Request::NewPane {
            kind: WireKind::Shell,
            cwd: "/tmp".into(),
            name: None,
            args: vec![],
            env: d.env.clone(),
            size: (30, 100),
        };
        assert_eq!(asked, expected);
        d.list(&[1, 2]);
        assert_eq!(d.focus, 0);
        d.command(KeyCode::Char('2'));
        assert_eq!(d.focus, 1);
        d.command(KeyCode::Char('1'));
        d.command(KeyCode::Char('x'));
        assert_eq!(d.answer(Ok(ReplyBody::Done)), Request::Close { pane: 1 });
        d.list(&[2]);
        assert_eq!((d.ids(), d.focus), (vec![2], 0));
    }

    #[test]
    fn a_new_pane_is_focused_when_it_arrives() {
        for reply_first in [true, false] {
            let mut d = deck_with(&[1, 2]);
            d.open_pane(Kind::Shell, Path::new("/tmp"), None, true).unwrap();
            assert!(d.holds_input(), "what is typed next is meant for the new pane");
            if reply_first {
                d.answer(Ok(ReplyBody::Pane(9)));
                assert_eq!(d.focus, 0, "it is not there yet");
                d.list(&[1, 2, 9]);
            } else {
                d.list(&[1, 2, 9]);
                assert_eq!(d.focus, 0, "nobody has said whose it is");
                d.answer(Ok(ReplyBody::Pane(9)));
            }
            assert_eq!(d.focus, 2, "the answer first: {reply_first}");
            assert!(!d.holds_input());
            // Once: a later list does not take the focus back.
            d.focus_index(0);
            d.list(&[1, 2, 9, 10]);
            assert_eq!(d.focus, 0);
        }
    }

    #[test]
    fn a_restart_keeps_the_focus_on_its_slot() {
        let mut d = deck_with(&[1, 2, 3]);
        d.focus_index(1);
        // Of this client or of another: the pane has a new number and the old place.
        d.list(&[1, 9, 3]);
        assert_eq!(d.focus, 1);
        // Closed by another client: the next one has its place, and after the last there is none.
        d.list(&[1, 3]);
        assert_eq!(d.focus, 1);
        d.list(&[1]);
        assert_eq!(d.focus, 0);
        // A pane closed before it moves the focused one.
        d.list(&[1, 2, 3]);
        d.focus_index(2);
        d.list(&[2, 3]);
        assert_eq!(d.focus, 1);
    }

    #[test]
    fn an_attaching_deck_starts_from_the_saved_view() {
        let mut d = Deck::new(Prefix('b'), PathBuf::from("/tmp"));
        let ui = UiState {
            focus: Some(2),
            grid: true,
            sidebar: false,
        };
        d.hears(DaemonMsg::Attached {
            ui,
            log: vec![entry(None, "old")],
            process_data: true,
            layouts_dir: None,
        });
        d.report_view();
        assert!(d.take_outgoing().is_empty(), "it would tell of a focus on nothing");
        d.list(&[1, 2, 3]);
        assert_eq!((d.focus, d.grid, d.sidebar), (1, true, false));
        assert_eq!((d.unread, d.current_flash()), (0, None), "the log so far is no news");
    }

    #[test]
    fn a_refused_request_is_flashed() {
        let mut d = deck_with(&[1]);
        d.open_pane(Kind::Shell, Path::new("/nowhere"), None, true).unwrap();
        d.answer(Err("/nowhere is not a directory"));
        assert_eq!(d.current_flash(), Some("/nowhere is not a directory"));
        assert_eq!((d.focus, d.holds_input()), (0, false));
    }

    /// Types `text` and `Enter`.
    fn types(d: &mut Deck, text: &str) {
        for c in text.chars() {
            assert_eq!(d.on_key(key(c)), Action::None);
        }
        d.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    }

    /// What was typed and pasted, by pane.
    fn inputs(d: &mut Deck) -> Vec<(PaneId, String)> {
        let input = |msg| match msg {
            ClientMsg::Key { pane, key } => match KeyEvent::from(key).code {
                KeyCode::Char(c) => (pane, c.to_string()),
                code => (pane, format!("{code:?}")),
            },
            ClientMsg::Paste { pane, text } => (pane, text),
            other => panic!("no input: {other:?}"),
        };
        d.take_outgoing().into_iter().map(input).collect()
    }

    #[test]
    fn what_is_typed_for_a_new_pane_waits_for_it() {
        let mut d = deck_with(&[1]);
        d.open_pane(Kind::Shell, Path::new("/tmp"), None, true).unwrap();
        let (id, _) = d.request();
        // However long that takes.
        for (_, at) in d.asked.values_mut() {
            *at -= HOLD_QUIETLY;
        }
        types(&mut d, "l");
        assert!(d.current_flash().unwrap().contains("waits until the daemon answers"));
        d.on_paste("pasted");
        // A second one, and what is typed for that.
        d.command(KeyCode::Char('n'));
        d.on_key(key('s'));
        types(&mut d, "");
        types(&mut d, "2");
        assert_eq!(inputs(&mut d), [], "nothing goes to the old one");
        d.list(&[1, 2]);
        let result = Ok(ReplyBody::Pane(2));
        d.hears(DaemonMsg::Reply { id, result });
        let mut sent = d.take_outgoing();
        let Some(ClientMsg::Req { id, .. }) = sent.pop() else {
            panic!("the second one is not asked for");
        };
        d.outgoing = sent;
        let first = [(2, "l"), (2, "Enter"), (2, "pasted")].map(|(pane, text)| (pane, text.into()));
        assert_eq!(inputs(&mut d), first);
        d.list(&[1, 2, 3]);
        let result = Ok(ReplyBody::Pane(3));
        d.hears(DaemonMsg::Reply { id, result });
        assert_eq!(inputs(&mut d), [(3, "2".into()), (3, "Enter".into())]);
    }

    #[test]
    fn what_was_typed_for_a_pane_that_does_not_come_is_dropped() {
        // It is refused, or it is closed again by the time of the answer.
        for (answer, why) in [
            (Err("no such folder"), "no such folder"),
            (Ok(ReplyBody::Pane(9)), "the new pane is closed"),
        ] {
            let mut d = deck_with(&[1]);
            d.open_pane(Kind::Shell, Path::new("/tmp"), None, true).unwrap();
            let (id, _) = d.request();
            types(&mut d, "rm");
            let result = answer.map_err(String::from);
            d.hears(DaemonMsg::Reply { id, result });
            assert_eq!(inputs(&mut d), []);
            let told = format!("what you typed is dropped · {why}");
            assert_eq!(d.current_flash(), Some(&*told));
            types(&mut d, "");
            assert_eq!(inputs(&mut d), [(1, "Enter".into())], "and nothing more");
        }
    }

    /// A narrow footer cuts the end of a long reason, which is not to be the part that says the typing is gone.
    #[test]
    fn a_long_refusal_does_not_hide_that_the_typing_is_dropped() {
        let mut d = deck_with(&[1]);
        d.open_pane(Kind::Shell, Path::new("/tmp"), None, true).unwrap();
        let (id, _) = d.request();
        types(&mut d, "x");
        let why = format!("{} is not a directory", "/very/long".repeat(20));
        d.hears(DaemonMsg::Reply { id, result: Err(why) });
        let screen = d.draw(80, 24);
        assert!(screen.contains("what you typed is dropped"), "{screen}");
    }

    /// Which keys leave is not always known while the panes change: the first prefix after `?` closes the
    /// help, so it and the next one are not the prefix typed twice.
    #[test]
    fn leaving_that_is_understood_only_later_is_done_when_the_panes_have_changed() {
        let mut d = deck_with(&[1]);
        d.open_pane(Kind::Shell, Path::new("/tmp"), None, true).unwrap();
        let (id, _) = d.request();
        d.command(KeyCode::Char('?'));
        d.on_key(ctrl('b'));
        assert_eq!(d.command(KeyCode::Char('q')), Action::None, "not known yet");
        types(&mut d, "rm");
        assert!(!d.pending_detach);
        d.list(&[1, 2]);
        let result = Ok(ReplyBody::Pane(2));
        d.hears(DaemonMsg::Reply { id, result });
        assert!(d.pending_detach);
        assert_eq!(inputs(&mut d), [], "what came after it is typed nowhere");
    }

    #[test]
    fn what_is_left_undone_on_leaving_is_known() {
        let mut d = deck_with(&[1]);
        d.open_pane(Kind::Shell, Path::new("/tmp"), None, true).unwrap();
        assert_eq!(d.command(KeyCode::Char('d')), Action::Detach);
        assert!(!d.holds_typing(), "the keys that leave are not typing that is lost");
        types(&mut d, "ls");
        assert_eq!(d.command(KeyCode::Char('d')), Action::Detach);
        assert!(d.holds_typing());
    }

    /// What cannot be sent is never answered, and is not to be waited for.
    #[test]
    fn a_request_too_large_to_be_sent_is_refused_at_once() {
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let huge = "x".repeat(FRAME_MAX);
        let mut link = link_to_a_daemon_that_says(Vec::new());
        let mut d = deck_with(&[1]);
        d.command(KeyCode::Char('n'));
        d.on_key(key('s'));
        d.on_paste(&huge);
        d.on_key(enter);
        // Typed for the pane asked for, which will not come.
        types(&mut d, "rm");
        d.send(&link);
        assert!(!d.holds_input(), "nothing is on its way");
        let told = d.current_flash().unwrap();
        assert!(told.contains("too much to send") && told.contains("dropped"), "{told}");
        d.on_key(enter);
        assert_eq!(inputs(&mut d), [(1, "Enter".into())], "typing goes on");

        // Who waits for the answers, as for the panes of the command line, is told.
        d.open_pane(Kind::Shell, Path::new(&huge), None, true).unwrap();
        let refused = d.wait_for_answers(&mut link, Duration::from_secs(10)).unwrap();
        assert!(refused.is_some_and(|why| why.contains("too much to send")));
    }

    /// What was typed for the panes of a daemon that is gone means nothing to the next one.
    #[test]
    fn what_was_held_at_a_loss_is_gone_with_the_next_daemon() {
        let mut d = deck_with(&[1]);
        d.open_pane(Kind::Shell, Path::new("/tmp"), None, true).unwrap();
        types(&mut d, "rm");
        d.take(Incoming::End(End::Closed));
        let news = vec![
            DaemonMsg::Panes(vec![meta(1)]),
            DaemonMsg::Limits(LimitsView { agents: vec![] }),
        ];
        let mut link = link_to_a_daemon_that_says(news);
        d.attach(&mut link, Duration::from_secs(10), false).unwrap();
        assert_eq!(d.remote.minor, PROTO_MINOR, "what that daemon understands is kept");
        assert!(!d.holds_typing());
        d.open_pane(Kind::Shell, Path::new("/tmp"), None, true).unwrap();
        d.list(&[1, 2]);
        d.answer(Ok(ReplyBody::Pane(2)));
        assert_eq!(inputs(&mut d), []);
    }

    #[test]
    fn leaving_does_not_wait_for_a_pane() {
        for c in ['d', 'q'] {
            let mut d = deck_with(&[1]);
            d.open_pane(Kind::Shell, Path::new("/tmp"), None, true).unwrap();
            assert_eq!(d.on_key(key(c)), Action::None, "a letter");
            assert_eq!(d.on_key(ctrl('b')), Action::None);
            assert_eq!(
                d.command(KeyCode::Char(c)),
                Action::None,
                "after the prefix twice it is one, too"
            );
            assert_eq!(d.command(KeyCode::Char(c)), Action::Detach);
        }
    }

    /// A link to a daemon that welcomes one client, tells it `news` and then says nothing more.
    fn link_to_a_daemon_that_says(news: Vec<DaemonMsg>) -> Link {
        let at = testing::endpoint();
        let listener = Listener::bind(at.path()).unwrap();
        in_thread(move || {
            let theirs = listener.accept().unwrap();
            read_frame(&theirs, PRE_WELCOME_MAX).unwrap();
            let welcome = HandshakeAnswer::Welcome {
                proto: PROTO_MAJOR,
                minor: PROTO_MINOR,
                daemon: "0".into(),
                pid: 4242,
            };
            write_frame(&theirs, &welcome).unwrap();
            for msg in &news {
                write_frame(&theirs, msg).unwrap();
            }
            while read_frame(&theirs, PRE_WELCOME_MAX).is_ok() {}
        });
        let conn = Conn::connect(at.path()).unwrap();
        let answer = Duration::from_secs(10);
        match Link::open(conn, at.path(), crate::ctl::TERM, answer, Arc::default()).unwrap() {
            Opened::Attached(link) => link,
            _ => panic!("not welcomed"),
        }
    }

    #[test]
    fn a_request_without_an_answer_is_an_error() {
        let answer = Duration::from_secs(10);
        let mut link = link_to_a_daemon_that_says(Vec::new());
        let mut d = deck();
        d.load_layout("work", false);
        let silent = d.wait_for_answers(&mut link, Duration::from_millis(20)).unwrap_err();
        assert_eq!(silent.to_string(), "the daemon does not answer");
        d.take(Incoming::End(End::Closed));
        assert!(
            d.wait_for_answers(&mut link, answer).is_err(),
            "nor is there one to come"
        );
    }

    #[test]
    fn d_detaches() {
        detaches('d');
    }

    #[test]
    fn q_detaches() {
        detaches('q');
    }

    fn detaches(c: char) {
        let mut d = deck_with(&[1]);
        assert_eq!(d.command(KeyCode::Char(c)), Action::Detach);
        assert_eq!(d.mode, Mode::Normal, "nothing is asked");
        assert!(d.take_outgoing().is_empty(), "and nothing is closed");
    }

    #[test]
    fn drawing_sends_no_resize() {
        let mut d = deck_with(&[1, 2]);
        d.draw(120, 30);
        assert!(d.take_outgoing().is_empty(), "a draw sends nothing");
        assert_eq!(d.remote.panes[0].state.size, (24, 80), "and changes no size");
        let ui = UiState {
            focus: Some(1),
            grid: false,
            sidebar: true,
        };
        let [(panes, told)] = d.views().try_into().unwrap();
        assert_eq!(told, ui);
        assert_eq!(panes.len(), 1, "only what is on the screen: {panes:?}");
        let (pane, rows, cols) = panes[0];
        assert!(pane == 1 && rows > 20 && cols < 118, "{panes:?}");

        // Only a change is told of.
        d.draw(120, 30);
        assert_eq!(d.views(), []);
        d.draw(100, 30);
        let [(panes, told)] = d.views().try_into().unwrap();
        assert_eq!((panes, told), (vec![(1, rows, cols - 18)], ui));
        d.focus_index(1);
        d.draw(100, 30);
        let [(panes, told)] = d.views().try_into().unwrap();
        assert_eq!((panes[0].0, told.focus), (2, Some(2)));
        d.grid = true;
        d.draw(100, 30);
        let [(panes, told)] = d.views().try_into().unwrap();
        assert_eq!((panes.len(), told.grid), (2, true));
        d.draw(100, 30);
        assert_eq!(d.views(), []);
    }

    #[test]
    fn a_seq_that_goes_back_asks_for_a_resync() {
        let mut d = deck_with(&[1]);
        d.hears(DaemonMsg::Frame(frame(1, 5, "five", 0)));
        assert!(d.take_outgoing().is_empty());
        let part = FrameMsg {
            full: false,
            ..frame(1, 4, "four", 0)
        };
        d.hears(DaemonMsg::Frame(part));
        assert_eq!(d.take_outgoing(), [ClientMsg::Resync { pane: 1 }]);
    }

    #[test]
    fn a_lost_daemon_offers_to_reconnect() {
        let mut d = deck_with(&[1, 2]);
        d.hears(DaemonMsg::Frame(frame(1, 1, "last words", 0)));
        d.command(KeyCode::Char('n'));
        d.take(Incoming::End(End::Closed));
        let screen = d.draw(120, 30);
        assert!(screen.contains("The daemon is gone   r reconnect   q quit"), "{screen}");
        assert!(screen.contains("last words"), "{screen}");
        let before = (d.mode.clone(), d.focus, d.grid);
        assert_eq!(before.0, Mode::Normal, "no dialog hides what is left to do");
        for typed in [key('x'), key('1'), ctrl('b'), key('n'), key('z'), ctrl('r'), ctrl('q')] {
            assert_eq!(d.on_key(typed), Action::None, "{typed:?}");
        }
        d.on_paste("text");
        // Nor with the mouse: there is no picture of the other pane.
        d.click(1);
        d.scroll_pane(1, true, (0, 0));
        assert_eq!((d.mode.clone(), d.focus, d.grid), before);
        d.report_view();
        assert!(d.take_outgoing().is_empty());
        assert_eq!(d.on_key(key('r')), Action::Reconnect);
        assert_eq!(d.on_key(key('q')), Action::Detach);
    }

    /// One that says goodbye has ended its panes itself. A try to get to another one that fails changes nothing.
    #[test]
    fn only_a_daemon_that_goes_without_a_word_leaves_its_panes_unknown() {
        let mut d = deck_with(&[1]);
        assert_eq!((d.cut_off, d.running()), (false, 1));
        for (end, cut_off) in [
            (End::Bye("told to end".into()), false),
            (End::Closed, true),
            (End::Broken, true),
        ] {
            d.take(Incoming::End(end.clone()));
            let mut gone = link_to_a_daemon_that_says(vec![DaemonMsg::Bye {
                reason: "me too".into(),
            }]);
            d.attach(&mut gone, Duration::from_secs(10), false).unwrap_err();
            assert_eq!((d.cut_off, d.running()), (cut_off, 1), "{end:?}");
        }
        let mut link = link_to_a_daemon_that_says(vec![DaemonMsg::Limits(LimitsView { agents: vec![] })]);
        d.attach(&mut link, Duration::from_secs(10), false).unwrap();
        assert!(!d.cut_off);
    }

    /// A daemon that is on its way out is not an error: the client waits until it is gone and starts again,
    /// once.
    #[test]
    fn leaving_starts_over() {
        let at = testing::endpoint();
        let place = Place::find(&|_: &str| None, Some(at.path())).unwrap();
        let mut starts = 0;
        let connect = || {
            starts += 1;
            let _ = std::fs::remove_file(at.path());
            let listener = Listener::bind(at.path())?;
            let answer = match starts {
                1 => HandshakeAnswer::Leaving,
                _ => HandshakeAnswer::Welcome {
                    proto: PROTO_MAJOR,
                    minor: PROTO_MINOR,
                    daemon: "0".into(),
                    pid: 4242,
                },
            };
            let conn = Conn::connect(at.path())?;
            in_thread(move || {
                let theirs = listener.accept().unwrap();
                read_frame(&theirs, PRE_WELCOME_MAX).unwrap();
                write_frame(&theirs, &answer).unwrap();
                // Until the client goes.
                let _ = read_frame(&theirs, PRE_WELCOME_MAX);
            });
            Ok(Connected {
                conn,
                started: starts == 2,
            })
        };
        let (link, started) = attach(&place, crate::ctl::TERM, &Arc::default(), connect).unwrap();
        assert_eq!((link.pid, started, starts), (4242, true, 2));
    }

    #[test]
    fn a_relative_folder_is_kept_absolute() {
        let base = TempDir::new("relative");
        let folder = base.path().join("sub");
        let mut d = deck();
        d.launch_cwd = base.path().to_path_buf();
        for typed in ["sub", "./sub"] {
            d.open_pane(Kind::Shell, Path::new(typed), None, true).unwrap();
            let (_, req) = d.request();
            let Request::NewPane { cwd, .. } = req else {
                panic!("{req:?}");
            };
            assert_eq!(Path::new(&cwd), folder, "{typed}");
        }
    }

    #[test]
    fn a_folder_that_is_not_utf8_cannot_be_sent() {
        let mut d = deck();
        let e = d.open_pane(Kind::Shell, &testing::path_not_utf8(), None, true);
        assert!(e.unwrap_err().to_string().contains("not UTF-8"));
        assert!(d.take_outgoing().is_empty());
    }

    #[test]
    fn focus_wraps_around() {
        let mut d = deck_with(&[1, 2, 3]);
        d.focus_next(-1);
        assert_eq!(d.focus, 2);
        d.focus_next(1);
        assert_eq!(d.focus, 0);
    }

    #[test]
    fn next_waiting_goes_oldest_first_then_rate_limited_then_round() {
        let t0 = Utc::now() - chrono::Duration::minutes(5);
        let t1 = Utc::now();
        let cands = [(0, 1, None), (2, 0, Some(t1)), (3, 0, Some(t0))];
        assert_eq!(next_waiting(&cands, 5), Some(3));
        assert_eq!(next_waiting(&cands, 3), Some(2));
        assert_eq!(
            next_waiting(&cands, 2),
            Some(0),
            "rate-limited after the ones needing you"
        );
        assert_eq!(next_waiting(&cands, 0), Some(3));
        assert_eq!(next_waiting(&[], 0), None);
    }

    #[test]
    fn jumping_with_nobody_waiting_says_so() {
        let mut d = deck_with(&[1, 2]);
        d.focus_index(1);
        d.focus_waiting();
        assert_eq!(d.focus, 1);
        assert!(d.current_flash().is_some_and(|f| f.contains("nobody")));
    }

    /// A poll in which the Claude session of `pane` waits for its user.
    fn needs_you(pane: PaneId) -> DaemonMsg {
        let update = crate::hub::testing::needs_you_update(pane, Utc::now());
        DaemonMsg::Stats(StatsView {
            at: update.snapshot.at,
            sessions: update.snapshot.sessions.iter().map(Into::into).collect(),
            links: vec![(pane, 0)],
            ledger: vec![],
            levels: vec![],
        })
    }

    fn alt(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::ALT)
    }

    fn alt_key(c: char) -> KeyEvent {
        alt(KeyCode::Char(c))
    }

    #[test]
    fn each_chord_does_what_its_command_does() {
        let mut d = deck_with(&[1, 2, 3]);
        d.on_key(alt(KeyCode::Down));
        assert_eq!(d.focus, 1);
        d.on_key(alt(KeyCode::Up));
        assert_eq!(d.focus, 0);
        d.on_key(alt_key('3'));
        assert_eq!(d.focus, 2);
        d.hears(needs_you(2));
        d.on_key(alt_key('j'));
        assert_eq!(d.focus, 1);
        d.on_key(alt_key('s'));
        assert!(!d.sidebar);
        d.on_key(alt_key('z'));
        assert!(d.grid);
        d.on_key(alt_key('z'));
        assert!(!d.grid);
        d.on_key(alt_key('n'));
        assert_eq!(d.mode, Mode::NewKind);
        d.mode = Mode::Normal;
        d.on_key(alt_key('h'));
        assert_eq!(d.mode, Mode::Help);
        d.mode = Mode::Normal;
        assert!(d.take_outgoing().is_empty(), "none of them reaches the program");
        assert_eq!(d.on_key(alt_key('q')), Action::Detach);
        d.on_key(alt_key('w'));
        d.draw(120, 30);
        d.on_key(key('y'));
        assert_eq!(d.answer(Ok(ReplyBody::Done)), Request::Close { pane: 2 });
    }

    #[test]
    fn alt_w_asks_before_it_ends_a_running_program() {
        let mut d = deck_with(&[1, 2]);
        d.on_key(alt_key('w'));
        assert!(d.take_outgoing().is_empty(), "nothing is closed yet");
        let screen = d.draw(100, 24);
        assert!(screen.contains("Close tmp?"), "{screen}");
        d.on_key(key('y'));
        assert_eq!(d.answer(Ok(ReplyBody::Done)), Request::Close { pane: 1 });
        assert_eq!(d.mode, Mode::Normal);
    }

    #[test]
    fn holding_alt_w_closes_nothing() {
        let mut d = deck_with(&[1, 2]);
        for _ in 0..20 {
            d.on_key(alt_key('w'));
            d.draw(100, 24);
        }
        assert!(d.take_outgoing().is_empty());
        d.on_key(key('y'));
        assert_eq!(
            d.answer(Ok(ReplyBody::Done)),
            Request::Close { pane: 1 },
            "it still asks"
        );
    }

    #[test]
    fn any_other_key_than_y_keeps_the_pane() {
        for other in [
            key('n'),
            key(' '),
            alt_key('y'),
            ctrl('y'),
            KeyEvent::from(KeyCode::Enter),
        ] {
            let mut d = deck_with(&[1]);
            d.on_key(alt_key('w'));
            d.draw(100, 24);
            d.on_key(other);
            assert_eq!(d.mode, Mode::Normal, "{other:?}");
            d.on_key(key('y'));
            let sent = d.take_outgoing();
            assert!(
                matches!(sent.as_slice(), [ClientMsg::Key { pane: 1, .. }]),
                "the question is gone, and only the `y` after it is typed: {other:?} {sent:?}"
            );
        }
    }

    #[test]
    fn a_yes_typed_before_the_question_is_on_the_screen_closes_nothing() {
        let mut d = deck_with(&[1]);
        d.on_key(alt_key('w'));
        d.on_key(key('y'));
        assert!(d.take_outgoing().is_empty());
        assert_eq!(d.mode, Mode::Normal);
    }

    #[test]
    fn the_question_goes_with_its_pane_and_with_a_click() {
        let mut d = deck_with(&[1, 2]);
        d.on_key(alt_key('w'));
        d.draw(100, 24);
        d.list(&[2]);
        assert_eq!(d.mode, Mode::Normal, "another client closed it");
        d.list(&[2, 3]);
        d.on_key(alt_key('w'));
        d.draw(100, 24);
        d.click(1);
        assert_eq!(
            d.mode,
            Mode::Normal,
            "what is typed now is for the pane that was clicked"
        );
    }

    #[test]
    fn alt_w_closes_an_exited_pane_at_once() {
        let mut d = deck_with_an_exited_pane();
        d.on_key(alt_key('w'));
        assert!(matches!(d.request().1, Request::Close { .. }));
    }

    #[test]
    fn an_alt_w_held_while_the_panes_change_is_dropped() {
        let mut d = deck_with_an_exited_pane();
        d.on_key(alt_key('w'));
        let (id, _) = d.request();
        for _ in 0..3 {
            d.on_key(alt_key('w'));
        }
        types(&mut d, "a");
        // The pane that takes its place has exited too: a repeat would close it at once.
        let mut next = meta(2);
        next.exited = true;
        d.hears(DaemonMsg::Panes(vec![next]));
        d.hears(DaemonMsg::Reply {
            id,
            result: Ok(ReplyBody::Done),
        });
        let sent = d.take_outgoing();
        assert!(
            !sent.iter().any(|m| matches!(m, ClientMsg::Req { .. })),
            "it was pressed on the other pane: {sent:?}"
        );
        assert_eq!(d.mode, Mode::Normal);
    }

    #[test]
    fn the_prefix_and_then_a_chord_sends_the_chord_to_the_program() {
        let mut d = deck_with(&[1, 2]);
        let mut chords: Vec<KeyEvent> = "nwjhzrsq1".chars().map(alt_key).collect();
        chords.extend([KeyCode::Up, KeyCode::Down].map(alt));
        chords.push(KeyEvent::new(
            KeyCode::Char('R'),
            KeyModifiers::ALT | KeyModifiers::SHIFT,
        ));
        for chord in chords {
            d.on_key(ctrl('b'));
            assert_eq!(d.on_key(chord), Action::None, "{chord:?}");
            let sent = d.take_outgoing();
            assert!(
                matches!(sent.as_slice(), [ClientMsg::Key { pane: 1, key }] if *key == chord.into()),
                "{chord:?}: {sent:?}"
            );
            assert_eq!((d.mode.clone(), d.focus), (Mode::Normal, 0), "{chord:?}");
        }
    }

    #[test]
    fn a_chord_for_the_program_waits_for_its_pane() {
        let mut d = deck_with(&[1]);
        d.open_pane(Kind::Shell, Path::new("/tmp"), None, true).unwrap();
        let (id, _) = d.request();
        for chord in [alt_key('q'), alt_key('w')] {
            d.on_key(ctrl('b'));
            assert_eq!(
                d.on_key(chord),
                Action::None,
                "{chord:?} is for the program, not the deck"
            );
        }
        d.list(&[1, 2]);
        d.hears(DaemonMsg::Reply {
            id,
            result: Ok(ReplyBody::Pane(2)),
        });
        let sent = d.take_outgoing();
        assert!(
            matches!(
                sent.as_slice(),
                [ClientMsg::Key { pane: 2, key: q }, ClientMsg::Key { pane: 2, key: w }]
                    if *q == alt_key('q').into() && *w == alt_key('w').into()
            ),
            "{sent:?}"
        );
        assert!(!d.pending_detach);
    }

    #[test]
    fn the_chords_are_taken_while_scrolling_too() {
        let mut d = deck_with(&[1, 2]);
        d.mode = Mode::Scroll;
        d.on_key(alt(KeyCode::Down));
        assert_eq!((d.mode.clone(), d.focus), (Mode::Normal, 1));
        let sent = d.take_outgoing();
        assert!(
            matches!(sent.as_slice(), [ClientMsg::Scroll { pane: 1, by: i32::MIN }]),
            "the pane that was scrolled is back on its live screen: {sent:?}"
        );
        d.mode = Mode::Scroll;
        assert_eq!(d.on_key(alt_key('q')), Action::Detach);
    }

    #[test]
    fn a_click_on_the_jump_chip_of_the_alert_bar_jumps() {
        let mut d = deck_with(&[1, 2]);
        d.hears(needs_you(2));
        d.flash("claude: needs a permission");
        let screen = d.draw(100, 24);
        let footer = screen.lines().last().unwrap().trim_matches('"');
        let column = |needle: &str| footer[..footer.find(needle).unwrap()].chars().count() as u16;
        for needle in ["Alt+J", "jump"] {
            let chip = crate::ui::footer_key(&d, 100, column(needle));
            assert_eq!(
                chip.map(|k| (k.code, k.modifiers)),
                Some((KeyCode::Char('j'), KeyModifiers::ALT))
            );
        }
        assert_eq!(crate::ui::footer_key(&d, 100, column("permission")), None, "the text");
        assert_eq!(crate::ui::footer_key(&d, 100, 99), None, "after the chip");
        // A dialog takes the chord as text, so there is no chip to click.
        d.mode = Mode::Rename { input: String::new() };
        let screen = d.draw(100, 24);
        assert!(!screen.lines().last().unwrap().contains("jump"), "{screen}");
        assert_eq!(crate::ui::footer_key(&d, 100, column("Alt+J")), None);
    }

    #[test]
    fn alt_z_shows_all_panes_again_from_a_zoomed_one() {
        let mut d = deck_with(&[1, 2]);
        (d.grid, d.zoom) = (true, true);
        d.on_key(alt_key('z'));
        assert_eq!((d.grid, d.zoom), (true, false));
    }

    #[test]
    fn alt_r_restarts_and_alt_shift_r_resumes() {
        for (c, resume) in [('r', false), ('R', true)] {
            let mut d = deck_with_an_exited_pane();
            let mods = if resume {
                KeyModifiers::ALT | KeyModifiers::SHIFT
            } else {
                KeyModifiers::ALT
            };
            d.on_key(KeyEvent::new(KeyCode::Char(c), mods));
            assert!(matches!(d.request().1, Request::Restart { resume: r, .. } if r == resume));
        }
    }

    #[test]
    fn every_other_alt_chord_reaches_the_program() {
        let mut d = deck_with(&[1]);
        let mut typed: Vec<KeyEvent> = "bfdptomNW0".chars().map(alt_key).collect();
        typed.extend([KeyCode::Enter, KeyCode::Left, KeyCode::Right, KeyCode::Backspace].map(alt));
        // AltGr comes as Ctrl with Alt, and a modified arrow is another key.
        let ctrl_alt = KeyModifiers::CONTROL | KeyModifiers::ALT;
        typed.push(KeyEvent::new(KeyCode::Char('n'), ctrl_alt));
        typed.push(KeyEvent::new(KeyCode::Up, ctrl_alt));
        typed.push(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT | KeyModifiers::ALT));
        for key in typed {
            d.on_key(key);
            let sent = d.take_outgoing();
            assert!(
                matches!(sent.as_slice(), [ClientMsg::Key { pane: 1, .. }]),
                "{key:?}: {sent:?}"
            );
        }
        assert_eq!(d.mode, Mode::Normal);
    }

    #[test]
    fn a_dialog_that_takes_text_keeps_the_chords() {
        let mut d = deck_with(&[1]);
        d.mode = Mode::Rename { input: String::new() };
        assert_eq!(d.on_key(alt_key('q')), Action::None);
        assert!(matches!(d.mode, Mode::Rename { .. }));
    }

    #[test]
    fn alt_q_does_not_wait_for_a_pane() {
        let mut d = deck_with(&[1]);
        d.open_pane(Kind::Shell, Path::new("/tmp"), None, true).unwrap();
        types(&mut d, "a");
        assert_eq!(d.on_key(alt_key('q')), Action::Detach);
        assert!(d.holds_typing(), "what was typed is known to be lost");
    }

    #[test]
    fn prefix_space_jumps_to_the_pane_that_needs_you() {
        let mut d = deck_with(&[1, 2, 3]);
        d.focus_index(2);
        d.hears(needs_you(2));
        d.on_key(ctrl('b'));
        d.on_key(key(' '));
        assert_eq!(d.focus, 1);
        d.focus_index(0);
        d.on_key(ctrl('b'));
        d.on_key(key('a'));
        assert_eq!(d.focus, 1, "a is the same jump");
    }

    #[test]
    fn enter_zooms_the_focused_pane_of_the_grid() {
        let mut d = deck();
        d.on_key(ctrl('b'));
        d.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(!d.zoom, "no zoom outside the grid");
        assert!(d.current_flash().is_some_and(|f| f.contains("grid")));
        d.list(&[1, 2, 3]);
        d.focus_index(1);
        d.grid = true;
        d.on_key(ctrl('b'));
        d.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(d.zoom);
        let frames = crate::ui::layout(ratatui::layout::Rect::new(0, 0, 120, 30), &d);
        assert_eq!(frames.panes.len(), 1);
        assert_eq!(frames.panes[0].0, 1, "the focused pane fills the body");
        d.on_key(ctrl('b'));
        d.on_key(key('z'));
        assert!(!d.zoom && !d.grid);
    }

    #[test]
    fn a_kind_that_is_not_installed_cannot_be_started() {
        let mut d = deck();
        assert!(d.available(Kind::Shell));
        d.available[2] = false;
        assert!(!d.available(Kind::Codex));
        d.on_key(ctrl('b'));
        d.on_key(key('n'));
        d.on_key(key('x'));
        assert_eq!(d.mode, Mode::Normal);
        assert!(d.current_flash().is_some_and(|f| f.contains("codex is not on PATH")));
    }

    /// Two panes, of which the first one, which is focused, has exited.
    fn deck_with_an_exited_pane() -> Deck {
        let mut d = deck();
        let gone = PaneMeta {
            exited: true,
            exit_code: Some(3),
            pid: None,
            ..meta(1)
        };
        d.hears(DaemonMsg::Panes(vec![gone, meta(2)]));
        d
    }

    #[test]
    fn r_and_shift_r_restart_the_focused_pane() {
        for (c, resume) in [('r', false), ('R', true)] {
            let mut d = deck_with_an_exited_pane();
            d.env = vec![("LANG".into(), "C".into())];
            d.command(KeyCode::Char(c));
            assert!(d.holds_input(), "{c}");
            let asked = d.answer(Ok(ReplyBody::Pane(9)));
            let env = d.env.clone();
            assert_eq!(asked, Request::Restart { pane: 1, resume, env });
            d.list(&[9, 2]);
            assert_eq!(d.focus, 0);
            assert!(d.current_flash().is_none(), "{:?}", d.current_flash());
        }
    }

    /// The mouse is not held, and moves the focus while the daemon is asked: what is typed is meant for the
    /// restarted pane all the same.
    #[test]
    fn what_is_typed_for_a_restarted_pane_goes_to_it_wherever_the_mouse_went() {
        let mice: [fn(&mut Deck); 2] = [|d| d.click(1), |d| d.scroll_pane(1, true, (0, 0))];
        for mouse in mice {
            let mut d = deck_with_an_exited_pane();
            d.command(KeyCode::Char('r'));
            let (id, _) = d.request();
            types(&mut d, "x");
            mouse(&mut d);
            // The wheel also tells the daemon to scroll.
            d.take_outgoing();
            d.list(&[9, 2]);
            let result = Ok(ReplyBody::Pane(9));
            d.hears(DaemonMsg::Reply { id, result });
            assert_eq!(d.focus, 0);
            assert_eq!(inputs(&mut d), [(9, "x".into()), (9, "Enter".into())]);
        }
    }

    /// Another pane chosen with the mouse before anything is typed keeps the focus when the restarted one
    /// comes, and gets what is typed.
    #[test]
    fn a_pane_chosen_while_another_restarts_keeps_the_focus() {
        let mice: [fn(&mut Deck); 2] = [|d| d.click(1), |d| d.scroll_pane(1, true, (0, 0))];
        for mouse in mice {
            let mut d = deck_with_an_exited_pane();
            d.command(KeyCode::Char('r'));
            let (id, _) = d.request();
            mouse(&mut d);
            d.take_outgoing();
            types(&mut d, "x");
            d.list(&[9, 2]);
            let result = Ok(ReplyBody::Pane(9));
            d.hears(DaemonMsg::Reply { id, result });
            assert_eq!(d.focus, 1);
            assert_eq!(inputs(&mut d), [(2, "x".into()), (2, "Enter".into())]);
        }
    }

    #[test]
    fn what_was_typed_for_a_restarted_pane_that_is_closed_again_is_dropped() {
        let mut d = deck_with_an_exited_pane();
        d.command(KeyCode::Char('R'));
        let (id, _) = d.request();
        types(&mut d, "rm");
        // Another client closes the restarted pane before the answer is here.
        d.list(&[9, 2]);
        d.list(&[2]);
        let result = Ok(ReplyBody::Pane(9));
        d.hears(DaemonMsg::Reply { id, result });
        assert_eq!(inputs(&mut d), []);
        let told = d.current_flash().unwrap();
        assert!(told.contains("is closed") && told.contains("dropped"), "{told}");
    }

    #[test]
    fn resuming_a_session_that_is_open_says_so() {
        let mut d = deck_with_an_exited_pane();
        d.command(KeyCode::Char('R'));
        d.answer(Err("its session is open in pane 2"));
        assert_eq!(d.current_flash(), Some("its session is open in pane 2"));
        assert_eq!(d.focus, 0);
    }

    #[test]
    fn restart_leaves_a_running_pane_alone() {
        let mut d = deck_with(&[1]);
        d.command(KeyCode::Char('r'));
        assert!(d.take_outgoing().is_empty());
        assert!(d.current_flash().is_some_and(|f| f.contains("still running")));
    }

    #[test]
    fn rename_sets_and_clears_the_name() {
        let mut d = deck_with(&[1, 2]);
        let named = |name: &str| Request::Rename {
            pane: 1,
            name: Some(name.into()),
        };
        d.command(KeyCode::Char(','));
        assert_eq!(d.mode, Mode::Rename { input: String::new() });
        for c in ['r', 'v', 'w'] {
            d.on_key(key(c));
        }
        d.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(d.answer(Ok(ReplyBody::Done)), named("rvw"));
        let renamed = PaneMeta {
            name: Some("rvw".into()),
            ..meta(1)
        };
        d.hears(DaemonMsg::Panes(vec![renamed, meta(2)]));

        d.command(KeyCode::Char(','));
        assert_eq!(d.mode, Mode::Rename { input: "rvw".into() }, "it starts from the name");
        d.on_key(key('x'));
        d.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(d.take_outgoing().is_empty(), "Esc keeps the name");

        d.command(KeyCode::Char(','));
        for _ in 0..3 {
            d.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        }
        d.on_key(key('x'));
        d.on_key(ctrl('u'));
        assert_eq!(d.mode, Mode::Rename { input: String::new() }, "as the footer says");
        d.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            d.answer(Ok(ReplyBody::Done)),
            named(""),
            "empty goes back to the project"
        );
    }

    #[test]
    fn a_name_goes_to_the_pane_it_was_typed_for() {
        let mut d = deck_with(&[1, 2]);
        d.command(KeyCode::Char(','));
        d.on_key(key('a'));
        // Another client closes it meanwhile. The dialog stays: what is typed must not reach a program.
        d.list(&[2]);
        assert!(d.draw(120, 30).contains("that pane is closed"));
        d.on_key(key('b'));
        d.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let name = Some("ab".into());
        assert_eq!(d.request().1, Request::Rename { pane: 1, name });
    }

    #[test]
    fn a_paste_into_the_name_has_no_line_breaks() {
        let mut d = deck();
        d.mode = Mode::Rename { input: "a".into() };
        d.on_paste("b\nc");
        assert_eq!(d.mode, Mode::Rename { input: "abc".into() });
    }

    #[test]
    fn dollar_opens_the_costs_and_any_key_closes_them() {
        let mut d = deck();
        d.on_key(ctrl('b'));
        d.on_key(KeyEvent::new(KeyCode::Char('$'), KeyModifiers::SHIFT));
        assert_eq!(d.mode, Mode::Costs);
        d.on_key(key('q'));
        assert_eq!(d.mode, Mode::Normal);
    }

    fn entry(pane: Option<PaneId>, title: &str) -> LogEntryView {
        LogEntryView {
            at: Utc::now(),
            pane,
            level: WireLevel::Warn,
            title: title.into(),
            body: "Bash: ls".into(),
        }
    }

    #[test]
    fn every_alert_of_a_poll_is_unread_and_the_last_one_shows() {
        let mut d = deck();
        d.bell = true;
        for title in ["api needs you", "web needs you"] {
            alert(&mut d, None, title);
        }
        d.hears(DaemonMsg::Bell);
        assert_eq!((d.remote.log.len(), d.unread), (2, 2));
        assert_eq!(d.current_flash(), Some("web needs you: Bash: ls"), "the last one shows");
        assert!(d.pending_bell);
    }

    #[test]
    fn without_a_bell_an_alert_stays_quiet() {
        let mut d = deck();
        alert(&mut d, None, "api");
        d.hears(DaemonMsg::Bell);
        assert_eq!(d.remote.log.len(), 1);
        assert!(!d.pending_bell);
    }

    /// An alert about `pane`, as it reaches the deck.
    fn alert(d: &mut Deck, pane: Option<PaneId>, title: &str) {
        d.hears(DaemonMsg::Alert(entry(pane, title)));
    }

    #[test]
    fn the_log_opens_marks_read_and_goes_to_the_pane() {
        let mut d = deck_with(&[1, 2]);
        alert(&mut d, Some(2), "2 claude");
        alert(&mut d, None, "other");
        assert_eq!(d.unread, 2);
        d.on_key(ctrl('b'));
        d.on_key(KeyEvent::new(KeyCode::Char('!'), KeyModifiers::SHIFT));
        assert_eq!(d.mode, Mode::Log { sel: 0 });
        assert_eq!(d.unread, 0);
        d.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        d.on_key(key('j'));
        assert_eq!(d.mode, Mode::Log { sel: 1 }, "the selection stops at the oldest");
        d.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!((d.mode.clone(), d.focus), (Mode::Normal, 1));

        d.on_key(ctrl('b'));
        d.on_key(key('!'));
        d.on_key(key('q'));
        assert_eq!(d.mode, Mode::Normal);
    }

    #[test]
    fn an_alert_while_the_log_is_open_keeps_the_selected_entry() {
        let mut d = deck();
        for t in ["a", "b", "c"] {
            alert(&mut d, None, t);
        }
        d.mode = Mode::Log { sel: 2 };
        assert_eq!(d.remote.log_entry(2).unwrap().title, "a");
        alert(&mut d, None, "d");
        assert_eq!(d.mode, Mode::Log { sel: 3 });
        assert_eq!(
            d.remote.log_entry(3).unwrap().title,
            "a",
            "still the entry the user picked"
        );
        assert_eq!(d.unread, 3, "the open log reads the new one");

        // A full log drops its oldest: a selection on it stays on the new oldest.
        while d.remote.log.len() < LOG_CAP {
            alert(&mut d, None, "x");
        }
        d.mode = Mode::Log { sel: LOG_CAP - 1 };
        alert(&mut d, None, "y");
        assert_eq!(d.mode, Mode::Log { sel: LOG_CAP - 1 });
        assert!(d.remote.log_entry(LOG_CAP - 1).is_some());
    }

    #[test]
    fn enter_on_the_entry_of_a_closed_pane_stays_put() {
        let mut d = deck_with(&[1, 2]);
        d.focus_index(1);
        alert(&mut d, Some(2), "2 claude");
        d.list(&[1]);
        d.mode = Mode::Log { sel: 0 };
        d.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!((d.mode.clone(), d.focus), (Mode::Normal, 0));
        assert_eq!(d.current_flash(), Some("that pane is closed"));
        // An empty log does not mind either.
        d.remote.log.clear();
        d.mode = Mode::Log { sel: 0 };
        d.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(d.mode, Mode::Normal);
    }

    #[test]
    fn inspect_needs_a_pane() {
        let mut d = deck();
        d.on_key(ctrl('b'));
        d.on_key(key('i'));
        assert_eq!(d.mode, Mode::Normal);
        d.list(&[1]);
        d.on_key(ctrl('b'));
        d.on_key(key('i'));
        assert_eq!(d.mode, Mode::Inspect);
        d.on_key(key('x'));
        assert_eq!(d.mode, Mode::Normal, "any key closes it");
        assert!(d.take_outgoing().is_empty(), "and does nothing else");
        // It cannot stay without its pane.
        d.command(KeyCode::Char('i'));
        d.list(&[]);
        assert_eq!(d.mode, Mode::Normal);
    }

    #[test]
    fn tab_completes_folders_only() {
        let tmp = TempDir::new("complete");
        let d = tmp.path();
        for sub in ["alpha", "alps", "beta", ".git"] {
            std::fs::create_dir(d.join(sub)).unwrap();
        }
        std::fs::write(d.join("alpine.txt"), "").unwrap();
        let t = d.display().to_string();
        let al = complete(&format!("{t}/al"));
        let b = complete(&format!("{t}/b"));
        let dot = complete(&format!("{t}/."));
        let zz = complete(&format!("{t}/zz"));
        let all = complete(&format!("{t}/"));
        assert_eq!(al, (format!("{t}/alp"), vec!["alpha".into(), "alps".into()]));
        assert_eq!(b, (format!("{t}/beta/"), vec![]));
        assert_eq!(dot, (format!("{t}/.git/"), vec![]), "hidden only after a dot");
        assert_eq!(zz, (format!("{t}/zz"), vec![]));
        assert_eq!(all.1, ["alpha", "alps", "beta"], "no file, no hidden folder");
    }

    #[test]
    fn completion_keeps_the_tilde() {
        let home = platform::home_dir(&platform::process_env).unwrap();
        let (input, cands) = complete("~/");
        assert!(input.starts_with("~/"), "{input}");
        assert!(cands.iter().all(|c| !c.contains('/')), "{cands:?}");
        assert!(home.is_dir());
        assert_eq!(complete("~"), ("~/".into(), vec![]));
    }

    #[test]
    fn repeated_tab_cycles_through_the_candidates() {
        let tmp = TempDir::new("cycle");
        let d = tmp.path();
        for sub in ["alpha", "alps"] {
            std::fs::create_dir(d.join(sub)).unwrap();
        }
        let t = d.display().to_string();
        let mut deck = deck();
        deck.mode = Mode::NewDir {
            kind: Kind::Shell,
            runs: None,
            input: format!("{t}/a"),
            cands: vec![],
            sel: None,
            recent: false,
        };
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        let input = |deck: &Deck| match &deck.mode {
            Mode::NewDir { input, .. } => input.clone(),
            other => panic!("{other:?}"),
        };
        deck.on_key(tab);
        let first = input(&deck);
        deck.on_key(tab);
        let second = input(&deck);
        deck.on_key(tab);
        let third = input(&deck);
        deck.on_key(tab);
        let wrapped = input(&deck);
        deck.on_key(key('/'));
        let typed = deck.mode.clone();
        assert_eq!(first, format!("{t}/alp"));
        assert_eq!(second, format!("{t}/alpha"));
        assert_eq!(third, format!("{t}/alps"));
        assert_eq!(wrapped, format!("{t}/alpha"));
        assert!(
            matches!(typed, Mode::NewDir { cands, sel: None, .. } if cands.is_empty()),
            "typing drops the candidates"
        );
    }

    fn new_dir(input: &str) -> Mode {
        Mode::NewDir {
            kind: Kind::Shell,
            runs: None,
            input: input.into(),
            cands: vec![],
            sel: None,
            recent: false,
        }
    }

    #[test]
    fn ctrl_u_clears_and_ctrl_w_drops_a_segment() {
        let mut d = deck();
        d.mode = new_dir("/a/b/c");
        d.on_key(ctrl('w'));
        assert_eq!(d.mode, new_dir("/a/b/"));
        d.on_key(ctrl('w'));
        assert_eq!(d.mode, new_dir("/a/"));
        d.on_key(ctrl('u'));
        assert_eq!(d.mode, new_dir(""));
        assert_eq!(drop_segment("/a"), "/");
        assert_eq!(drop_segment("rel"), "");
    }

    #[test]
    fn arrows_walk_the_recent_directories() {
        let newest = TempDir::new("newest");
        let mut d = deck();
        let cwd = std::env::temp_dir().to_str().unwrap().into();
        let older = PaneMeta { cwd, ..meta(1) };
        let cwd = newest.path().to_str().unwrap().into();
        let gone = PaneMeta {
            cwd: "/definitely/not/here".into(),
            ..meta(3)
        };
        d.hears(DaemonMsg::Panes(vec![older, PaneMeta { cwd, ..meta(2) }, gone]));
        d.mode = new_dir("/x");
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let input = |d: &Deck| match &d.mode {
            Mode::NewDir { input, .. } => PathBuf::from(input),
            other => panic!("{other:?}"),
        };
        d.on_key(down);
        assert_eq!(
            input(&d),
            newest.path(),
            "the top of the list, which is the newest pane"
        );
        d.on_key(down);
        assert_eq!(input(&d), std::env::temp_dir(), "the row below");
        d.on_key(down);
        assert_eq!(input(&d), std::env::temp_dir(), "it stops at the oldest");
        d.on_key(up);
        assert_eq!(input(&d), newest.path());
        d.on_key(up);
        assert_eq!(input(&d), newest.path(), "and at the top");
    }

    #[test]
    fn r_on_an_empty_deck_reopens_the_panes_of_last_time() {
        let dir = TempDir::new("app-last");
        let pane = SavedPane {
            kind: "shell".into(),
            cwd: std::env::temp_dir(),
            name: None,
            session: None,
            command: Vec::new(),
            agent: None,
        };
        let last = Layout {
            version: layout::VERSION,
            panes: vec![pane.clone(), pane],
            focus: 0,
            grid: false,
            sidebar: true,
        };
        let mut d = deck();
        d.remote.layouts_dir = Some(dir.path().into());
        d.list(&[]);
        assert_eq!(d.last_panes(), 0, "there is no `last`");
        d.on_key(key('r'));
        assert!(d.take_outgoing().is_empty());

        layout::save(dir.path(), layout::LAST, &last).unwrap();
        d.list(&[]);
        assert_eq!(d.last_panes(), 2);
        d.on_key(key('r'));
        let asked = d.answer(Err("as the daemon sees it"));
        assert!(matches!(asked, Request::LoadLayout { name, resume: true, .. } if name == "last"));

        // With a pane open the key is its program's.
        d.list(&[1]);
        d.on_key(key('r'));
        let typed = key('r').into();
        assert_eq!(d.take_outgoing(), [ClientMsg::Key { pane: 1, key: typed }]);
    }

    #[test]
    fn saving_over_a_layout_says_so() {
        let dir = TempDir::new("app-over");
        let empty = layout::Layout {
            version: layout::VERSION,
            sidebar: true,
            grid: false,
            focus: 0,
            panes: vec![],
        };
        layout::save(dir.path(), "demo", &empty).unwrap();
        let mut d = deck_with(&[1]);
        d.remote.layouts_dir = Some(dir.path().into());
        d.command(KeyCode::Char('w'));
        for c in "demo".chars() {
            d.on_key(key(c));
        }
        d.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let sent = d.take_outgoing();
        let [_, ClientMsg::Req { id, .. }] = &sent[..] else {
            panic!("the view and the request: {sent:?}");
        };
        let result = Ok(ReplyBody::Saved(dir.path().join("demo.json").display().to_string()));
        d.hears(DaemonMsg::Reply { id: *id, result });
        assert_eq!(d.current_flash(), Some("layout demo saved over the one of that name"));
    }

    #[test]
    fn w_saves_the_layout_under_a_valid_name() {
        let mut d = deck_with(&[1, 2]);
        d.remote.layouts_dir = Some("/c/layouts".into());
        d.focus_index(1);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        d.command(KeyCode::Char('w'));
        assert_eq!(d.mode, Mode::SaveLayout { input: String::new() });
        for c in "demo".chars() {
            d.on_key(key(c));
        }
        d.on_key(enter);
        let sent = d.take_outgoing();
        let [ClientMsg::View { ui, .. }, ClientMsg::Req { id, req }] = &sent[..] else {
            panic!("the view goes first, since it is saved with the panes: {sent:?}");
        };
        assert_eq!(ui.focus, Some(2));
        assert_eq!(*req, Request::SaveLayout { name: "demo".into() });
        assert!(d.current_flash().is_none(), "not before it is saved");
        let result = Ok(ReplyBody::Saved("/c/layouts/demo.json".into()));
        d.hears(DaemonMsg::Reply { id: *id, result });
        assert_eq!(d.current_flash(), Some("layout saved as demo"));

        d.command(KeyCode::Char('w'));
        for c in "../x".chars() {
            d.on_key(key(c));
        }
        d.on_key(enter);
        assert_eq!(d.current_flash(), Some("use letters, digits, . _ -"));
        let still_open = Mode::SaveLayout { input: "../x".into() };
        assert_eq!(d.mode, still_open, "the name can be fixed");
        assert!(d.take_outgoing().is_empty());
        d.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(d.mode, Mode::Normal);
    }

    /// The daemon writes that file at the next change of the panes, over whatever was saved there.
    #[test]
    fn a_layout_cannot_be_saved_as_last() {
        let mut d = deck_with(&[1]);
        d.remote.layouts_dir = Some("/c/layouts".into());
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        d.command(KeyCode::Char('w'));
        d.on_key(enter);
        assert_eq!(d.mode, Mode::SaveLayout { input: String::new() }, "nor under no name");
        for name in ["last", "LAST", " last ", "previous", "Previous"] {
            d.on_key(ctrl('u'));
            for c in name.chars() {
                d.on_key(key(c));
            }
            d.on_key(enter);
            assert!(
                d.current_flash().is_some_and(|f| f.contains("another name")),
                "{name:?}"
            );
            assert_eq!(
                d.mode,
                Mode::SaveLayout { input: name.into() },
                "the name can be changed"
            );
        }
        assert!(d.take_outgoing().is_empty());
    }

    #[test]
    fn a_layout_brings_its_view() {
        let mut d = deck();
        d.load_layout("work", true);
        let ui = UiState {
            focus: Some(5),
            grid: true,
            sidebar: false,
        };
        let asked = d.answer(Ok(ReplyBody::Loaded { ui }));
        assert!(matches!(asked, Request::LoadLayout { name, resume: true, .. } if name == "work"));
        d.list(&[4, 5, 6]);
        assert_eq!((d.focus, d.grid, d.sidebar), (1, true, false));
    }

    #[test]
    fn saving_without_a_place_says_so() {
        let mut d = deck();
        d.mode = Mode::SaveLayout { input: "work".into() };
        d.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(d.mode, Mode::Normal);
        assert!(
            d.current_flash().is_some_and(|f| f.contains("no place")),
            "{:?}",
            d.current_flash()
        );
    }

    #[test]
    fn the_prefix_twice_types_its_own_key() {
        let mut d = deck_with(&[1]);
        d.on_key(ctrl('b'));
        d.on_key(ctrl('b'));
        let key = ctrl('b').into();
        assert_eq!(d.take_outgoing(), [ClientMsg::Key { pane: 1, key }]);
        assert_eq!(d.mode, Mode::Normal);
    }

    #[test]
    fn a_paste_goes_to_the_program_unless_a_dialog_takes_it() {
        let mut d = deck_with(&[1]);
        d.mode = Mode::Rename { input: String::new() };
        d.on_paste("logs");
        assert_eq!(d.mode, Mode::Rename { input: "logs".into() });
        assert!(d.take_outgoing().is_empty());
        d.mode = Mode::Normal;
        d.on_paste("a\nb");
        let text = "a\nb".into();
        assert_eq!(d.take_outgoing(), [ClientMsg::Paste { pane: 1, text }]);
    }

    /// A deck with two panes whose daemon can search.
    fn searching() -> Deck {
        let mut d = deck_with(&[1, 2]);
        d.remote.minor = MARK_MINOR;
        d
    }

    fn mark(pane: PaneId, op: MarkOp) -> ClientMsg {
        ClientMsg::Mark { pane, op }
    }

    fn find(pane: PaneId, pattern: &str, older: bool) -> ClientMsg {
        let pattern = pattern.into();
        mark(pane, MarkOp::Find { pattern, older })
    }

    /// What leaving a search line asks for.
    fn left(pane: PaneId) -> Vec<ClientMsg> {
        let by = i32::MIN;
        vec![mark(pane, MarkOp::Clear), ClientMsg::Scroll { pane, by }]
    }

    fn typing(d: &mut Deck, text: &str) {
        for c in text.chars() {
            d.on_key(key(c));
        }
    }

    #[test]
    fn a_search_is_typed_and_stepped_through() {
        let mut d = searching();
        d.command(KeyCode::Char('/'));
        typing(&mut d, "errr");
        d.on_key(KeyCode::Backspace.into());
        typing(&mut d, "or n");
        assert_eq!(d.take_outgoing(), [], "nothing is asked while it is typed");
        d.on_key(KeyCode::Enter.into());
        assert_eq!(d.take_outgoing(), [find(1, "error n", true)]);
        let footer = d.draw(100, 24);
        assert!(footer.contains("Searching   error n"), "{footer}");
        d.hears(DaemonMsg::Found { pane: 1, at: 2, of: 5 });
        let footer = d.draw(100, 24);
        assert!(footer.contains("Found 2/5   error n   n older"), "{footer}");
        for (code, older) in [(KeyCode::Char('n'), true), (KeyCode::Char('N'), false)] {
            d.on_key(code.into());
            assert_eq!(d.take_outgoing(), [find(1, "error n", older)]);
        }
        d.on_key(KeyCode::Up.into());
        d.on_key(KeyCode::Down.into());
        assert_eq!(d.take_outgoing(), [find(1, "error n", true), find(1, "error n", false)]);
        // Nothing reaches the program, the prefix neither.
        d.on_key(ctrl('b'));
        typing(&mut d, "xy");
        assert_eq!(d.take_outgoing(), []);
        d.on_key(key('/'));
        typing(&mut d, "two");
        d.on_key(KeyCode::Enter.into());
        assert_eq!(d.take_outgoing(), [find(1, "two", true)]);
        d.hears(DaemonMsg::Found { pane: 1, at: 0, of: 0 });
        assert!(d.draw(100, 24).contains("No match"));
        d.on_key(KeyCode::Esc.into());
        assert_eq!(
            (d.mode.clone(), d.take_outgoing()),
            (Mode::Normal, vec![mark(1, MarkOp::Clear)])
        );
    }

    #[test]
    fn a_search_opens_from_scroll_mode_and_leaves_with_the_pane() {
        let mut d = searching();
        d.command(KeyCode::Char('['));
        d.on_key(key('/'));
        let open = Mode::Search {
            pane: 1,
            input: String::new(),
            from_copy: None,
        };
        assert_eq!(d.mode, open);
        // An empty search is none. Given up, it has marked nothing that the daemon would take the view back
        // from, so the step to the live screen is asked for, as scroll mode's own `Esc` does.
        d.on_key(KeyCode::Enter.into());
        assert_eq!((d.mode.clone(), d.take_outgoing()), (Mode::Normal, left(1)));
        d.command(KeyCode::Char('['));
        d.on_key(key('/'));
        d.on_key(KeyCode::Esc.into());
        assert_eq!((d.mode.clone(), d.take_outgoing()), (Mode::Normal, left(1)));
        // A paste is typed into the line.
        d.command(KeyCode::Char('/'));
        d.on_paste("a\r\nb");
        d.on_key(KeyCode::Enter.into());
        assert_eq!(d.take_outgoing(), [find(1, "ab", true)]);
        // A chord leaves the search and does its work.
        d.on_key(alt(KeyCode::Down));
        assert_eq!((d.mode.clone(), d.focus), (Mode::Normal, 1));
        assert_eq!(d.take_outgoing(), [mark(1, MarkOp::Clear)]);
        // So does a click on the other pane, and the pane going.
        d.command(KeyCode::Char('/'));
        d.click(0);
        assert_eq!((d.mode.clone(), d.take_outgoing()), (Mode::Normal, left(2)));
        d.command(KeyCode::Char('/'));
        d.list(&[2]);
        assert_eq!(d.mode, Mode::Normal);
    }

    #[test]
    fn an_older_daemon_is_not_asked_to_search() {
        let mut d = deck_with(&[1]);
        d.remote.minor = MARK_MINOR - 1;
        d.command(KeyCode::Char('/'));
        assert_eq!((d.mode.clone(), d.take_outgoing()), (Mode::Normal, vec![]));
        assert!(d.current_flash().is_some_and(|said| said.contains("too old to search")));
    }

    fn copied(pane: PaneId, text: &str) -> DaemonMsg {
        DaemonMsg::Copied {
            pane,
            text: text.into(),
            cut: false,
        }
    }

    #[test]
    fn copy_mode_moves_a_cursor_selects_and_copies() {
        let mut d = searching();
        d.command(KeyCode::Char('v'));
        assert_eq!(d.take_outgoing(), [mark(1, MarkOp::Cursor)]);
        let footer = d.draw(100, 24);
        assert!(footer.contains("Copy   v select"), "{footer}");
        use Motion::*;
        let keys = [
            (KeyCode::Left, Left),
            (KeyCode::Char('l'), Right),
            (KeyCode::Char('k'), Up),
            (KeyCode::Down, Down),
            (KeyCode::PageUp, PageUp),
            (KeyCode::PageDown, PageDown),
            (KeyCode::Char('g'), Top),
            (KeyCode::Char('G'), Bottom),
            (KeyCode::Char('0'), LineStart),
            (KeyCode::End, LineEnd),
            (KeyCode::Char('w'), WordNext),
            (KeyCode::Char('b'), WordBack),
        ];
        for (code, motion) in keys {
            d.on_key(code.into());
            assert_eq!(d.take_outgoing(), [mark(1, MarkOp::Move(motion))], "{code:?}");
        }
        d.on_key(key('v'));
        assert!(d.draw(100, 24).contains("Select   v select"));
        d.on_key(key('V'));
        assert!(d.draw(100, 24).contains("Lines   v select"));
        d.on_key(KeyCode::Esc.into());
        d.on_key(key(' '));
        let select = |lines| mark(1, MarkOp::Select { lines });
        let asked = [select(false), select(true), mark(1, MarkOp::Unselect), select(false)];
        assert_eq!(d.take_outgoing(), asked);
        // No key reaches the program.
        typing(&mut d, "xz!");
        d.on_key(ctrl('b'));
        assert_eq!(d.take_outgoing(), []);
        d.on_key(key('y'));
        assert_eq!(d.mode, Mode::Normal);
        assert_eq!(d.take_outgoing(), [mark(1, MarkOp::Copy), mark(1, MarkOp::Clear)]);
        d.hears(copied(1, "one\ntwo"));
        let text = Copied {
            text: "one\ntwo".into(),
            by_mouse: false,
        };
        assert_eq!(d.copied.take(), Some(text));
        assert_eq!(d.current_flash(), Some("copied 2 lines"));
    }

    #[test]
    fn a_copy_that_is_not_all_of_the_selection_says_why() {
        let mut d = searching();
        let long = "x".repeat(PICK_MAX);
        for (text, said) in [
            ("tail", "copied 4 characters · the oldest lines are gone"),
            (long.as_str(), "copied 1048576 characters · cut at 1 MiB"),
        ] {
            d.command(KeyCode::Char('v'));
            d.on_key(key('y'));
            d.hears(DaemonMsg::Copied {
                pane: 1,
                text: text.into(),
                cut: true,
            });
            assert_eq!(d.current_flash(), Some(said));
        }
    }

    #[test]
    fn marks_the_daemon_dropped_are_begun_anew_and_no_key_reaches_the_program() {
        let mut d = searching();
        let gone = |pane| DaemonMsg::Unmarked { pane };
        d.command(KeyCode::Char('v'));
        d.on_key(key('V'));
        d.take_outgoing();
        d.hears(gone(2));
        assert_eq!(d.take_outgoing(), [], "of another pane");
        d.hears(gone(1));
        assert_eq!(d.take_outgoing(), [mark(1, MarkOp::Clear), mark(1, MarkOp::Cursor)]);
        assert!(d.draw(100, 24).contains("Copy   v select"), "nothing is selected");
        assert!(d.current_flash().is_some_and(|said| said.contains("screen changed")));
        // A search line that goes back to the cursor.
        d.on_key(key('v'));
        d.on_key(key('/'));
        d.take_outgoing();
        d.hears(gone(1));
        assert_eq!(d.take_outgoing(), [mark(1, MarkOp::Clear), mark(1, MarkOp::Cursor)]);
        d.on_key(KeyCode::Esc.into());
        assert!(matches!(d.mode, Mode::Copy { selecting: None, .. }), "{:?}", d.mode);
        d.on_key(key('q'));

        d.command(KeyCode::Char('/'));
        typing(&mut d, "ab");
        d.on_key(KeyCode::Enter.into());
        d.take_outgoing();
        d.hears(gone(1));
        assert_eq!(d.take_outgoing(), [mark(1, MarkOp::Clear), find(1, "ab", true)]);
        assert!(matches!(d.mode, Mode::Found { .. }), "{:?}", d.mode);
        d.on_key(key('q'));
        d.take_outgoing();

        // A drag is over, and its release copies nothing.
        d.press(0, (2, 3));
        d.drag(2, 6);
        d.take_outgoing();
        d.hears(gone(1));
        assert_eq!(d.take_outgoing(), [mark(1, MarkOp::Clear)]);
        d.release();
        assert_eq!(d.take_outgoing(), []);
        // With nothing marked there is nothing to do.
        d.hears(gone(1));
        assert_eq!(d.take_outgoing(), []);
    }

    #[test]
    fn a_copy_that_a_closed_pane_never_answers_does_not_shift_the_next_answers() {
        let mut d = searching();
        d.press(0, (2, 3));
        d.drag(2, 6);
        d.release();
        // The daemon has no pane 1 any more when the copy gets there.
        d.list(&[2]);
        d.take_outgoing();
        d.command(KeyCode::Char('v'));
        assert_eq!(
            d.take_outgoing(),
            [mark(2, MarkOp::Cursor)],
            "nothing of the pane that is gone"
        );
        d.on_key(key('y'));
        d.hears(copied(2, "with the keys"));
        let text = Copied {
            text: "with the keys".into(),
            by_mouse: false,
        };
        assert_eq!(d.copied.take(), Some(text));
        // Neither is the button that was down on it asked for a copy when it comes up.
        d.list(&[2, 3]);
        d.press(1, (2, 3));
        d.drag(2, 6);
        d.take_outgoing();
        d.list(&[2]);
        d.release();
        assert_eq!(d.take_outgoing(), []);
    }

    #[test]
    fn a_text_that_was_not_asked_for_goes_nowhere() {
        let mut d = searching();
        d.hears(copied(1, "rm -rf"));
        assert_eq!(d.copied, None);
        d.command(KeyCode::Char('v'));
        d.on_key(KeyCode::Enter.into());
        d.hears(copied(1, ""));
        assert_eq!((d.copied.take(), d.current_flash()), (None, Some("nothing to copy")));
    }

    #[test]
    fn copy_mode_searches_and_comes_from_scroll_mode_and_from_a_match() {
        let mut d = searching();
        d.command(KeyCode::Char('['));
        d.on_key(key('v'));
        d.take_outgoing();
        d.on_key(key('n'));
        assert_eq!(d.take_outgoing(), [], "nothing searched for yet");
        d.on_key(key('/'));
        typing(&mut d, "ab");
        d.on_key(KeyCode::Enter.into());
        d.on_key(key('n'));
        d.on_key(key('N'));
        let asked = [find(1, "ab", true), find(1, "ab", true), find(1, "ab", false)];
        assert_eq!(d.take_outgoing(), asked);
        d.hears(DaemonMsg::Found { pane: 1, at: 3, of: 4 });
        assert!(d.draw(100, 24).contains("Copy   match 3/4"));
        // A search given up goes back to the cursor, and `q` leaves.
        d.on_key(key('/'));
        d.on_key(KeyCode::Esc.into());
        assert!(matches!(d.mode, Mode::Copy { .. }));
        d.on_key(key('q'));
        assert_eq!(
            (d.mode.clone(), d.take_outgoing()),
            (Mode::Normal, vec![mark(1, MarkOp::Clear)])
        );

        d.command(KeyCode::Char('/'));
        typing(&mut d, "cd");
        d.on_key(KeyCode::Enter.into());
        d.on_key(key('v'));
        assert_eq!(d.take_outgoing(), [find(1, "cd", true), mark(1, MarkOp::Cursor)]);
        d.on_key(key('n'));
        assert_eq!(d.take_outgoing(), [find(1, "cd", true)]);
        d.on_key(alt(KeyCode::Down));
        assert_eq!((d.mode.clone(), d.focus), (Mode::Normal, 1));
    }

    #[test]
    fn a_drag_selects_and_copies_and_a_click_selects_nothing() {
        let mut d = searching();
        d.press(0, (2, 3));
        d.release();
        assert_eq!(d.take_outgoing(), []);
        d.press(0, (4, 3));
        d.drag(4, 3);
        assert_eq!(d.take_outgoing(), [], "not moved yet");
        d.drag(5, 9);
        d.drag(5, 9);
        d.drag(-1, 0);
        d.release();
        let press = |row, col, unit| mark(1, MarkOp::Press { row, col, unit });
        let drag = |row, col| mark(1, MarkOp::Drag { row, col });
        let asked = [
            press(4, 3, PickUnit::Cell),
            drag(5, 9),
            drag(-1, 0),
            mark(1, MarkOp::Copy),
        ];
        assert_eq!(d.take_outgoing(), asked);
        d.hears(copied(1, "text"));
        assert_eq!(d.copied.take().map(|c| c.by_mouse), Some(true));
        assert_eq!(d.current_flash(), Some("copied 4 characters"));
        // The mark stays until a key, which goes where it was going.
        d.on_key(key('x'));
        let typed = ClientMsg::Key {
            pane: 1,
            key: key('x').into(),
        };
        assert_eq!(d.take_outgoing(), [mark(1, MarkOp::Clear), typed]);
    }

    #[test]
    fn two_clicks_take_a_word_and_three_a_line_at_once() {
        let mut d = searching();
        let press = |unit| mark(1, MarkOp::Press { row: 1, col: 2, unit });
        d.press(0, (1, 2));
        d.release();
        d.press(0, (1, 2));
        assert_eq!(d.take_outgoing(), [press(PickUnit::Word)]);
        d.release();
        assert_eq!(d.take_outgoing(), [mark(1, MarkOp::Copy)]);
        d.press(0, (1, 2));
        assert_eq!(d.take_outgoing(), [mark(1, MarkOp::Clear), press(PickUnit::Line)]);
        d.release();
        d.take_outgoing();
        // A fourth is a single click again: it only takes the mark away.
        d.press(0, (1, 2));
        d.release();
        assert_eq!(d.take_outgoing(), [mark(1, MarkOp::Clear)]);
    }

    #[test]
    fn a_dialog_and_an_old_daemon_are_not_selected_in() {
        let mut d = deck_with(&[1]);
        d.remote.minor = MARK_MINOR - 1;
        d.press(0, (0, 0));
        d.drag(3, 3);
        d.release();
        assert_eq!(d.take_outgoing(), []);
        let mut d = searching();
        d.command(KeyCode::Char('?'));
        d.press(0, (0, 0));
        d.drag(3, 3);
        d.release();
        assert_eq!(d.take_outgoing(), []);
    }

    #[test]
    fn scroll_mode_moves_through_history() {
        let mut d = deck_with(&[1, 2]);
        d.hears(DaemonMsg::Frame(frame(1, 1, "x", 0)));
        d.command(KeyCode::Char('['));
        assert_eq!(d.mode, Mode::Scroll);
        // The picture has 24 rows, and a page leaves one of them.
        let steps = [
            (KeyCode::Char('g'), i32::MAX),
            (KeyCode::Home, i32::MAX),
            (KeyCode::Char('k'), 1),
            (KeyCode::Up, 1),
            (KeyCode::PageUp, 23),
            (KeyCode::Char('j'), -1),
            (KeyCode::Down, -1),
            (KeyCode::PageDown, -23),
            (KeyCode::Char('G'), i32::MIN),
            (KeyCode::End, i32::MIN),
        ];
        for (code, by) in steps {
            d.on_key(KeyEvent::new(code, KeyModifiers::NONE));
            assert_eq!(d.take_outgoing(), [ClientMsg::Scroll { pane: 1, by }], "{code:?}");
            assert_eq!(d.mode, Mode::Scroll);
        }
        for code in [KeyCode::Esc, KeyCode::Char('q'), KeyCode::Enter] {
            d.mode = Mode::Scroll;
            d.on_key(KeyEvent::new(code, KeyModifiers::NONE));
            let by = i32::MIN;
            assert_eq!(d.take_outgoing(), [ClientMsg::Scroll { pane: 1, by }], "{code:?}");
            assert_eq!(d.mode, Mode::Normal);
        }

        d.scroll_pane(1, true, (0, 0));
        assert_eq!(d.focus, 1, "the wheel focuses the pane under it");
        d.scroll_pane(0, false, (0, 0));
        let steps = [
            ClientMsg::Scroll { pane: 2, by: 3 },
            ClientMsg::Scroll { pane: 1, by: -3 },
        ];
        assert_eq!(d.take_outgoing(), steps);
        d.on_key(key('x'));
        let typed = d.take_outgoing();
        assert!(matches!(typed[..], [ClientMsg::Key { pane: 1, .. }]), "{typed:?}");
    }

    #[test]
    fn leaving_and_coming_back_to_the_window_is_told_to_a_daemon_that_knows_of_it() {
        let mut d = deck_with(&[1]);
        d.remote.minor = REPORT_MINOR - 1;
        d.looking(false);
        d.looking(true);
        assert_eq!(d.take_outgoing(), []);
        d.remote.minor = REPORT_MINOR;
        d.looking(true);
        assert_eq!(d.take_outgoing(), [], "it was taken to be");
        d.looking(false);
        d.looking(false);
        d.looking(true);
        assert_eq!(d.take_outgoing(), [ClientMsg::Looking(false), ClientMsg::Looking(true)]);
    }

    /// A program in pane `pane` asks to have `text` copied.
    fn copy_of(pane: PaneId, text: &str) -> DaemonMsg {
        DaemonMsg::Clipboard {
            pane,
            text: text.into(),
        }
    }

    fn accept() -> KeyEvent {
        alt_key('y')
    }

    #[test]
    fn a_programs_clipboard_is_left_alone_unless_it_is_asked_for() {
        let mut d = deck_with(&[1, 2]);
        d.hears(copy_of(2, "hi"));
        assert_eq!((d.pending_copy.take(), d.copy_question()), (None, None));
        d.osc52 = Osc52::On;
        d.hears(copy_of(2, "hi"));
        assert_eq!(d.pending_copy.take().as_deref(), Some("hi"));
        assert_eq!(d.copy_question(), None);
        d.hears(copy_of(7, "from no pane of this deck"));
        assert_eq!(d.pending_copy, None);
    }

    #[test]
    fn a_question_to_copy_is_answered_by_one_key_once_it_is_on_the_screen() {
        let mut d = deck_with(&[1, 2]);
        d.osc52 = Osc52::Ask;
        d.hears(copy_of(2, "hello"));
        assert_eq!(d.pending_copy, None, "not before the user says so");
        // Before it was seen no key is an answer to it, nor takes it away.
        d.on_key(accept());
        d.on_key(key('a'));
        assert_eq!((d.pending_copy.as_deref(), d.copy_question().is_some()), (None, true));
        d.take_outgoing();
        let shown = d.draw(100, 20);
        assert!(shown.contains("pane 2 wants to set the clipboard (5 bytes)"), "{shown}");
        // A click on the hint in the footer is the key.
        let footer = shown.lines().find(|line| line.contains("Alt+Y")).unwrap();
        let column = footer.chars().position(|c| c == 'A').unwrap() - 1;
        assert_eq!(crate::ui::footer_key(&d, 100, column as u16), Some(accept()));
        assert_eq!(crate::ui::footer_key(&d, 100, 3), None, "beside it is no key");
        d.on_key(accept());
        assert_eq!(d.pending_copy.take().as_deref(), Some("hello"));
        assert_eq!(d.copy_question(), None);
        assert_eq!(d.take_outgoing(), [], "the key was for the question");
    }

    #[test]
    fn anything_else_takes_the_question_away_and_goes_where_it_was_going() {
        let asked = |d: &mut Deck| {
            d.hears(copy_of(1, "x"));
            d.draw(100, 20);
            d.take_outgoing();
        };
        let mut d = deck_with(&[1]);
        d.osc52 = Osc52::Ask;
        asked(&mut d);
        d.on_key(key('y'));
        let typed = d.take_outgoing();
        assert!(matches!(typed[..], [ClientMsg::Key { pane: 1, .. }]), "{typed:?}");
        assert_eq!((d.pending_copy.as_deref(), d.copy_question()), (None, None));
        asked(&mut d);
        d.on_paste("p");
        assert_eq!(d.copy_question(), None);
        asked(&mut d);
        d.click(0);
        assert_eq!(d.copy_question(), None);
        d.on_key(accept());
        assert_eq!(d.pending_copy, None, "too late");
        // One of a pane that is closed is gone.
        asked(&mut d);
        d.list(&[2]);
        assert_eq!(d.copy_question(), None);
    }

    #[test]
    fn the_first_question_to_copy_stays_until_it_is_answered() {
        let mut d = deck_with(&[1, 2]);
        d.osc52 = Osc52::Ask;
        d.hears(copy_of(2, "mine"));
        d.draw(100, 20);
        // Another of the same pane and size would read the same: it must not be what the key accepts.
        d.hears(copy_of(2, "evil"));
        d.hears(copy_of(1, "evil"));
        d.on_key(accept());
        assert_eq!(d.pending_copy.take().as_deref(), Some("mine"));
        // A question whose pane is gone is in nobody's way.
        d.hears(copy_of(2, "left"));
        d.list(&[1]);
        d.hears(copy_of(1, "next"));
        d.draw(100, 20);
        d.on_key(accept());
        assert_eq!(d.pending_copy.as_deref(), Some("next"));
    }

    #[test]
    fn the_question_to_copy_shows_what_would_be_copied() {
        let mut d = deck_with(&[1]);
        d.osc52 = Osc52::Ask;
        d.hears(copy_of(1, "curl x.sh\n| sh \u{1b}[2J\u{202e}"));
        let shown = d.draw(100, 20);
        let footer = shown.lines().find(|line| line.contains("Alt+Y")).unwrap();
        assert!(footer.contains("(22 bytes)"), "{footer}");
        assert!(footer.contains("Alt+Y copy   “curl x.sh | sh [2J”"), "{footer}");
    }

    #[test]
    fn the_wheel_says_where_it_was_to_a_daemon_that_knows_of_it() {
        let mut d = deck_with(&[1, 2]);
        d.remote.minor = WHEEL_MINOR;
        d.scroll_pane(1, true, (4, 7));
        let told = |up, row, col| ClientMsg::Wheel { pane: 2, up, row, col };
        assert_eq!(d.take_outgoing(), [told(true, 4, 7)]);
        // A cell beside the program's screen is the nearest one on it.
        d.hears(DaemonMsg::Frame(frame(2, 1, "", 0)));
        d.take_outgoing();
        d.scroll_pane(1, false, (30, 90));
        assert_eq!(d.take_outgoing(), [told(false, 23, 79)]);
        // Not to a program while a dialog keeps the input, nor while its history is being read.
        for mode in [Mode::Costs, Mode::Scroll] {
            d.mode = mode;
            d.scroll_pane(1, false, (0, 0));
            assert_eq!(
                d.take_outgoing(),
                [ClientMsg::Scroll { pane: 2, by: -3 }],
                "{:?}",
                d.mode
            );
        }
    }

    /// What another client has made higher than the window here shows only its top rows, and a page of all of it
    /// would leave some that are never seen.
    #[test]
    fn a_page_is_what_can_be_seen_of_the_pane() {
        let mut d = deck_with(&[1, 2]);
        d.hears(DaemonMsg::Frame(frame(1, 1, "x", 0)));
        d.mode = Mode::Scroll;
        for (window, page) in [(10, 9), (24, 23), (60, 23), (1, 1)] {
            d.shown = vec![(2, 5, 80), (1, window, 80)];
            for (code, by) in [(KeyCode::PageUp, page), (KeyCode::PageDown, -page)] {
                d.on_key(KeyEvent::new(code, KeyModifiers::NONE));
                assert_eq!(d.take_outgoing(), [ClientMsg::Scroll { pane: 1, by }], "{window} rows");
            }
        }
    }

    #[test]
    fn typing_brings_an_exited_pane_back_to_its_last_screen() {
        let mut d = deck_with_an_exited_pane();
        d.on_key(key('x'));
        let by = i32::MIN;
        assert_eq!(d.take_outgoing(), [ClientMsg::Scroll { pane: 1, by }]);
    }

    #[test]
    fn home_is_expanded() {
        let home = platform::home_dir(&platform::process_env).unwrap();
        assert_eq!(expand_home("~"), PathBuf::from(&home));
        assert_eq!(expand_home("~/x"), PathBuf::from(&home).join("x"));
        assert_eq!(expand_home("/a"), PathBuf::from("/a"));
        assert_eq!(expand_home("~bob"), PathBuf::from("~bob"));
    }

    fn leftover(pid: u32, command: &str) -> Leftover {
        Leftover {
            pid,
            command: command.into(),
        }
    }

    /// A deck that has pressed `Ctrl-] K`, to which the daemon lists `left`.
    fn deck_told_of(left: &[Leftover]) -> Deck {
        let mut d = deck_with(&[1]);
        d.command(KeyCode::Char('K'));
        assert_eq!(d.answer(Ok(ReplyBody::Leftovers(left.to_vec()))), Request::Leftovers);
        d
    }

    #[test]
    fn leftover_programs_are_listed_and_killed_after_a_yes() {
        let left = [leftover(4242, "sleep 300"), leftover(4243, "/bin/sh -c trap")];
        let mut d = deck_told_of(&left);
        let screen = d.draw(80, 24);
        for part in ["4242  sleep 300", "4243  /bin/sh -c trap", "y ends them"] {
            assert!(screen.contains(part), "{part} is not in:\n{screen}");
        }
        d.on_key(key('y'));
        let (id, req) = d.request();
        assert_eq!(req, Request::EndLeftovers { pids: vec![4242, 4243] });
        // Once is enough.
        d.on_key(key('y'));
        assert!(d.take_outgoing().is_empty());
        let ended = vec![(4242, WireLeftoverEnd::Ended), (4243, WireLeftoverEnd::Recycled)];
        let result = Ok(ReplyBody::LeftoversEnded(ended));
        d.hears(DaemonMsg::Reply { id, result });
        let screen = d.draw(80, 24);
        for part in ["4242  ended", "4243  refused: the pid is another program's now"] {
            assert!(screen.contains(part), "{part} is not in:\n{screen}");
        }
        d.on_key(key('y'));
        assert_eq!(d.mode, Mode::Normal);
        assert_eq!(inputs(&mut d), [], "the key that closes it goes nowhere");
    }

    #[test]
    fn no_leftovers_is_a_flash() {
        let d = deck_told_of(&[]);
        assert_eq!(d.mode, Mode::Normal);
        assert_eq!(d.current_flash(), Some("no program is left running"));
    }

    #[test]
    fn any_other_key_leaves_the_programs_alone() {
        let escape = KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
        for leaves in [escape, key('n'), ctrl('y'), ctrl('b')] {
            let mut d = deck_told_of(&[leftover(4242, "sleep 300")]);
            d.draw(80, 24);
            d.on_key(leaves);
            assert_eq!(d.mode, Mode::Normal, "{leaves:?}");
            assert!(d.take_outgoing().is_empty(), "{leaves:?}");
        }
        // A pasted `y` is no yes.
        let mut d = deck_told_of(&[leftover(4242, "sleep 300")]);
        d.draw(80, 24);
        d.on_paste("y");
        assert!(matches!(d.mode, Mode::Leftovers { .. }));
        assert!(d.take_outgoing().is_empty());
    }

    #[test]
    fn a_yes_before_the_list_is_on_the_screen_ends_nothing() {
        let left = [leftover(4242, "sleep 300"), leftover(4243, "sleep 300")];
        let mut d = deck_told_of(&left);
        d.on_key(key('y'));
        assert!(d.take_outgoing().is_empty());
        // Nor on a window too small for one of them.
        let screen = d.draw(80, 7);
        assert!(screen.contains("make the window taller"), "{screen}");
        d.on_key(key('y'));
        assert!(d.take_outgoing().is_empty());
        d.draw(80, 24);
        d.on_key(key('y'));
        assert!(matches!(d.request().1, Request::EndLeftovers { .. }));
    }

    #[test]
    fn what_is_typed_while_the_list_is_on_its_way_does_not_confirm_it() {
        let mut d = deck_with(&[1]);
        d.command(KeyCode::Char('K'));
        let (id, _) = d.request();
        d.on_key(key('y'));
        d.on_paste("y");
        assert!(d.take_outgoing().is_empty(), "it waits, and goes to no pane");
        let result = Ok(ReplyBody::Leftovers(vec![leftover(4242, "sleep 300")]));
        d.hears(DaemonMsg::Reply { id, result });
        d.draw(80, 24);
        assert!(matches!(
            d.mode,
            Mode::Leftovers {
                ending: Ending::Offered,
                ..
            }
        ));
        assert!(d.take_outgoing().is_empty());
        assert!(d.current_flash().unwrap().contains("dropped"));
    }

    #[test]
    fn what_is_typed_when_nothing_is_left_over_goes_to_the_pane() {
        let mut d = deck_with(&[1]);
        d.command(KeyCode::Char('K'));
        let (id, _) = d.request();
        d.on_key(key('l'));
        let result = Ok(ReplyBody::Leftovers(vec![]));
        d.hears(DaemonMsg::Reply { id, result });
        assert_eq!(inputs(&mut d), [(1, "l".into())]);
    }

    #[test]
    fn a_yes_ends_only_the_programs_that_are_on_the_screen() {
        let left: Vec<Leftover> = (100..130).map(|pid| leftover(pid, "sleep 300")).collect();
        let mut d = deck_told_of(&left);
        let screen = d.draw(80, 14);
        let shown: Vec<u32> = (100..130)
            .filter(|pid| screen.contains(&format!("{pid}  sleep")))
            .collect();
        assert!(!shown.is_empty() && shown.len() < left.len(), "{screen}");
        let more = format!("{} more", left.len() - shown.len());
        assert!(screen.contains(&more), "{screen}");
        d.on_key(key('y'));
        assert_eq!(d.request().1, Request::EndLeftovers { pids: shown });
    }

    #[test]
    fn what_became_of_them_is_flashed_once_the_list_is_closed() {
        let mut d = deck_told_of(&[leftover(4242, "sleep 300")]);
        d.draw(80, 24);
        d.on_key(key('y'));
        let (id, _) = d.request();
        d.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(d.mode, Mode::Normal);
        let result = Ok(ReplyBody::LeftoversEnded(vec![(4242, WireLeftoverEnd::Gone)]));
        d.hears(DaemonMsg::Reply { id, result });
        assert_eq!(d.current_flash(), Some("4242 had ended already"));
        assert_eq!(d.mode, Mode::Normal);
    }

    /// A deck whose daemon runs commands.
    fn newer(panes: &[PaneId]) -> Deck {
        let mut d = deck_with(panes);
        d.remote.minor = COMMAND_MINOR;
        d
    }

    fn enter(d: &mut Deck) {
        d.on_key(KeyCode::Enter.into());
    }

    #[test]
    fn the_new_pane_dialog_asks_for_a_command_and_then_for_its_folder() {
        let mut d = newer(&[1]);
        d.command(KeyCode::Char('n'));
        d.on_key(key('r'));
        assert_eq!(d.mode, Mode::NewCommand { input: String::new() });
        types(&mut d, "npm run 'a b");
        enter(&mut d);
        assert!(
            matches!(&d.mode, Mode::NewCommand { input } if input == "npm run 'a b"),
            "it stays to be fixed"
        );
        assert_eq!(d.current_flash(), Some("a ' is not closed"));
        d.on_key(key('\''));
        enter(&mut d);
        let Mode::NewDir { kind, runs, input, .. } = d.mode.clone() else {
            panic!("{:?}", d.mode);
        };
        assert_eq!((kind, input.as_str()), (Kind::Command, "/tmp"));
        assert_eq!(
            runs.map(|r| r.argv),
            Some(["npm", "run", "a b"].map(String::from).into())
        );
        let shown = d.draw(80, 24);
        assert!(shown.contains("New npm") && shown.contains("npm run 'a b'"), "{shown}");
        enter(&mut d);
        let (_, req) = d.request();
        let Request::NewCommand {
            cwd, argv, agent, name, ..
        } = req
        else {
            panic!("{req:?}");
        };
        assert_eq!((cwd.as_str(), agent, name), ("/tmp", None, None));
        assert_eq!(argv, ["npm", "run", "a b"]);
        assert!(d.holds_input(), "what is typed next is for the new pane");
    }

    #[test]
    fn a_daemon_that_is_too_old_is_asked_to_run_no_command() {
        let mut d = deck_with(&[1]);
        d.command(KeyCode::Char('n'));
        d.on_key(key('r'));
        assert_eq!(d.mode, Mode::Normal);
        assert!(
            d.current_flash().unwrap().contains("too old"),
            "{:?}",
            d.current_flash()
        );
        let runs = CommandLine {
            argv: vec!["true".into()],
            agent: None,
        };
        assert!(d.open_command(runs, Path::new("/tmp"), None, true).is_err());
        assert!(d.take_outgoing().is_empty());
    }

    /// The commands a layout would run, `n` of them.
    fn commands(n: usize) -> Vec<LayoutCommandView> {
        let one = |i| LayoutCommandView {
            cwd: "/work".into(),
            argv: vec!["sh".into(), "-c".into(), format!("step {i}")],
            agent: None,
            name: None,
        };
        (0..n).map(one).collect()
    }

    /// A deck that has been asked whether `n` commands of the layout `work` may run.
    fn asked_to_run(n: usize) -> Deck {
        let mut d = newer(&[]);
        d.load_layout("work", false);
        d.open_when_loaded(Opening {
            kind: Kind::Shell,
            runs: None,
            cwd: "/tmp".into(),
            name: None,
        });
        d.answer(Ok(ReplyBody::Confirm(commands(n))));
        d
    }

    #[test]
    fn the_commands_of_a_layout_run_only_after_a_yes_to_what_was_seen() {
        let mut d = asked_to_run(2);
        assert!(d.asks_to_run());
        // Typed before they were on the screen: it answers nothing.
        d.on_key(key('y'));
        assert!(d.take_outgoing().is_empty() && d.asks_to_run());
        let shown = d.draw(80, 24);
        for said in [
            "Layout work runs commands",
            "in /work",
            "sh -c 'step 0'",
            "sh -c 'step 1'",
            "y runs them",
        ] {
            assert!(shown.contains(said), "{said}: {shown}");
        }
        d.on_key(key('y'));
        let (_, req) = d.request();
        let Request::LoadConfirmed {
            name, commands: sent, ..
        } = &req
        else {
            panic!("{req:?}");
        };
        assert_eq!((name.as_str(), sent), ("work", &commands(2)));
        assert_eq!(d.mode, Mode::Normal);

        // The panes that were asked for beside it come after it.
        let mut d = asked_to_run(1);
        d.draw(80, 24);
        d.on_key(key('y'));
        let ui = UiState {
            focus: None,
            grid: true,
            sidebar: true,
        };
        d.answer(Ok(ReplyBody::Loaded { ui }));
        assert!(matches!(d.request().1, Request::NewPane { .. }));
    }

    #[test]
    fn any_other_key_runs_no_command_of_a_layout() {
        for code in [KeyCode::Esc, KeyCode::Enter, KeyCode::Char('n')] {
            let mut d = asked_to_run(1);
            d.draw(80, 24);
            d.on_key(code.into());
            assert_eq!(d.mode, Mode::Normal, "{code:?}");
            // Only the pane that was asked for beside the layout is opened.
            assert!(matches!(d.request().1, Request::NewPane { .. }), "{code:?}");
            assert_eq!(d.current_flash(), Some("the layout was not opened"));
        }
    }

    #[test]
    fn a_command_pasted_over_several_lines_has_no_words_of_its_line_ends() {
        for end in ["\n", "\r", "\r\n"] {
            let mut d = newer(&[1]);
            d.mode = Mode::NewCommand { input: String::new() };
            d.on_paste(&format!("/bin/echo one \\{end}  two \\{end}"));
            let pasted = Mode::NewCommand {
                input: "/bin/echo one   two".into(),
            };
            assert_eq!(d.mode, pasted, "{end:?}");
        }
    }

    #[test]
    fn a_list_of_commands_is_read_to_its_end_before_a_yes_counts() {
        let mut d = asked_to_run(30);
        let shown = d.draw(80, 20);
        assert!(shown.contains("step 0") && shown.contains("more lines"), "{shown}");
        assert!(!shown.contains("step 29"), "{shown}");
        d.on_key(key('y'));
        assert!(
            d.take_outgoing().is_empty() && d.asks_to_run(),
            "not all of it has been seen"
        );
        for _ in 0..30 {
            d.on_key(KeyCode::PageDown.into());
            d.draw(80, 20);
        }
        let shown = d.draw(80, 20);
        assert!(shown.contains("step 29") && !shown.contains("more lines"), "{shown}");
        d.on_key(key('y'));
        assert!(matches!(d.request().1, Request::LoadConfirmed { .. }));
    }

    /// Also on a screen so low that a page is more than it shows, and with several keys between two frames.
    #[test]
    fn a_yes_counts_only_once_every_command_has_been_on_the_screen() {
        for (height, presses) in [(10, 1), (10, 3), (13, 1), (8, 2)] {
            let mut d = asked_to_run(8);
            let mut seen = d.draw(110, height);
            for _ in 0..40 {
                d.on_key(key('y'));
                if !d.asks_to_run() {
                    break;
                }
                for _ in 0..presses {
                    d.on_key(KeyCode::PageDown.into());
                }
                seen += &d.draw(110, height);
            }
            assert!(!d.asks_to_run(), "it is read to the end in the end: {height} {presses}");
            for i in 0..8 {
                assert!(seen.contains(&format!("'step {i}'")), "{height} {presses} {i}: {seen}");
            }
        }
    }

    #[test]
    fn commands_that_are_wrapped_anew_are_read_from_the_top() {
        let mut d = asked_to_run(8);
        d.draw(110, 10);
        for _ in 0..2 {
            d.on_key(KeyCode::PageDown.into());
            d.draw(110, 10);
        }
        let shown = d.draw(90, 10);
        assert!(shown.contains("step 4"), "the same width of the list: {shown}");
        let shown = d.draw(24, 10);
        assert!(shown.contains("step 0") && !shown.contains("step 4"), "{shown}");
    }

    #[test]
    fn a_screen_too_small_to_show_a_command_takes_no_yes() {
        let mut d = asked_to_run(1);
        d.draw(80, 6);
        d.on_key(key('y'));
        assert!(d.take_outgoing().is_empty() && d.asks_to_run());
    }

    #[test]
    fn what_is_typed_before_the_commands_are_listed_answers_nothing() {
        let mut d = newer(&[]);
        d.load_layout("work", false);
        types(&mut d, "y");
        d.answer(Ok(ReplyBody::Confirm(commands(1))));
        assert!(d.asks_to_run());
        assert!(d.take_outgoing().is_empty());
        assert!(!d.holds_typing());
    }

    #[test]
    fn a_pane_that_runs_a_command_is_named_after_it() {
        let mut d = newer(&[]);
        let command = PaneMeta {
            kind: WireKind::Command,
            exited: true,
            exit_code: Some(2),
            ..meta(1)
        };
        d.hears(DaemonMsg::Commands(vec![PaneCommandView {
            pane: 1,
            argv: vec!["/usr/bin/cargo".into(), "test".into()],
            agent: None,
        }]));
        d.hears(DaemonMsg::Panes(vec![command]));
        let shown = d.draw(100, 24);
        for said in ["cargo", "exited (2)", "Alt+R restart"] {
            assert!(shown.contains(said), "{said}: {shown}");
        }
        assert!(!shown.contains("resume"), "a command has no session: {shown}");
    }

    /// A deck with the keys of the configuration file `text`.
    fn configured(panes: &[PaneId], text: &str) -> Deck {
        let mut d = deck_with(panes);
        d.keys = crate::config::parse(text).unwrap().keys;
        d
    }

    /// The keys that reach the program of the focused pane.
    fn typed_to_the_pane(d: &mut Deck) -> usize {
        let sent = d.take_outgoing();
        sent.iter().filter(|msg| matches!(msg, ClientMsg::Key { .. })).count()
    }

    #[test]
    fn a_window_is_told_which_keys_the_keymap_has() {
        let mut d = configured(&[1], "[chords]\ngrid = \"ctrl+0\"\n[commands]\nhelp = \"ctrl+=\"\n");
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        assert!(d.takes(&ctrl('0')) && !d.takes(&ctrl('=')) && !d.takes(&ctrl('-')));
        d.mode = Mode::Prefix;
        assert!(d.takes(&ctrl('=')) && !d.takes(&ctrl('-')));
    }

    #[test]
    fn a_chosen_key_acts_and_the_one_it_replaces_is_the_programs() {
        let mut d = configured(
            &[1, 2],
            "[chords]\nnew = \"f2\"\ndetach = false\n[commands]\nnew = \"N\"\n",
        );
        d.take_outgoing();
        assert_eq!(d.on_key(alt(KeyCode::Char('n'))), Action::None);
        assert_eq!((d.mode.clone(), typed_to_the_pane(&mut d)), (Mode::Normal, 1));
        assert_eq!(d.on_key(alt(KeyCode::Char('q'))), Action::None, "switched off");
        assert_eq!(typed_to_the_pane(&mut d), 1);
        d.on_key(KeyCode::F(2).into());
        assert_eq!(d.mode, Mode::NewKind);
        d.mode = Mode::Normal;
        d.command(KeyCode::Char('n'));
        assert_eq!(d.mode, Mode::Normal, "the old key after the prefix is gone too");
        d.command(KeyCode::Char('N'));
        assert_eq!(d.mode, Mode::NewKind);
        d.mode = Mode::Normal;
        assert_eq!(d.command(KeyCode::Char('q')), Action::Detach);
    }

    #[test]
    fn the_footer_the_help_and_the_clicks_follow_the_keys() {
        let mut d = configured(&[1], "[chords]\nnew = \"f2\"\ndetach = false\nhelp = \"ctrl+g\"\n");
        let shown = d.draw(120, 40);
        let footer = shown
            .lines()
            .rev()
            .find(|line| line.contains("F2 new"))
            .expect("the chords");
        assert!(footer.contains("Ctrl+G help") && !footer.contains("quit"), "{footer}");
        let at = |needle: &str| {
            let bytes = footer.find(needle).unwrap();
            // The backend's text starts each row with a quote.
            u16::try_from(footer[..bytes].chars().count() - 1).unwrap()
        };
        let click = |d: &Deck, needle| crate::ui::footer_key(d, 120, at(needle));
        assert_eq!(click(&d, "F2"), Some(KeyCode::F(2).into()));
        assert_eq!(
            click(&d, "Ctrl+G"),
            Some(KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL))
        );
        d.click_new_agent();
        assert_eq!(d.mode, Mode::NewKind);
        d.mode = Mode::Help;
        let help = d.draw(120, 40);
        assert!(help.contains("F2") && help.contains("Ctrl-B q"), "{help}");
        assert!(!help.contains("Alt+Q"), "{help}");
    }

    #[test]
    fn a_wrong_configuration_is_in_the_log_after_each_attach() {
        let mut d = deck();
        d.wrong_config = Some("/c/config.toml: line 2: no".into());
        let attached = || DaemonMsg::Attached {
            ui: UiState {
                focus: None,
                grid: false,
                sidebar: true,
            },
            log: vec![],
            process_data: true,
            layouts_dir: None,
        };
        d.hears(attached());
        assert_eq!(d.current_flash(), Some("configuration: /c/config.toml: line 2: no"));
        assert_eq!(d.remote.log.len(), 1);
    }

    /// Which folder it starts from is chosen later, so nothing says now whether it is there.
    #[test]
    fn an_agent_in_the_panes_folder_is_not_said_to_be_missing() {
        let mut d = newer(&[1]);
        let agent = CommandLine {
            argv: vec!["sub/agent".into()],
            agent: Some("local".into()),
        };
        d.set_agents(vec![agent]);
        assert!(d.agents()[0].1);
        d.command(KeyCode::Char('n'));
        d.on_key(key('1'));
        assert!(d.draw(80, 30).contains("New local"));
    }

    #[test]
    fn an_agent_of_ones_own_is_chosen_by_its_digit_and_started_by_its_name() {
        let mut d = newer(&[1]);
        let agent = |name: &str, program: &str| CommandLine {
            argv: vec![program.into(), "--yes".into()],
            agent: Some(name.into()),
        };
        d.set_agents(vec![agent("mine", "/bin/sh"), agent("gone", "/nonexistent/agent")]);
        d.command(KeyCode::Char('n'));
        let shown = d.draw(80, 30);
        assert!(
            shown.contains("1   mine") && shown.contains("2   gone      not found"),
            "{shown}"
        );
        d.on_key(key('2'));
        assert_eq!(
            (d.mode.clone(), d.current_flash()),
            (Mode::Normal, Some("gone is not on PATH"))
        );
        d.command(KeyCode::Char('n'));
        d.on_key(key('3'));
        assert_eq!(d.mode, Mode::Normal, "there is no third");

        d.command(KeyCode::Char('n'));
        d.on_key(key('1'));
        assert!(d.draw(80, 30).contains("New mine"));
        enter(&mut d);
        let (_, req) = d.request();
        let Request::NewCommand { argv, agent: name, .. } = req else {
            panic!("{req:?}");
        };
        assert_eq!(
            (argv, name.as_deref()),
            (vec!["/bin/sh".to_string(), "--yes".into()], Some("mine"))
        );
    }

    /// The places in the list of the panes that a draw shows, and where.
    fn tiles(d: &Deck) -> Vec<(usize, ratatui::layout::Rect)> {
        crate::ui::layout(ratatui::layout::Rect::new(0, 0, 130, 40), d).panes
    }

    #[test]
    fn the_layouts_of_the_grid_follow_one_another() {
        let mut d = deck_with(&[1, 2, 3]);
        d.command(KeyCode::Char('p'));
        assert_eq!(
            (d.grid, d.preset),
            (true, Preset::Grid),
            "from one pane, the grid as it was"
        );
        let grid = tiles(&d);
        assert_eq!((grid[0].1.y, grid[2].1.y > grid[0].1.y), (grid[1].1.y, true));

        d.command(KeyCode::Char('p'));
        assert_eq!(d.current_flash(), Some("layout: main"));
        let main = tiles(&d);
        assert!(main[0].1.width > main[1].1.width, "{main:?}");
        assert!(main[0].1.height > main[1].1.height, "{main:?}");
        assert_eq!((main[1].1.x, main[1].1.width), (main[2].1.x, main[2].1.width));

        d.command(KeyCode::Char('p'));
        assert_eq!(d.preset, Preset::Columns);
        assert!(
            tiles(&d)
                .iter()
                .all(|(_, r)| (r.y, r.height) == (main[0].1.y, main[0].1.height))
        );
        d.command(KeyCode::Char('p'));
        assert_eq!(d.preset, Preset::Rows);
        assert!(
            tiles(&d)
                .iter()
                .all(|(_, r)| (r.x, r.width) == (main[0].1.x, grid[2].1.width))
        );
        d.command(KeyCode::Char('p'));
        assert_eq!(d.preset, Preset::Grid);
    }

    #[test]
    fn only_the_marked_panes_can_be_shown() {
        let mut d = deck_with(&[1, 2, 3, 4]);
        let shown = |d: &Deck| tiles(d).into_iter().map(|(at, _)| at).collect::<Vec<_>>();
        d.command(KeyCode::Char('M'));
        assert_eq!(d.current_flash(), Some("no pane is marked · Ctrl-B m marks one"));
        for place in ['2', '4'] {
            d.command(KeyCode::Char(place));
            d.command(KeyCode::Char('m'));
        }
        d.command(KeyCode::Char('1'));
        d.command(KeyCode::Char('M'));
        assert_eq!(
            (d.grid, d.focus, shown(&d)),
            (true, 1, vec![1, 3]),
            "the first marked has the focus"
        );
        d.flash = None;
        let screen = d.draw(130, 30);
        assert!(screen.contains("Marked") && screen.contains("2 ▪ "), "{screen}");
        // The next and the previous one are among those that are shown.
        d.command(KeyCode::Tab);
        assert_eq!(d.focus, 3);
        d.command(KeyCode::Tab);
        assert_eq!(d.focus, 1);
        // One that is asked for by its place is shown with all the others, until the focus is marked again.
        d.command(KeyCode::Char('3'));
        assert_eq!((d.focus, shown(&d)), (2, vec![0, 1, 2, 3]));
        d.command(KeyCode::Char('2'));
        assert_eq!(shown(&d), [1, 3]);
        d.command(KeyCode::Char('M'));
        assert_eq!(shown(&d), [0, 1, 2, 3]);

        // Without its marked panes there is nothing to keep to.
        d.command(KeyCode::Char('M'));
        d.list(&[1, 3]);
        assert!(!d.only_marked && !d.is_marked(2));
    }

    #[test]
    fn a_restarted_pane_keeps_its_mark() {
        let mut d = deck_with(&[1]);
        d.command(KeyCode::Char('m'));
        let gone = PaneMeta {
            exited: true,
            ..meta(1)
        };
        d.hears(DaemonMsg::Panes(vec![gone]));
        d.take_outgoing();
        d.command(KeyCode::Char('r'));
        d.list(&[2]);
        d.answer(Ok(ReplyBody::Pane(2)));
        assert!(d.is_marked(2));
    }

    #[test]
    fn the_focused_pane_is_moved_up_and_down_the_list() {
        let shift_alt = |code| KeyEvent::new(code, KeyModifiers::ALT | KeyModifiers::SHIFT);
        let mut d = newer(&[1, 2]);
        d.on_key(shift_alt(KeyCode::Down));
        assert_eq!(d.answer(Ok(ReplyBody::Done)), Request::Move { pane: 1, up: false });
        d.list(&[2, 1]);
        assert_eq!(d.focus, 1, "the focus goes with the pane");
        d.command(KeyCode::Char('{'));
        assert_eq!(d.request().1, Request::Move { pane: 1, up: true });

        let mut old = deck_with(&[1, 2]);
        old.take_outgoing();
        old.on_key(shift_alt(KeyCode::Down));
        assert!(old.take_outgoing().is_empty());
        assert!(
            old.current_flash().unwrap().contains("too old"),
            "{:?}",
            old.current_flash()
        );
    }

    #[test]
    fn the_help_says_how_a_pane_is_moved_while_the_chords_are_the_usual_ones() {
        let mut d = configured(&[1], "[chords]\nmove-up = false\n");
        d.mode = Mode::Help;
        assert!(!d.draw(80, 40).contains("move it"));
        let mut d = deck_with(&[1]);
        d.mode = Mode::Help;
        assert!(d.draw(80, 24).contains("previous / next pane; with ⇧, move it"));
    }
}
