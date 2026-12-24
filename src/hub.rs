//! The daemon's state (spec §4.1): every pane, what the stats thread last found, the ledger, the
//! alert log, the context warnings and the limits. Nothing here knows of a terminal or of what a
//! client shows. What a client has to react to comes out as a [`HubEvent`], and a pane is named by
//! its id: an index is stale as soon as somebody else closes a pane.
//!
//! **Locking.** The daemon's threads share one `Mutex<Hub>`. Three rules keep a panic or a slow
//! program in one pane from stopping all the others:
//! 1. Every lock goes through [`lock_hub`], which recovers a poisoned one.
//! 2. The order is the `Hub`, then a pane's emulator. A pane's reader thread never takes the `Hub`.
//!    A burst of output can hold the emulator for seconds, so what an input or the list of panes
//!    needs of it is read from what its reader published (see [`crate::screen`]).
//! 3. Nothing slow runs under the lock. A pane starts in three steps, of which only the first and
//!    the last need it: [`Hub::prepare`] (or [`Hub::prepare_restart`], [`Hub::prepare_saved`]),
//!    [`Launch::spawn`], [`Hub::insert`]. A pane that goes is handed out, for its drop to end the
//!    program, and so is what is to be written: a layout ([`Hub::snapshot`]), and after a change what
//!    is kept of the panes ([`Hub::take_unsaved`]).
//!
//! A guard made in the middle of a statement lives until the end of it, so
//! `drop(lock_hub(&hub).close(id))` still drops the pane under the lock. Take the pane out with a
//! `let` and drop it in the next statement.

use crate::command::CommandLine;
use crate::context;
use crate::kept::{COMMAND_MAX, Kept, Known};
use crate::keys;
use crate::layout::{self, Layout, SavedPane};
use crate::limits::launch::{self, Plan, TapSetup};
use crate::limits::warn::Warnings;
use crate::limits::{LimitAgent, LimitsView, Reading, Window, banner};
use crate::model::project_name;
use crate::model::{self as fmt, EventKind, PaneReport, PaneState, Session};
use crate::program::Endings;
use crate::pty::{ClientEnv, DEFAULT_HISTORY, Kind, Pane, is_placeholder_id, is_session_id};
use crate::screen::Screen;
use crate::stats::{PaneInfo, Polling, Stats, Update};
use crate::wake::Wake;
use crate::watch::{Heard, Watch};
use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, FixedOffset, Local, Utc};
use crossterm::event::KeyEvent;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The longest name a pane can be given.
pub const NAME_MAX: usize = 24;
/// The longest path of a pane's folder, in bytes.
const PATH_MAX: usize = 4 << 10;
/// The longest title and the longest body of an alert, in characters. Every client that attaches is
/// sent the whole log in one message, so that `LOG_CAP` alerts have to fit one.
const ALERT_MAX: usize = 4 << 10;
/// How much of a text that was refused the refusal quotes, in characters.
const QUOTE_MAX: usize = 200;
/// How many alerts the log keeps; the oldest go first.
pub const LOG_CAP: usize = 100;
/// How many recent directories the new pane dialog offers.
pub const RECENT_MAX: usize = 8;
/// A pane's screen is scanned for limit messages at most this often (spec §6.5.7).
const SCAN_EVERY: Duration = Duration::from_secs(1);
/// How long after the alert of a ring another ring of the same pane says nothing.
const RING_EVERY: Duration = Duration::from_secs(10);
/// The history rows a scan reads besides the screen.
const SCAN_ROWS: usize = 200;
/// The screen readings kept per agent kind.
const SCREEN_CAP: usize = 8;
/// The resets remembered per pane, to know an old message read again (`stale_repeat`).
const SEEN_CAP: usize = 32;
/// How many days later an old message's time can resolve to: a reset is never read further
/// ahead than a week and an hour.
const REPEAT_DAYS: i64 = 8;

/// How serious a log entry is; it picks the colour of its dot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Warn,
    Bad,
}

/// One alert, as the log keeps it.
#[derive(Debug, Clone, PartialEq)]
pub struct LogEntry {
    pub at: DateTime<Local>,
    /// The id of the pane it is about, if any. The pane may be gone since.
    pub pane: Option<u64>,
    pub level: LogLevel,
    pub title: String,
    pub body: String,
}

/// What a session cost, as last seen. Kept after its pane is closed, so the deck can say what
/// the whole run cost.
#[derive(Debug, Clone, PartialEq)]
pub struct LedgerEntry {
    pub kind: Kind,
    pub project: String,
    pub name: Option<String>,
    pub model: Option<String>,
    /// API-equivalent; `None` when a model has no known price.
    pub cost: Option<f64>,
    pub tokens: u64,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
}

impl LedgerEntry {
    /// The pane's name with the project in brackets, or the project alone.
    pub fn label(&self) -> String {
        match &self.name {
            Some(n) if *n != self.project => format!("{n} ({})", self.project),
            _ => self.project.clone(),
        }
    }
}

/// The ledger's entries, by `Session::key()`, in the order their sessions were first seen.
pub(crate) fn rows(ledger: &BTreeMap<String, LedgerEntry>) -> Vec<&LedgerEntry> {
    let mut rows: Vec<&LedgerEntry> = ledger.values().collect();
    rows.sort_by_key(|e| e.first_seen);
    rows
}

pub(crate) fn totals(ledger: &BTreeMap<String, LedgerEntry>) -> (f64, u64) {
    ledger.values().fold((0.0, 0), |(cost, tokens), e| {
        // The ledger can come from another process: a total that does not fit is not wrapped.
        (cost + e.cost.unwrap_or(0.0), tokens.saturating_add(e.tokens))
    })
}

/// A ledger as text, one aligned line per session (agent, project, model, tokens, cost) and a total
/// line; empty when no session was ever linked. Here the Hub's own is printed, and by a client the one
/// the daemon sent.
pub fn summary(ledger: &BTreeMap<String, LedgerEntry>) -> Vec<String> {
    let rows = rows(ledger);
    if rows.is_empty() {
        return Vec::new();
    }
    let mut table: Vec<[String; 5]> = rows
        .iter()
        .map(|e| {
            [
                e.kind.label().to_string(),
                // The name of a folder can be anything, and so can that of a model: any program can write
                // a transcript.
                plain(&e.label(), usize::MAX),
                plain(&fmt::model(e.model.as_deref()), usize::MAX),
                format!("{} tok", fmt::tokens(e.tokens)),
                fmt::cost(e.cost),
            ]
        })
        .collect();
    let (cost, tokens) = totals(ledger);
    let sessions = if rows.len() == 1 { "session" } else { "sessions" };
    table.push([
        "total".into(),
        format!("{} {sessions}", rows.len()),
        String::new(),
        format!("{} tok", fmt::tokens(tokens)),
        fmt::cost(Some(cost)),
    ]);
    fmt::table(&table, &[3, 4])
}

/// What a client has to react to, in the order it happened. The rest of the Hub is state, which it
/// can read at any time.
#[derive(Debug, Clone, PartialEq)]
pub enum HubEvent {
    /// An alert went into the log.
    Alert(LogEntry),
    /// The terminal's bell is due, for the alert before this.
    Bell,
    /// A pane was added, closed, restarted or renamed, or has another session to resume.
    PanesChanged,
    /// The desktop is to be told this, where notifications are on. What the stats thread alerts it tells itself.
    Notify { title: String, body: String },
    /// The program of `pane` asked to have `text` put on the clipboard.
    Clipboard { pane: u64, text: String },
}

/// The part of a client's view that a layout keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct View {
    /// The id of the focused pane.
    pub focus: Option<u64>,
    pub grid: bool,
    pub sidebar: bool,
}

/// What the Hub keeps in sight of a program that is in none of its panes: of a launch until its pane is
/// in, and of a pane that was closed until its program is gone. Without it two clients could restart one
/// pane at the same time, or one session be open twice.
struct Start {
    kind: Kind,
    /// The session the program is asked to continue, or has open while it ends.
    resumes: Option<String>,
    /// The pane whose place it takes, for a restart.
    replaces: Option<u64>,
    /// The program, when it was told to end.
    ends: Option<Known>,
}

/// A program about to start in a pane: all it takes, copied out of the Hub. Dropped at any point,
/// it counts as under way no more, or as soon as its program is gone.
pub struct Launch {
    /// The name the pane gets. Set it before `spawn`, so that the pane has it from the start. A
    /// restarted pane takes the one the old pane has when it goes in.
    pub name: Option<String>,
    /// The session a later resume asks for, until the pane is linked to one. As `name`.
    pub last_session: Option<String>,
    /// The variables of the client that asked for the pane, for its program. Set it before `spawn`: the
    /// Hub does not know the client.
    pub env: ClientEnv,
    start: Arc<Start>,
    id: u64,
    program: String,
    cwd: PathBuf,
    args: Vec<String>,
    /// What the pane runs, when it is a command.
    runs: Option<CommandLine>,
    size: (u16, u16),
    history: usize,
    tap: TapSetup,
    socket: Option<PathBuf>,
    wake: Arc<Wake>,
    endings: Arc<Endings>,
    alert: Option<StartAlert>,
    #[cfg(test)]
    on_spawn: Option<OnSpawn>,
}

/// Runs when a program is about to be started, for a test of what a slow start holds up.
#[cfg(test)]
pub(crate) type OnSpawn = Arc<dyn Fn() + Send + Sync>;

/// An alert to raise once the pane is in.
struct StartAlert {
    title: String,
    body: String,
}

/// What came of a [`Launch`], for [`Hub::insert`].
pub struct Started {
    pane: Result<Pane>,
    /// Why the limits tap was left out, to be told whether or not the program started.
    note: Option<String>,
    alert: Option<StartAlert>,
    /// The pane has it too, until it is in the Hub: a program thrown away is ended as that of a closed pane,
    /// and its session is free when it is gone.
    start: Arc<Start>,
}

impl Launch {
    /// Starts the program. Takes a while, and reads and writes files: not for a thread that holds
    /// the Hub's lock.
    pub fn spawn(self) -> Started {
        #[cfg(test)]
        if let Some(on_spawn) = &self.on_spawn {
            on_spawn();
        }
        // Without this the program would start in the user's home instead.
        if !self.cwd.is_dir() {
            return Started {
                pane: Err(anyhow!("{} is not a directory", quoted(&self.cwd.to_string_lossy()))),
                note: None,
                alert: None,
                start: self.start,
            };
        }
        let Plan { args, note } = self.plan();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        // Without what the tap adds, which says nothing to a user.
        let command = std::iter::once(&self.program).chain(&self.args);
        let command = command.map(String::as_str).collect::<Vec<_>>().join(" ");
        let pane = Pane::spawn_command(
            self.id,
            self.start.kind,
            self.program,
            &args,
            &self.env,
            self.socket.as_deref(),
            &self.cwd,
            self.size,
            self.history,
            self.wake,
        );
        let pane = pane.map(|mut pane| {
            pane.name = self.name;
            pane.last_session = self.last_session;
            pane.resumed = self.start.resumes.clone();
            pane.command = plain(&command, COMMAND_MAX);
            pane.runs = self.runs;
            pane.endings = self.endings;
            pane.closing = Some(Box::new(self.start.clone()));
            pane
        });
        Started {
            pane,
            note,
            alert: self.alert,
            start: self.start,
        }
    }

    /// The arguments the program starts with: a Claude pane gets the limits tap first (spec
    /// §6.5.5), or a reason why not.
    fn plan(&self) -> Plan {
        launch::plan(&self.tap, self.start.kind, &self.cwd, &self.args)
    }
}

/// The screen of an agent's pane that is due to be read for limit messages (spec §6.5.7).
pub struct Scan {
    pane: u64,
    agent: LimitAgent,
    /// The pane's revision, from before the screen is read.
    rev: u64,
    screen: Screen,
}

/// What a [`Scan`] found, for [`Hub::end_scans`].
pub struct Scanned {
    pane: u64,
    agent: LimitAgent,
    rev: u64,
    readings: Vec<Reading>,
    /// The resets of the hits the pane's session has gone on from.
    left_behind: Vec<DateTime<Utc>>,
}

impl Scan {
    /// Copies the text out of the screen and matches it. It takes a while, so it is not for a thread
    /// that holds the Hub's lock. `None` when the screen is busy, which is not waited for. `utc` dates
    /// the readings, and a time without a zone is in `local`.
    pub fn read(self, utc: DateTime<Utc>, local: FixedOffset) -> Option<Scanned> {
        let text = self.screen.try_read(|emu| emu.scan_text(SCAN_ROWS))?;
        Some(Scanned {
            pane: self.pane,
            agent: self.agent,
            rev: self.rev,
            readings: banner::scan(self.agent, &text, utc, local),
            left_behind: banner::left_behind(self.agent, &text, utc, local),
        })
    }
}

/// Takes the Hub's lock. After a thread panicked while it held the lock, the state is taken as that
/// thread left it, since the panes in it still run, and the recovery is counted once in
/// [`Hub::recoveries`].
pub fn lock_hub(hub: &Mutex<Hub>) -> MutexGuard<'_, Hub> {
    hub.lock().unwrap_or_else(|poisoned| {
        let mut guard = poisoned.into_inner();
        hub.clear_poison();
        guard.recoveries += 1;
        guard
    })
}

/// The program of `pane`, as another daemon can find it again. `None` when it is gone.
fn known(pane: &Pane) -> Option<Known> {
    let (pid, start) = pane.mark()?;
    let command = pane.command.clone();
    Some(Known { pid, start, command })
}

/// What an operation on a pane that is not there any more answers.
pub(crate) const GONE: &str = "that pane is closed";

pub struct Hub {
    /// In the order they are shown.
    pub panes: Vec<Pane>,
    pub update: Option<Update>,
    /// Every session linked to a pane so far, by `Session::key()`, with its latest numbers.
    pub ledger: BTreeMap<String, LedgerEntry>,
    /// The alerts so far, oldest first, at most `LOG_CAP`.
    pub log: VecDeque<LogEntry>,
    /// Lines of scrollback every pane started from now on keeps (`--history`): new panes,
    /// panes of a restored layout, restarts and resumes all go through `Launch::spawn`.
    pub history: usize,
    /// The context warning level of each session, by `Session::key()` (see `context::level`).
    pub ctx_levels: HashMap<String, u8>,
    /// Where layouts are saved (see `layout::dir`); `None` when there is no home to keep them
    /// in, and then nothing is saved.
    pub layouts_dir: Option<PathBuf>,
    /// Where the daemon writes down which programs it runs (see [`crate::kept`]); `None` when there is no
    /// place for it.
    pub state_dir: Option<PathBuf>,
    /// How a Claude pane is tapped for its limits (spec §6.5.5); off until `daemon::process` sets it.
    pub tap: TapSetup,
    /// Where the daemon listens, for the panes to know whose they are (see [`crate::runtime::PANE_OF`]).
    /// With `None` they are told nothing.
    pub socket: Option<PathBuf>,
    /// How many times `lock_hub` found the lock poisoned. The daemon reports them and counts anew.
    pub recoveries: usize,
    /// What happened since `take_events` was last called.
    events: Vec<HubEvent>,
    /// The limits notes raised so far, each raised once.
    limits_notes: HashSet<String>,
    /// Limit messages found on the agents' screens (spec §6.5.7), at most `SCREEN_CAP` per
    /// agent kind; kept after the message goes, until its window is over.
    screen: Vec<Reading>,
    /// Per pane id, the day's quota its footer says, seen when it first said so (spec §6.5.15).
    footers: HashMap<u64, Reading>,
    /// Whether [`HubEvent::Notify`] is carried out; off until `daemon::process` sets it.
    pub desktop: bool,
    /// Per pane id, what its program says of itself and what has been made of that.
    watches: HashMap<u64, Watch>,
    /// The usage limits that have been warned of.
    warnings: Warnings,
    /// The panes somebody has before them now.
    looked: HashSet<u64>,
    /// Per pane id, the `Pane::rev` last scanned and when.
    scans: HashMap<u64, (u64, Instant)>,
    /// Per pane id, the (agent, window, reset) of every reading its screen gave, kept after
    /// the reset passes, at most `SEEN_CAP`: a message still on screen read again later.
    seen: HashMap<u64, Vec<(LimitAgent, Window, DateTime<Utc>)>>,
    /// The panes whose ring was an alert less than `RING_EVERY` ago, and when.
    rung: HashMap<u64, Instant>,
    /// How many times a pane's text was scanned.
    #[cfg(test)]
    scans_done: usize,
    /// What a pane starts in place of its kind's program, so that no test starts a real agent.
    #[cfg(test)]
    pub(crate) program: Option<String>,
    #[cfg(test)]
    pub(crate) on_spawn: Option<OnSpawn>,
    /// Runs in a load between the hold on `last` and the reading of the file.
    #[cfg(test)]
    pub(crate) on_load: Option<OnSpawn>,
    stats: Stats,
    wake: Arc<Wake>,
    next_id: u64,
    /// The launches prepared so far that may still be under way, and the closed panes whose program may
    /// still be there. Each is owned by whoever carries it on, so one that ends in any way, a panic of the
    /// thread that does so included, is gone from here.
    starts: Vec<Weak<Start>>,
    /// Sees to it that the programs of closed panes end.
    endings: Arc<Endings>,
    /// What a daemon that died has left running, and nobody has ended since.
    leftovers: Vec<Known>,
    /// Those of them that are over. A client can still list one, and is to be told what became of it.
    settled: Vec<Known>,
    /// Whether the panes have changed since `take_unsaved` was last called.
    unsaved: bool,
    /// How many times it had something to give.
    saves: u64,
    /// While this is alive `last` is not written: see [`Hub::hold_last`].
    last_held: Weak<()>,
    /// The hold of a load that could not open all of its layout, until the panes are changed.
    kept_whole: Option<Arc<()>>,
}

impl Hub {
    /// A Hub without panes. `wake` is raised as [`Hub::wake`] says.
    pub fn new(stats: Stats, wake: Arc<Wake>) -> Self {
        Self {
            panes: Vec::new(),
            update: None,
            ledger: BTreeMap::new(),
            log: VecDeque::new(),
            history: DEFAULT_HISTORY,
            ctx_levels: HashMap::new(),
            layouts_dir: None,
            state_dir: None,
            tap: TapSetup::off(),
            socket: None,
            recoveries: 0,
            events: Vec::new(),
            limits_notes: HashSet::new(),
            screen: Vec::new(),
            footers: HashMap::new(),
            scans: HashMap::new(),
            seen: HashMap::new(),
            rung: HashMap::new(),
            desktop: false,
            watches: HashMap::new(),
            looked: HashSet::new(),
            warnings: Warnings::default(),
            #[cfg(test)]
            scans_done: 0,
            #[cfg(test)]
            program: None,
            #[cfg(test)]
            on_spawn: None,
            #[cfg(test)]
            on_load: None,
            stats,
            wake,
            next_id: 1,
            starts: Vec::new(),
            endings: Arc::default(),
            leftovers: Vec::new(),
            settled: Vec::new(),
            unsaved: false,
            saves: 0,
            last_held: Weak::new(),
            kept_whole: None,
        }
    }

    /// What happened since the last call. Whoever changes the Hub takes them afterwards: nothing
    /// else empties the list.
    pub fn take_events(&mut self) -> Vec<HubEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn pane(&self, id: u64) -> Option<&Pane> {
        self.panes.iter().find(|p| p.id == id)
    }

    fn position(&self, id: u64) -> Option<usize> {
        self.panes.iter().position(|p| p.id == id)
    }

    /// Every pane as it is now, in the order they are shown. Also reaps the programs that ended.
    /// It does not wait for a pane whose screen is busy with a burst of output.
    pub fn pane_states(&mut self) -> Vec<PaneState> {
        self.panes.iter_mut().map(Pane::state).collect()
    }

    /// Records an alert in the log; the oldest goes past `LOG_CAP`. Some of its text comes from files
    /// and from what programs print, so it is kept to `ALERT_MAX` and to what can be shown.
    pub fn alert(&mut self, pane: Option<u64>, level: LogLevel, title: String, body: String) {
        if self.log.len() == LOG_CAP {
            self.log.pop_front();
        }
        let entry = LogEntry {
            at: Local::now(),
            pane,
            level,
            title: plain(&title, ALERT_MAX),
            body: plain(&body, ALERT_MAX),
        };
        self.log.push_back(entry.clone());
        self.events.push(HubEvent::Alert(entry));
    }

    /// The log entry `sel` places from the newest, as the log dialog lists them.
    #[cfg(test)]
    pub fn log_entry(&self, sel: usize) -> Option<&LogEntry> {
        self.log.len().checked_sub(sel + 1).and_then(|i| self.log.get(i))
    }

    /// Raises `note` (`limits: ...`) as an alert titled `limits`, once per Hub.
    pub fn limits_note(&mut self, note: String) {
        if self.limits_notes.insert(note.clone()) {
            let body = note.strip_prefix("limits: ").unwrap_or(&note).to_string();
            self.alert(None, LogLevel::Warn, "limits".into(), body);
        }
    }

    /// The first step of a new pane, which starts `kind`'s program with `args` in `cwd`. The folder
    /// has to be absolute: a relative one would be taken from the daemon's own, which means nothing
    /// to a client. A session named in `args` is not looked at (see `check_resume`).
    pub fn prepare(&mut self, kind: Kind, cwd: &Path, args: &[String], size: (u16, u16)) -> Result<Launch> {
        if kind == Kind::Command {
            bail!("a command pane needs its command");
        }
        let start = Start {
            kind,
            resumes: None,
            replaces: None,
            ends: None,
        };
        self.launch(start, cwd, args.to_vec(), size)
    }

    /// As `prepare`, for a pane that runs a command.
    pub fn prepare_command(&mut self, runs: CommandLine, cwd: &Path, size: (u16, u16)) -> Result<Launch> {
        let start = Start {
            kind: Kind::Command,
            resumes: None,
            replaces: None,
            ends: None,
        };
        self.launch_command(start, cwd, runs, size)
    }

    fn launch_command(&mut self, start: Start, cwd: &Path, runs: CommandLine, size: (u16, u16)) -> Result<Launch> {
        runs.check()?;
        let (program, args) = runs.argv.split_first().context("there is no program to run")?;
        Ok(Launch {
            program: program.clone(),
            runs: Some(runs.clone()),
            ..self.launch(start, cwd, args.to_vec(), size)?
        })
    }

    /// The first step of starting the program of pane `id` again in the same slot, kind and
    /// directory, under a new id; its name and last session stay. With `resume` the agent is
    /// asked to continue that session. Only a pane whose program has exited restarts: ending one
    /// that runs is `close`, never a side effect. And only one restart of a pane is under way at a
    /// time.
    pub fn prepare_restart(&mut self, id: u64, resume: bool, size: (u16, u16)) -> Result<Launch> {
        let old = self.pane(id).context(GONE)?;
        if !old.exited() {
            bail!("that pane is still running");
        }
        if self.under_way().any(|s| s.replaces == Some(id)) {
            bail!("that pane is starting already");
        }
        let (kind, cwd, runs) = (old.kind, old.cwd.clone(), old.runs.clone());
        let resumes = old.last_session.clone().filter(|s| resume && is_session_id(s));
        if let Some(session) = &resumes {
            self.check_resume(kind, session)?;
        }
        let args = if resume {
            kind.resume_args(resumes.as_deref())
        } else {
            Vec::new()
        };
        let start = Start {
            kind,
            resumes,
            replaces: Some(id),
            ends: None,
        };
        match runs {
            Some(runs) => self.launch_command(start, &cwd, runs, size),
            None => self.launch(start, &cwd, args, size),
        }
    }

    /// The first step of opening a pane of the layout named `layout` again. With `resume` an agent
    /// that had a session is asked to continue it; when that session is open already the pane starts
    /// fresh, and `insert` raises an alert that says so. Left out instead, it would be missing from
    /// the next layout that is saved.
    ///
    /// The file can hold anything, and what is taken from it goes to every client with each list of
    /// panes: a name is cleaned as a typed one is, a session id that does not look like one is left
    /// out (see [`is_session_id`]), and a folder that is longer than it can be is refused.
    pub fn prepare_saved(&mut self, layout: &str, saved: &SavedPane, resume: bool, size: (u16, u16)) -> Result<Launch> {
        let name = saved.name.as_deref().and_then(clean_name);
        if let Some(mut runs) = saved.runs() {
            runs.agent = runs.agent.as_deref().and_then(clean_name);
            let launch = self.prepare_command(runs, &saved.cwd, size)?;
            return Ok(Launch { name, ..launch });
        }
        let kind = Kind::parse(&saved.kind).with_context(|| format!("unknown kind `{}`", quoted(&saved.kind)))?;
        // What does not look like an id is dropped here, for good: it is not kept for a later resume.
        let session = saved.session.clone().filter(|s| is_session_id(s));
        let mut resumes = session.clone().filter(|_| resume);
        let fresh_because = match &resumes {
            Some(id) => self.check_resume(kind, id).err().map(|open| open.to_string()),
            None => (resume && saved.session != session).then(|| "its saved session id is not one".into()),
        };
        let alert = fresh_because.map(|why| {
            resumes = None;
            StartAlert {
                title: format!("layout {layout}"),
                body: format!("{} started fresh: {why}", kind.label()),
            }
        });
        let args = match &resumes {
            Some(session) => kind.resume_args(Some(session)),
            None => Vec::new(),
        };
        let start = Start {
            kind,
            resumes,
            replaces: None,
            ends: None,
        };
        Ok(Launch {
            name,
            // Kept even when it starts fresh, so that `R` can still continue it later.
            last_session: session,
            alert,
            ..self.launch(start, &saved.cwd, args, size)?
        })
    }

    fn launch(&mut self, start: Start, cwd: &Path, args: Vec<String>, size: (u16, u16)) -> Result<Launch> {
        let len = cwd.as_os_str().len();
        if len == 0 {
            bail!("no folder was given");
        }
        if len > PATH_MAX {
            bail!("the folder's path is longer than {PATH_MAX} bytes");
        }
        if !cwd.is_absolute() {
            bail!("{} is not an absolute path", quoted(&cwd.to_string_lossy()));
        }
        let id = self.next_id;
        self.next_id += 1;
        let start = self.keep_in_sight(start);
        let program = start.kind.program();
        #[cfg(test)]
        let program = self.program.clone().unwrap_or(program);
        Ok(Launch {
            name: None,
            last_session: None,
            env: ClientEnv::default(),
            id,
            program,
            start,
            cwd: cwd.to_path_buf(),
            args,
            runs: None,
            size,
            history: self.history,
            tap: self.tap.clone(),
            socket: self.socket.clone(),
            wake: self.wake.clone(),
            endings: self.endings.clone(),
            alert: None,
            #[cfg(test)]
            on_spawn: self.on_spawn.clone(),
        })
    }

    fn keep_in_sight(&mut self, start: Start) -> Arc<Start> {
        let start = Arc::new(start);
        self.starts.retain(|s| s.strong_count() > 0);
        self.starts.push(Arc::downgrade(&start));
        start
    }

    /// The launches whose pane is not in yet, and the closed panes whose program is not gone.
    fn under_way(&self) -> impl Iterator<Item = Arc<Start>> {
        self.starts.iter().filter_map(Weak::upgrade)
    }

    /// Refuses a session that a program of `kind` has open, in a pane or on its way out of one, or that
    /// one about to start is asked to continue: it is never resumed a second time (spec §4.1). A shell has
    /// no session.
    ///
    /// A resume without an id (`--continue`, `resume --last`) takes whatever session is the latest,
    /// which cannot be compared with what is open, so it is never refused. Gemini only resumes its
    /// latest one: it is taken to be the one the pane had.
    fn check_resume(&self, kind: Kind, session: &str) -> Result<()> {
        if kind.agent().is_none() {
            return Ok(());
        }
        let has = |p: &Pane| p.kind == kind && self.open_session(p) == Some(session);
        if let Some(i) = self.panes.iter().position(has) {
            bail!("its session is open in pane {}", i + 1);
        }
        let resumes = |s: &Arc<Start>| s.kind == kind && s.resumes.as_deref() == Some(session);
        match self.under_way().find(resumes) {
            Some(start) if start.ends.is_some() => bail!("its session is still open: the program is ending"),
            Some(_) => bail!("its session is being opened in another pane"),
            None => Ok(()),
        }
    }

    /// The session `pane` has open until its program is gone: the one the last poll links it to, else the
    /// one it was started on. Its `last_session` does not tell: a pane started fresh keeps it too.
    fn open_session<'a>(&'a self, pane: &'a Pane) -> Option<&'a str> {
        if pane.is_gone() {
            return None;
        }
        let linked = self.session(pane).map(|s| s.id.as_str());
        linked.filter(|id| !is_placeholder_id(id)).or(pane.resumed.as_deref())
    }

    /// The last step of a new or restarted pane: its id, or why there is none, and the pane this
    /// leaves over, for the caller to drop without the lock, as after `close`. That is the one restarted,
    /// or the new one when the old was closed meanwhile. A restarted pane gets the name and the last session
    /// its old one has now: either may have changed while the program was starting.
    #[must_use = "the pane left over is to be dropped without the lock"]
    pub fn insert(&mut self, started: Started) -> (Result<u64>, Option<Pane>) {
        if let Some(note) = started.note {
            self.limits_note(note);
        }
        let mut pane = match started.pane {
            Ok(pane) => pane,
            Err(e) => return (Err(e), None),
        };
        let id = pane.id;
        let out = match started.start.replaces.map(|old| self.position(old)) {
            None => {
                self.panes.push(pane);
                None
            }
            Some(Some(i)) => {
                let old = &mut self.panes[i];
                pane.name = old.name.clone();
                pane.last_session = old.last_session.clone();
                Some(std::mem::replace(old, pane))
            }
            Some(None) => return (Err(anyhow!(GONE)), Some(pane)),
        };
        // From now on it is the pane that is seen here.
        if let Some(pane) = self.panes.iter_mut().find(|p| p.id == id) {
            pane.closing = None;
        }
        let out = out.map(|old| self.let_go(old));
        self.panes_changed();
        if let Some(StartAlert { title, body }) = started.alert {
            self.alert(Some(id), LogLevel::Warn, title, body);
        }
        (Ok(id), out)
    }

    /// Takes pane `id` out, for the caller to drop without the lock. That ends its program, which can
    /// clean up first (see [`Pane::closing`]) and has its session open until it is gone.
    #[must_use = "the pane is to be dropped without the lock"]
    pub fn close(&mut self, id: u64) -> Option<Pane> {
        let pane = self.panes.remove(self.position(id)?);
        let pane = self.let_go(pane);
        self.panes_changed();
        Some(pane)
    }

    /// As `close`, with every pane.
    #[must_use = "the panes are to be dropped without the lock"]
    pub fn close_all(&mut self) -> Vec<Pane> {
        let panes = std::mem::take(&mut self.panes);
        let panes = panes.into_iter().map(|pane| self.let_go(pane)).collect();
        self.panes_changed();
        panes
    }

    /// What sees to it that the programs of closed panes end, for who wants to wait for that, without the lock.
    pub fn endings(&self) -> &Arc<Endings> {
        &self.endings
    }

    /// Has the program of `pane`, which is in the Hub no more, be ended as a closed one, and keeps it in sight.
    fn let_go(&mut self, mut pane: Pane) -> Pane {
        let ends = known(&pane);
        let start = Start {
            kind: pane.kind,
            resumes: self.open_session(&pane).map(String::from),
            replaces: None,
            ends,
        };
        pane.closing = Some(Box::new(self.keep_in_sight(start)));
        pane
    }

    /// Starts a new pane in one go and gives its id. Only for a Hub that no other thread waits
    /// for; see `prepare`.
    pub fn add_pane_with_args(&mut self, kind: Kind, cwd: &Path, args: &[String], size: (u16, u16)) -> Result<u64> {
        let started = self.prepare(kind, cwd, args, size)?.spawn();
        self.insert(started).0
    }

    /// Restarts pane `id` in one go and gives its new id. Only for a Hub that no other thread
    /// waits for; see `prepare_restart`.
    #[cfg(test)]
    pub fn respawn(&mut self, id: u64, resume: bool, size: (u16, u16)) -> Result<u64> {
        let started = self.prepare_restart(id, resume, size)?.spawn();
        self.insert(started).0
    }

    /// Names pane `id` after what the user typed (see `clean_name`); `None` takes the name away.
    pub fn rename(&mut self, id: u64, name: Option<&str>) -> Result<()> {
        let i = self.position(id).context(GONE)?;
        self.panes[i].name = name.and_then(clean_name);
        self.panes_differ();
        Ok(())
    }

    /// Changes the place of pane `id` with that of the one above it, or with `up` false the one below; at the end
    /// of the list nothing happens. The list is what `Alt+1` to `Alt+9` count in, and what a layout keeps.
    pub fn move_pane(&mut self, id: u64, up: bool) -> Result<()> {
        let i = self.position(id).context(GONE)?;
        let with = if up { i.checked_sub(1) } else { Some(i + 1) };
        if let Some(with) = with.filter(|&with| with < self.panes.len()) {
            self.panes.swap(i, with);
            self.publish_panes();
            self.panes_differ();
        }
        Ok(())
    }

    /// Types `key` in pane `id`, as the modes its program has set want it (spec §4.4 `Key`). Returns
    /// whether there is a running program to type to.
    pub fn key(&mut self, id: u64, key: KeyEvent) -> bool {
        self.input(id, |pane| keys::to_program(key, pane.modes(), pane.is_agent()))
    }

    /// Pastes `text` in pane `id`, in brackets when its program asked for them (spec §4.4 `Paste`).
    /// Returns as `key` does.
    pub fn paste(&mut self, id: u64, text: &str) -> bool {
        self.input(id, |pane| keys::paste(text, pane.bracketed_paste()))
    }

    /// Tells the program of pane `id` of a notch of the wheel at the cell `at` of its screen (see [`keys::wheel`]).
    /// Returns whether it was told: not one that has a history to be scrolled instead, or has exited.
    pub fn wheel(&mut self, id: u64, up: bool, (row, col): (u16, u16)) -> bool {
        let Some(pane) = self.panes.iter_mut().find(|p| p.id == id && !p.exited()) else {
            return false;
        };
        let (rows, cols) = pane.size();
        let at = (row.min(rows.saturating_sub(1)), col.min(cols.saturating_sub(1)));
        let Some(bytes) = keys::wheel(up, at, pane.modes()) else {
            return false;
        };
        pane.write(&bytes);
        true
    }

    /// Queues what `encode` makes of an input for pane `id`, unless it is gone or has exited. The
    /// modes are the ones last published, so a pane busy with a burst of output holds up nobody.
    fn input(&mut self, id: u64, encode: impl FnOnce(&Pane) -> Vec<u8>) -> bool {
        let Some(pane) = self.panes.iter_mut().find(|p| p.id == id && !p.exited()) else {
            return false;
        };
        // In a shell, the program that said it was done or had failed is gone or about to be left behind: once
        // that has been seen, what is typed next ends it. An agent's pane still has the one that said it.
        if pane.kind == Kind::Shell && !self.watches.get(&id).is_some_and(|w| w.finished().is_some()) {
            pane.forget_ended();
        }
        let bytes = encode(pane);
        pane.write(&bytes);
        true
    }

    /// For a pane that came or went. Whoever waits is woken to look at it: what a program did before
    /// its pane was in raised the wake too, for a Hub that did not have the pane yet.
    fn panes_changed(&mut self) {
        self.kept_whole = None;
        self.publish_panes();
        self.panes_differ();
        self.wake.raise();
    }

    /// For what a client is told of the panes, and what is kept of them for the next daemon.
    fn panes_differ(&mut self) {
        self.events.push(HubEvent::PanesChanged);
        self.unsaved = true;
    }

    /// What is to be kept of the panes on disk, with the `view` for the layout, if anything has changed since
    /// the last call. For [`Files::put`](crate::kept::Files::put), without the lock.
    pub fn take_unsaved(&mut self, view: View) -> Option<Kept> {
        if !std::mem::take(&mut self.unsaved) {
            return None;
        }
        self.saves += 1;
        let ending = self.under_way().filter_map(|start| start.ends.clone());
        let programs = self.panes.iter().filter_map(known).chain(ending);
        let whole = self.last_held.strong_count() == 0 && !self.panes.is_empty();
        Some(Kept {
            number: self.saves,
            last: whole.then(|| self.snapshot(view)),
            programs: programs.chain(self.leftovers.iter().cloned()).collect(),
        })
    }

    /// Has `last` be left as it is for as long as the answer is alive: while a layout is loaded the deck is
    /// only a part of what was asked for, and `last` may be the one copy of the whole.
    pub fn hold_last(&mut self) -> Arc<()> {
        let hold = Arc::new(());
        self.last_held = Arc::downgrade(&hold);
        hold
    }

    /// Has `hold` last until a pane is opened or closed: for a load that left some of its layout out, which `last`
    /// is then still the one to have whole.
    pub fn keep_last_until_changed(&mut self, hold: Arc<()>) {
        self.kept_whole = Some(hold);
    }

    /// Has the next `take_unsaved` give what there is, as after a change: for the end, when the view may have
    /// changed since, and programs have ended.
    pub fn save_again(&mut self) {
        self.unsaved = true;
    }

    /// Takes on what a daemon that died has left running, and tells the user, who decides what comes of it.
    pub fn report_leftovers(&mut self, found: Vec<Known>) {
        if found.is_empty() {
            return;
        }
        let list: Vec<String> = found.iter().map(|p| format!("{} {}", p.pid, p.command)).collect();
        let what = match found.len() {
            1 => "a program of a daemon that is gone still runs".into(),
            n => format!("{n} programs of a daemon that is gone still run"),
        };
        self.alert(
            None,
            LogLevel::Warn,
            "left running".into(),
            format!("{what}: {}", list.join(", ")),
        );
        self.leftovers = found;
    }

    pub fn leftovers(&self) -> &[Known] {
        &self.leftovers
    }

    /// Those that have been forgotten.
    pub fn settled_leftovers(&self) -> &[Known] {
        &self.settled
    }

    /// Those with these `pids` have ended, or were none of the leftovers to begin with. They are listed and
    /// written down no more.
    pub fn forget_leftovers(&mut self, pids: &[u32]) {
        let gone = |known: &mut Known| pids.contains(&known.pid);
        self.settled.extend(self.leftovers.extract_if(.., gone));
        self.unsaved = true;
    }

    fn publish_panes(&self) {
        let keys: Vec<PaneInfo> = self
            .panes
            .iter()
            .map(|p| PaneInfo {
                reports: self.watches.get(&p.id).is_some_and(Watch::reports),
                id: p.id,
                agent: p.kind.agent(),
                pid: p.pid,
                cwd: p.cwd.clone(),
                spawned_at: p.spawned_at,
            })
            .collect();
        if let Ok(mut shared) = self.stats.panes.lock() {
            *shared = keys;
        }
    }

    /// What is raised when a pane comes or goes, its screen changes or its program ends.
    pub fn wake(&self) -> &Arc<Wake> {
        &self.wake
    }

    /// Ends the stats thread. The handle is for who wants to wait for it, without the lock.
    pub fn end_stats(&mut self) -> Option<JoinHandle<()>> {
        self.stats.polling.take().map(Polling::end)
    }

    /// Whether the stats source can tie a pane to its session; when it cannot, no card ever
    /// gets session data and the sidebar says so.
    pub fn has_process_data(&self) -> bool {
        self.stats.process_data
    }

    /// Takes the newest poll, if any. Returns true when something changed.
    pub fn poll_stats(&mut self) -> bool {
        let mut changed = false;
        while let Ok(update) = self.stats.rx.try_recv() {
            self.absorb(update);
            changed = true;
        }
        changed
    }

    /// Reads the limit messages on the agents' screens in one go. Only for a Hub that no other thread
    /// waits for; see `due_scans`.
    #[cfg(test)]
    pub fn scan_screens(&mut self, now: Instant, utc: DateTime<Utc>, local: FixedOffset) {
        let scans = self.due_scans(now).into_iter();
        let scanned = scans.filter_map(|scan| scan.read(utc, local)).collect();
        self.end_scans(scanned, now, utc);
    }

    /// Raises an alert, with its bell, for each agent without data that has rung its own since the last call:
    /// it has no other way to say that it waits.
    /// One that keeps ringing adds no more than an alert in `RING_EVERY`.
    pub fn hear_rings(&mut self, now: Instant) {
        self.rung
            .retain(|_, at| now.saturating_duration_since(*at) < RING_EVERY);
        let rang: Vec<(u64, String)> = self
            .panes
            .iter()
            .enumerate()
            // The ring is taken also when it is too soon, or it would be an alert later.
            .filter(|(_, p)| p.judged_by_output() && p.take_ring() && !self.rung.contains_key(&p.id))
            // One that says what it does has a better way to ask than its bell.
            .filter(|(_, p)| !self.watches.get(&p.id).is_some_and(Watch::reports))
            .map(|(i, p)| {
                let name = p.name.clone().unwrap_or_else(|| project_name(&p.cwd));
                (p.id, format!("{} {} · {name}", i + 1, p.label()))
            })
            .collect();
        for (pane, title) in rang {
            self.rung.insert(pane, now);
            self.alert(Some(pane), LogLevel::Warn, title, "rang the bell".into());
            self.events.push(HubEvent::Bell);
        }
    }

    /// Takes what the programs have said of themselves since the last call (spec §3.4): raises an alert for each
    /// that now asks for something, and for each notification. Returns whether what a pane says it does is
    /// not what it was.
    pub fn hear_programs(&mut self, now: Instant, utc: DateTime<Utc>) -> bool {
        self.watches.retain(|id, _| self.panes.iter().any(|p| p.id == *id));
        let (mut changed, mut reporting_changed) = (false, false);
        let mut alerts = Vec::new();
        // Notifications that only go to the log: what they say has been told.
        let mut echoes = Vec::new();
        let mut dropped = Vec::new();
        for (i, pane) in self.panes.iter().enumerate() {
            let news = pane.take_news();
            // What was dropped a while ago can be due to be told, with nothing new from the pane.
            if let Some(n) = self.watches.get_mut(&pane.id).and_then(|w| w.tell_dropped(now)) {
                dropped.push((pane.id, who(i, pane), n));
            }
            if news.is_empty() {
                alerts.extend(owed_alert(&mut self.watches, i, pane, now));
                continue;
            }
            let watch = self.watches.entry(pane.id).or_default();
            let who = who(i, pane);
            let reported = watch.reports();
            let looked = self.looked.contains(&pane.id);
            for told in news.told {
                changed = true;
                if let Some(heard) = watch.hear(told, looked, now, utc) {
                    alerts.push(alert_of(pane.id, &who, heard));
                }
            }
            reporting_changed |= reported != watch.reports();
            watch.dropped(news.copies_dropped);
            if let Some(text) = news.copy
                && watch.copy(now)
            {
                self.events.push(HubEvent::Clipboard { pane: pane.id, text });
            }
            if let Some(n) = watch.tell_dropped(now) {
                dropped.push((pane.id, who.clone(), n));
            }
            for note in news.notes {
                if !watch.notify(now) {
                    continue;
                }
                let (title, body) = match (note.title.is_empty(), note.body.is_empty()) {
                    (false, false) => (format!("{who} · {}", note.title), note.body),
                    (false, true) => (who.clone(), note.title),
                    (true, _) => (who.clone(), note.body),
                };
                match watch.told_already(now) {
                    true => echoes.push((pane.id, title, body)),
                    false => alerts.push((pane.id, LogLevel::Info, title, body)),
                }
            }
            // After what is new: a later question, or an answer, takes the place of one that is owed.
            alerts.extend(owed_alert(&mut self.watches, i, pane, now));
        }
        // Before the alerts, so that the footer is left with the one that rings.
        for (pane, title, body) in echoes {
            self.alert(Some(pane), LogLevel::Info, title, body);
        }
        for (pane, level, title, body) in alerts {
            self.announce(pane, level, title, body);
        }
        for (pane, who, n) in dropped {
            let requests = if n == 1 { "request" } else { "requests" };
            let body = format!("{n} {requests} to set the clipboard dropped: too large or too many");
            // Said in the log, with no bell: nothing waits for it.
            self.alert(Some(pane), LogLevel::Warn, format!("{who} clipboard"), body);
        }
        if reporting_changed {
            self.publish_panes();
        }
        changed
    }

    /// Marks pane `i` when the files of its session say that it has done its work.
    fn check_finished(&mut self, i: usize, s: &Session) {
        if s.by_silence {
            return;
        }
        let pane = &self.panes[i];
        let (id, looked) = (pane.id, self.looked.contains(&pane.id));
        let watch = self.watches.entry(id).or_default();
        if let Some(heard) = watch.logged(&s.key, &s.status, looked, Instant::now()) {
            let (pane, level, title, body) = alert_of(id, &who(i, &self.panes[i]), heard);
            self.announce(pane, level, title, body);
        }
    }

    /// An alert that rings and goes to the desktop.
    fn announce(&mut self, pane: u64, level: LogLevel, title: String, body: String) {
        self.alert(Some(pane), level, title.clone(), body.clone());
        self.events.push(HubEvent::Bell);
        self.events.push(HubEvent::Notify { title, body });
    }

    /// What the daemon has of each pane whose program says something of itself or has finished unseen, in the
    /// order of the panes. What a program that is gone was doing is over with it; what it finished is still there
    /// to be found.
    pub fn reports(&self) -> Vec<PaneReport> {
        let report = |pane: &Pane| {
            let watch = self.watches.get(&pane.id)?;
            let live = !pane.exited();
            (live && watch.reports() || watch.finished().is_some()).then(|| PaneReport {
                pane: pane.id,
                status: watch.status().filter(|_| live),
                failed: watch.finished().unwrap_or(watch.failed()),
                finished: watch.finished().is_some(),
            })
        };
        self.panes.iter().filter_map(report).collect()
    }

    #[cfg(test)]
    pub fn is_looked_at(&self, pane: u64) -> bool {
        self.looked.contains(&pane)
    }

    /// Says which panes somebody has before them from now on. Returns whether one of them had something that
    /// nobody had seen.
    pub fn looked_at(&mut self, panes: HashSet<u64>) -> bool {
        self.looked = panes;
        let mut seen = false;
        for id in &self.looked {
            seen |= self.watches.get_mut(id).is_some_and(Watch::seen);
        }
        seen
    }

    /// When the next pane that counts as working for what it prints stops doing so, at `now`, for who does not
    /// look all the time: no output says that there is none.
    pub fn quiet_due(&self, now: Instant) -> Option<Instant> {
        let judged = self.panes.iter().filter(|p| p.working_while_printing());
        judged.filter_map(Pane::busy_until).filter(|&until| until > now).min()
    }

    /// When the next question that met an empty budget can be raised: a program that waits prints nothing more.
    pub fn question_due(&self) -> Option<Instant> {
        let running = self.panes.iter().filter(|p| !p.exited());
        running.filter_map(|p| self.watches.get(&p.id)?.question_due()).min()
    }

    /// The first step of reading the limit messages on the agents' screens (spec §6.5.7): the ones to
    /// be read by now. A pane of an agent is scanned when its screen changed and at least
    /// `SCAN_EVERY` after its last scan. Then comes [`Scan::read`] for each, and `end_scans`.
    pub fn due_scans(&mut self, now: Instant) -> Vec<Scan> {
        self.scans.retain(|id, _| self.panes.iter().any(|p| p.id == *id));
        self.seen.retain(|id, _| self.panes.iter().any(|p| p.id == *id));
        self.footers.retain(|id, _| self.panes.iter().any(|p| p.id == *id));
        let scan = |pane: &Pane| {
            let agent = LimitAgent::of(pane.kind).filter(|&a| banner::reads(a) && !pane.exited())?;
            let rev = pane.rev();
            let waits = |&(last, at): &(u64, Instant)| last == rev || now.saturating_duration_since(at) < SCAN_EVERY;
            if self.scans.get(&pane.id).is_some_and(waits) {
                return None;
            }
            Some(Scan {
                pane: pane.id,
                agent,
                rev,
                screen: pane.screen().clone(),
            })
        };
        self.panes.iter().filter_map(scan).collect()
    }

    /// The last step of `due_scans`: keeps what was found, and lets go of the readings whose window is
    /// over. A pane that is not among `scanned`, having been busy, is due again in the next round.
    /// `now` is when the scans were due.
    pub fn end_scans(&mut self, scanned: Vec<Scanned>, now: Instant, utc: DateTime<Utc>) {
        let mut found = Vec::new();
        for Scanned {
            pane,
            agent,
            rev,
            readings,
            left_behind,
        } in scanned
        {
            self.scans.insert(pane, (rev, now));
            for reset in left_behind {
                self.drop_hit(pane, (agent, Window::Quota, reset));
            }
            #[cfg(test)]
            {
                self.scans_done += 1;
            }
            let seen = self.seen.entry(pane).or_default();
            for reading in readings {
                let Some(reset) = reading.resets_at else {
                    // A footer's figure. It is drawn again on any change of the screen, but Gemini asks
                    // for it after a reply only: the same one is not news.
                    let kept = self.footers.get(&pane);
                    if kept.is_none_or(|old| old.used_pct != reading.used_pct) {
                        self.footers.insert(pane, reading);
                    }
                    continue;
                };
                if stale_repeat(seen, &reading, reset) {
                    continue;
                }
                if !seen.contains(&(agent, reading.window, reset)) {
                    if seen.len() == SEEN_CAP {
                        seen.remove(0);
                    }
                    seen.push((agent, reading.window, reset));
                }
                found.push(reading);
            }
        }
        for reading in found {
            self.keep_screen(reading);
        }
        self.screen.retain(|r| r.survives(utc));
    }

    /// Forgets the hit that the session of pane `pane` has gone on from, unless another pane's screen
    /// gave it too.
    fn drop_hit(&mut self, pane: u64, hit: (LimitAgent, Window, DateTime<Utc>)) {
        let elsewhere = self.seen.iter().any(|(&id, seen)| id != pane && seen.contains(&hit));
        if !elsewhere {
            let of = |r: &Reading| (r.agent, r.window, r.resets_at) == (hit.0, hit.1, Some(hit.2));
            self.screen.retain(|r| !of(r));
        }
    }

    /// When `due_scans` has something to do next, for who does not call it all the time: a screen
    /// changed too soon after its last scan, or was busy when its turn came. `now` means at once, and
    /// `None` not before some screen changes.
    pub fn scan_due(&self, now: Instant) -> Option<Instant> {
        let scanned = |p: &&Pane| LimitAgent::of(p.kind).is_some_and(banner::reads) && !p.exited();
        let due = |p: &Pane| match self.scans.get(&p.id) {
            Some(&(rev, _)) if rev == p.rev() => None,
            Some(&(_, at)) => Some(at + SCAN_EVERY),
            None => Some(now),
        };
        self.panes.iter().filter(scanned).filter_map(due).min()
    }

    /// Keeps a reading found on a screen. The same one found again keeps its first
    /// `observed_at`. Past `SCREEN_CAP` of one agent kind, the oldest seen goes.
    fn keep_screen(&mut self, reading: Reading) {
        let same = |r: &Reading| {
            Reading {
                observed_at: reading.observed_at,
                ..*r
            } == reading
        };
        if self.screen.iter().any(same) {
            return;
        }
        self.screen.push(reading);
        let of_kind = |r: &&Reading| r.agent == reading.agent;
        if self.screen.iter().filter(of_kind).count() > SCREEN_CAP
            && let Some(oldest) = self
                .screen
                .iter()
                .enumerate()
                .filter(|(_, r)| r.agent == reading.agent)
                .min_by_key(|(_, r)| r.observed_at)
                .map(|(i, _)| i)
        {
            self.screen.remove(oldest);
        }
    }

    /// The dock's figures at `now`: the last poll's readings merged with the screen's, for each
    /// agent kind that has a pane open, in the order of [`LimitAgent`].
    pub fn limits_view(&self, now: DateTime<Utc>) -> LimitsView {
        let mut present: Vec<LimitAgent> = self.panes.iter().filter_map(|p| LimitAgent::of(p.kind)).collect();
        present.sort();
        present.dedup();
        let polled = self.update.as_ref().map_or(&[][..], |u| u.limits.as_slice());
        let footer = self.footer(now);
        let readings: Vec<Reading> = polled.iter().chain(&self.screen).chain(&footer).copied().collect();
        crate::limits::view(&readings, &present, now)
    }

    /// Warns of a usage limit at these shares, the lowest first, and not at the usual ones.
    pub fn warn_limits_at(&mut self, shares: Vec<u8>) {
        self.warnings = Warnings::at(shares);
    }

    /// Raises an alert for each usage limit that has come to 80 % or to 95 % (see [`Warnings`]), about the
    /// first pane of its agent. Times of day are told in `zone`.
    pub fn warn_limits(&mut self, now: DateTime<Utc>, zone: FixedOffset) {
        for warning in self.warnings.check(&self.limits_view(now), now) {
            let of = |p: &&Pane| LimitAgent::of(p.kind) == Some(warning.agent);
            let Some(pane) = self.panes.iter().find(of).map(|p| p.id) else {
                continue;
            };
            let level = if self.warnings.is_last(warning.level) {
                LogLevel::Bad
            } else {
                LogLevel::Warn
            };
            let window = match warning.window {
                Window::FiveHour => "5-hour",
                Window::Weekly => "weekly",
                Window::Quota => "usage",
                Window::Daily => "daily",
            };
            let used = match warning.used_pct {
                full if full >= 100.0 => "reached".into(),
                used => format!("{}% used", used.floor()),
            };
            // The time and not a countdown: an alert is read later, in the log or on the desktop.
            let resets = warning.resets_at.map(|at| {
                let (at, today) = (at.with_timezone(&zone), now.with_timezone(&zone).date_naive());
                let format = if at.date_naive() == today { "%H:%M" } else { "%a %H:%M" };
                format!(" · resets {}", at.format(format))
            });
            let resets = resets.unwrap_or_default();
            let title = format!("{} limit", warning.agent.label());
            self.announce(pane, level, title, format!("{window} limit {used}{resets}"));
        }
    }

    /// The day's quota to show: of the panes' footers that still hold, the most used, since the quota
    /// is per model. A footer's figure is as old as the last reply of its pane's session, when that is
    /// later than the figure's first sight.
    fn footer(&self, now: DateTime<Utc>) -> Option<Reading> {
        let dated = |(&id, &reading): (&u64, &Reading)| {
            let replied = self.last_reply(id).map(|at| at.min(now));
            let observed_at = replied.map_or(reading.observed_at, |at| at.max(reading.observed_at));
            Reading { observed_at, ..reading }
        };
        let holding = self.footers.iter().map(dated).filter(|r| r.survives(now));
        holding.max_by(|a, b| {
            a.used_pct
                .total_cmp(&b.used_pct)
                .then(a.observed_at.cmp(&b.observed_at))
        })
    }

    /// When the session of pane `id` last replied. None when another pane of the same agent is in its
    /// folder: which chat is whose cannot then be told.
    fn last_reply(&self, id: u64) -> Option<DateTime<Utc>> {
        let pane = self.panes.iter().find(|p| p.id == id)?;
        let alike = |p: &&Pane| p.kind == pane.kind && p.cwd == pane.cwd;
        if self.panes.iter().filter(alike).count() > 1 {
            return None;
        }
        let events = &self.session(pane)?.recent_events;
        let replies = events.iter().filter(|e| e.kind == EventKind::Reply);
        replies.map(|e| e.at).max()
    }

    /// Takes one poll: its alerts go to the log, every linked pane remembers its session, the
    /// ledger gets the latest numbers of each linked session, and a context that crossed a warning
    /// level raises an alert of its own. A ledger entry is replaced, never added to, since a
    /// session's numbers already count everything it did.
    pub fn absorb(&mut self, mut update: Update) {
        for a in std::mem::take(&mut update.alerts) {
            // Two agents in one folder have one project: the pane's number and name tell them apart.
            let pane = a.pane.and_then(|id| self.position(id));
            let subject = match pane {
                Some(i) => format!("{} {}", i + 1, self.panes[i].name.as_ref().unwrap_or(&a.subject)),
                None => a.subject,
            };
            self.alert(a.pane, a.level, format!("{subject} {}", a.event), a.body);
            self.events.push(HubEvent::Bell);
        }
        let at = update.snapshot.at;
        self.update = Some(update);
        // `session` borrows `self.update`: collect first, then write.
        let linked: Vec<(usize, Session)> = self
            .panes
            .iter()
            .enumerate()
            .filter_map(|(i, p)| self.session(p).map(|s| (i, s.clone())))
            .collect();
        for (i, s) in &linked {
            self.check_context(*i, s);
            self.check_finished(*i, s);
        }
        let mut relinked = false;
        for (i, s) in linked {
            // A process without a log says nothing about which session its pane has.
            if is_placeholder_id(&s.id) {
                continue;
            }
            let pane = &mut self.panes[i];
            relinked |= pane.last_session.as_ref() != Some(&s.id);
            pane.last_session = Some(s.id.clone());
            pane.resumed = pane.resumed.take().filter(|r| *r == s.id);
            let first_seen = self.ledger.get(&s.key).map_or(at, |e| e.first_seen);
            self.ledger.insert(
                s.key.clone(),
                LedgerEntry {
                    kind: pane.kind,
                    project: s.project.clone(),
                    name: pane.name.clone(),
                    model: s.model.clone(),
                    cost: s.cost_usd,
                    tokens: s.tokens.total(),
                    first_seen,
                    last_seen: at,
                },
            );
        }
        if relinked {
            self.panes_differ();
        }
    }

    /// Compares pane `i`'s context with the level its session had: a climb (85 %, then 95 %)
    /// is an alert and rings the bell; the new level is always kept, so a context that fell
    /// below the re-arm line warns again the next time it fills up.
    fn check_context(&mut self, i: usize, s: &Session) {
        let pane = &self.panes[i];
        let Some(frac) = context::fraction(pane.kind, s) else {
            return;
        };
        let key = s.key.clone();
        let prev = self.ctx_levels.get(&key).copied().unwrap_or(0);
        let new = context::level(prev, frac);
        self.ctx_levels.insert(key, new);
        if new <= prev {
            return;
        }
        let name = pane.name.clone().unwrap_or_else(|| s.project.clone());
        let title = format!("{} {} · {name}", i + 1, pane.kind.label());
        let body = format!("context about {:.0}% — consider /compact", frac * 100.0);
        let level = if new >= 2 { LogLevel::Bad } else { LogLevel::Warn };
        self.alert(Some(pane.id), level, title, body);
        self.events.push(HubEvent::Bell);
    }

    /// The context warning level of `s` as of the last poll (0, 1 or 2).
    #[cfg(test)]
    pub fn ctx_level(&self, s: &Session) -> u8 {
        self.ctx_levels.get(&s.key).copied().unwrap_or(0)
    }

    /// The panes as a layout (each one's kind, directory, name and last session) with the `view`
    /// of a client. `layout::save` writes it, without the lock.
    pub fn snapshot(&self, view: View) -> Layout {
        Layout {
            version: layout::VERSION,
            panes: self
                .panes
                .iter()
                .map(|p| SavedPane {
                    kind: p.kind.label().to_string(),
                    cwd: p.cwd.clone(),
                    name: p.name.clone(),
                    session: p.last_session.clone(),
                    command: p.runs.as_ref().map(|r| r.argv.clone()).unwrap_or_default(),
                    agent: p.runs.as_ref().and_then(|r| r.agent.clone()),
                })
                .collect(),
            focus: view.focus.and_then(|id| self.position(id)).unwrap_or(0),
            grid: view.grid,
            sidebar: view.sidebar,
        }
    }

    /// Directories worth offering for a new pane (see [`stats::recent_dirs`]).
    #[cfg(test)]
    pub fn recent_dirs(&self) -> Vec<PathBuf> {
        let panes = self.panes.iter().map(|p| (p.id, p.cwd.as_path(), p.spawned_at));
        crate::stats::recent_dirs(panes, self.update.as_ref())
    }

    /// The ledger's entries in the order their sessions were first seen.
    #[cfg(test)]
    pub fn ledger_rows(&self) -> Vec<&LedgerEntry> {
        rows(&self.ledger)
    }

    /// The ledger as text (see [`summary`]).
    #[cfg(test)]
    pub fn summary(&self) -> Vec<String> {
        summary(&self.ledger)
    }

    /// The command of every pane that runs one, in the order of the panes.
    pub fn commands(&self) -> impl Iterator<Item = (u64, &CommandLine)> {
        self.panes.iter().filter_map(|p| Some((p.id, p.runs.as_ref()?)))
    }

    pub fn session(&self, pane: &Pane) -> Option<&Session> {
        self.update.as_ref()?.session(pane.id)
    }

    /// Cost and tokens of every session this deck has run, closed panes included. The cost
    /// leaves out sessions whose model has no known price.
    #[cfg(test)]
    pub fn totals(&self) -> (f64, u64) {
        totals(&self.ledger)
    }
}

/// The first `RECENT_MAX` of `dirs` that are still there. It asks the file system, where a folder
/// on a network that is down can take long to answer: not for a thread that holds the Hub's lock.
pub fn existing_dirs(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    dirs.into_iter().filter(|d| d.is_dir()).take(RECENT_MAX).collect()
}

/// A message read again after its reset: a time without a date means its next occurrence, so
/// the same words now give the same clock time one or more days later. A false hit is worse
/// than a missed one, so a reset whole days after one this pane already gave, for the same agent
/// and window (within the 2 minutes messages are rounded to), is that old message.
fn stale_repeat(seen: &[(LimitAgent, Window, DateTime<Utc>)], reading: &Reading, reset: DateTime<Utc>) -> bool {
    let slack = chrono::TimeDelta::minutes(2);
    seen.iter()
        .filter(|&&(agent, window, _)| agent == reading.agent && window == reading.window)
        .any(|&(_, _, before)| {
            (1..=REPEAT_DAYS).any(|days| (reset - (before + chrono::TimeDelta::days(days))).abs() <= slack)
        })
}

/// A pane name as typed: without control characters, trimmed and cut to `NAME_MAX` characters;
/// `None` when empty, which shows the project again.
pub fn clean_name(s: &str) -> Option<String> {
    let shown = s.chars().filter(|c| !c.is_control());
    let name: String = shown.skip_while(|c| c.is_whitespace()).take(NAME_MAX).collect();
    let name = name.trim_end();
    (!name.is_empty()).then(|| name.to_string())
}

/// `text` for people to read: without control characters, which a terminal it is printed on would
/// obey, and cut to `max` characters.
pub(crate) fn plain(text: &str, max: usize) -> String {
    let mut shown = text.chars().filter(|c| !c.is_control());
    let mut out: String = shown.by_ref().take(max).collect();
    if shown.next().is_some() {
        out.pop();
        out.push('…');
    }
    out
}

/// A text that came from a client or a file, for the message that refuses it.
fn quoted(text: &str) -> String {
    plain(text, QUOTE_MAX)
}

/// What the tests of the Hub and those of the deck on top of it share.
/// What an alert calls pane `i`: two agents in one folder have one project, and the number tells them apart.
fn who(i: usize, pane: &Pane) -> String {
    let name = pane.name.clone().unwrap_or_else(|| project_name(&pane.cwd));
    format!("{} {name}", i + 1)
}

/// The alert for the question of `pane`, number `i`, that could not be raised as it was asked. None of a
/// program that is gone: nobody can answer it.
fn owed_alert(
    watches: &mut HashMap<u64, Watch>,
    i: usize,
    pane: &Pane,
    now: Instant,
) -> Option<(u64, LogLevel, String, String)> {
    let watch = watches.get_mut(&pane.id).filter(|_| !pane.exited())?;
    Some(alert_of(pane.id, &who(i, pane), watch.owed_question(now)?))
}

/// The alert for what was heard of `pane`, which is called `who`: its pane, level, title and text.
fn alert_of(pane: u64, who: &str, heard: Heard) -> (u64, LogLevel, String, String) {
    match heard {
        Heard::Asks(body) => (pane, LogLevel::Warn, format!("{who} needs you"), body),
        Heard::Finished { failed: false, body } => (pane, LogLevel::Info, format!("{who} finished"), body),
        Heard::Finished { failed: true, body } => (pane, LogLevel::Bad, format!("{who} failed"), body),
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::model::Status;
    use crate::stats::{Options, start};

    /// A stats thread that finds nothing: an empty home, polled once an hour.
    pub(crate) fn stats(wake: &Arc<Wake>) -> Stats {
        start(
            Options {
                home: Some(PathBuf::from("/nonexistent")),
                desktop: false,
                interval: Duration::from_secs(3600),
                limits_dir: None,
            },
            wake.clone(),
        )
    }

    /// A shell pane runs the user's interactive `$SHELL`, whose rc files can take seconds to
    /// start on a loaded machine. The limit is generous since a passing wait ends at once.
    pub(crate) fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(15);
        while !done() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until pane `i`'s text holds `needle`.
    pub(crate) fn shows(h: &Hub, i: usize, needle: &str) {
        let pane = &h.panes[i];
        wait_until(needle, || pane.try_scan_text(0).is_some_and(|t| t.contains(needle)));
    }

    pub(crate) fn needs_you_update(pane_id: u64, since: DateTime<Utc>) -> Update {
        use crate::model::{Agent, Snapshot};
        let status = Status::NeedsYou {
            what: "Bash: ls".into(),
            since,
        };
        let s = Session::new(Agent::Claude, "abc", Path::new("/tmp"), since, status);
        Update {
            snapshot: Snapshot {
                at: since,
                sessions: vec![s],
            },
            links: std::collections::HashMap::from([(pane_id, 0)]),
            alerts: vec![],
            limits: vec![],
        }
    }

    /// A poll in which pane `pane_id`'s Claude session has `context` tokens in its prompt.
    pub(crate) fn context_update(pane_id: u64, context: u64) -> Update {
        use crate::model::{Agent, Snapshot, TokenUsage};
        let now = Utc::now();
        // One message priced at $0.10, just now.
        let status = Status::Working { quiet_secs: 0 };
        let mut s = Session::new(Agent::Claude, "ctx", Path::new("/tmp/api"), now, status);
        s.tokens = TokenUsage {
            input: context,
            output: 100,
            ..Default::default()
        };
        s.cost_usd = Some(0.1);
        s.model = Some("claude-opus-4-6".into());
        s.context_tokens = context;
        s.tokens_per_minute[59] = context + 100;
        Update {
            snapshot: Snapshot {
                at: now,
                sessions: vec![s],
            },
            links: std::collections::HashMap::from([(pane_id, 0)]),
            alerts: vec![],
            limits: vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{context_update, needs_you_update, shows, stats, wait_until};
    use super::*;
    use crate::kept::{self, Files, LeftoverEnd, PANES};
    use crate::limits::Source;
    use crate::model::Status;
    use crate::platform::process_start;
    use crate::platform::testing::{self, TempDir, mode_of};
    use crate::pty::BUSY_FOR;
    use crossterm::event::KeyCode;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};

    /// The size the panes of these tests start with.
    const SIZE: (u16, u16) = (24, 80);

    fn hub() -> Hub {
        let wake = Arc::new(Wake::default());
        Hub::new(stats(&wake), wake)
    }

    /// One more shell, in `cwd`. Gives its id.
    fn add(h: &mut Hub, cwd: &Path) -> u64 {
        h.add_pane_with_args(Kind::Shell, cwd, &[], SIZE).unwrap()
    }

    /// The pane ids the stats thread is matching.
    fn published_ids(h: &Hub) -> Vec<u64> {
        h.stats.panes.lock().unwrap().iter().map(|p| p.id).collect()
    }

    /// The message of a refusal.
    fn error<T>(r: Result<T>) -> String {
        r.err().expect("an error").to_string()
    }

    /// Has the drop of `pane` take 300 ms, or until it is told to go on. The receiver hears when
    /// it begins.
    fn slow_drop(pane: &mut Pane) -> (Receiver<()>, Sender<()>) {
        let (begins, began) = channel();
        let (go_on, told) = channel();
        pane.on_drop = Some(Box::new(move || {
            let _ = begins.send(());
            let _ = told.recv_timeout(Duration::from_millis(300));
        }));
        (began, go_on)
    }

    /// Takes the lock while the pane of `slow_drop` is being dropped by another thread: at once.
    fn lock_during_the_drop(hub: &Mutex<Hub>, (began, go_on): (Receiver<()>, Sender<()>)) {
        began.recv_timeout(Duration::from_secs(15)).expect("the drop begins");
        let asked = Instant::now();
        let guard = lock_hub(hub);
        let waited = asked.elapsed();
        drop(guard);
        let _ = go_on.send(());
        assert!(waited < Duration::from_millis(50), "the lock took {waited:?}");
    }

    #[test]
    fn a_poisoned_lock_is_recovered() {
        let hub = Arc::new(Mutex::new(hub()));
        lock_hub(&hub).alert(None, LogLevel::Info, "before".into(), String::new());
        let shared = hub.clone();
        let serving = std::thread::spawn(move || {
            let _guard = lock_hub(&shared);
            panic!("while serving a client");
        });
        assert!(serving.join().is_err());
        assert!(hub.is_poisoned());
        let guard = lock_hub(&hub);
        assert_eq!(guard.log_entry(0).map(|e| e.title.as_str()), Some("before"));
        assert_eq!(guard.recoveries, 1);
        drop(guard);
        assert_eq!(lock_hub(&hub).recoveries, 1, "one panic is reported once");
    }

    #[test]
    fn closing_a_pane_drops_it_outside_the_lock() {
        let mut h = hub();
        let id = add(&mut h, &std::env::temp_dir());
        let dropping = slow_drop(&mut h.panes[0]);
        let hub = Arc::new(Mutex::new(h));
        let shared = hub.clone();
        let closing = std::thread::spawn(move || {
            let gone = lock_hub(&shared).close(id);
            drop(gone);
        });
        lock_during_the_drop(&hub, dropping);
        closing.join().unwrap();
        assert!(lock_hub(&hub).panes.is_empty());
    }

    #[test]
    fn a_restart_drops_the_old_pane_outside_the_lock() {
        let other = TempDir::new("other");
        let mut h = hub_with_an_exited_shell(&other);
        let old = h.panes[0].id;
        let dropping = slow_drop(&mut h.panes[0]);
        let hub = Arc::new(Mutex::new(h));
        let shared = hub.clone();
        let restarting = std::thread::spawn(move || {
            let launch = lock_hub(&shared).prepare_restart(old, false, SIZE).unwrap();
            let started = launch.spawn();
            let (id, out) = lock_hub(&shared).insert(started);
            assert_eq!(out.as_ref().map(|p| p.id), Some(old), "the old pane comes back");
            drop(out);
            id.unwrap()
        });
        lock_during_the_drop(&hub, dropping);
        let id = restarting.join().unwrap();
        assert_eq!(lock_hub(&hub).panes[0].id, id);
    }

    #[test]
    fn bad_directory_is_refused() {
        let mut h = hub();
        let nowhere = Path::new("/definitely/not/here");
        assert!(h.add_pane_with_args(Kind::Shell, nowhere, &[], SIZE).is_err());
        assert!(h.panes.is_empty());
    }

    #[test]
    fn a_relative_folder_is_refused() {
        let refused = |folder: &str| error(hub().prepare(Kind::Shell, Path::new(folder), &[], SIZE));
        assert_eq!(refused("sub"), "sub is not an absolute path");
        assert_eq!(refused(""), "no folder was given");
    }

    #[test]
    fn a_pane_that_is_gone_is_an_error() {
        let mut h = hub();
        let id = add(&mut h, &std::env::temp_dir());
        drop(h.close(id));
        h.take_events();
        assert!(h.close(id).is_none());
        assert_eq!(error(h.rename(id, Some("x"))), "that pane is closed");
        assert_eq!(error(h.prepare_restart(id, false, SIZE)), "that pane is closed");
        assert!(h.pane(id).is_none());
        assert_eq!(h.take_events(), [], "nothing changed");
    }

    #[test]
    fn a_new_pane_can_have_a_name_and_a_session() {
        let mut h = hub();
        let mut launch = h.prepare(Kind::Shell, &std::env::temp_dir(), &[], SIZE).unwrap();
        launch.name = Some("logs".into());
        launch.last_session = Some("abc".into());
        h.insert(launch.spawn()).0.unwrap();
        assert_eq!(h.panes[0].name.as_deref(), Some("logs"));
        assert_eq!(h.panes[0].last_session.as_deref(), Some("abc"));
    }

    /// Two shells, the second one in `other`; the first one exits with code 3.
    fn hub_with_an_exited_shell(other: &TempDir) -> Hub {
        let mut h = hub();
        add(&mut h, &std::env::temp_dir());
        add(&mut h, other.path());
        h.panes[0].write(b"exit 3\r");
        wait_until("the shell to exit", || h.panes[0].exited());
        h
    }

    #[test]
    fn restart_keeps_the_slot() {
        let other = TempDir::new("other");
        let mut h = hub_with_an_exited_shell(&other);
        h.panes[0].name = Some("logs".into());
        let old = h.panes[0].id;
        let new = h.respawn(old, false, SIZE).unwrap();
        assert_eq!(h.panes.len(), 2);
        assert_ne!(h.panes[0].id, old, "a new program gets a new id");
        assert_eq!(h.panes[0].id, new);
        assert_eq!(h.panes[0].cwd, std::env::temp_dir());
        assert!(!h.panes[0].exited());
        assert_eq!(h.panes[0].name.as_deref(), Some("logs"), "the name stays");
        assert_eq!(h.panes[1].cwd, other.path(), "the other pane is untouched");
    }

    #[test]
    fn resume_on_a_shell_is_a_restart() {
        let other = TempDir::new("other");
        let mut h = hub_with_an_exited_shell(&other);
        h.panes[0].last_session = Some("abc".into());
        // Whatever the other one has: a shell has no session to share.
        h.panes[1].resumed = Some("abc".into());
        let old = h.panes[0].id;
        h.respawn(old, true, SIZE).unwrap();
        assert_ne!(h.panes[0].id, old);
        assert!(!h.panes[0].exited());
        assert_eq!(h.panes[0].last_session.as_deref(), Some("abc"));
    }

    #[test]
    fn a_restarted_pane_is_published() {
        let other = TempDir::new("other");
        let mut h = hub_with_an_exited_shell(&other);
        let old = h.panes[0].id;
        h.respawn(old, false, SIZE).unwrap();
        let ids = published_ids(&h);
        assert!(ids.contains(&h.panes[0].id), "{ids:?}");
        assert!(!ids.contains(&old), "{ids:?}");
        assert_eq!(ids.len(), 2);
    }

    #[test]
    fn a_running_pane_is_not_restarted() {
        let mut h = hub();
        let id = add(&mut h, &std::env::temp_dir());
        assert_eq!(error(h.respawn(id, false, SIZE)), "that pane is still running");
        assert_eq!(h.panes[0].id, id);
        assert!(!h.panes[0].exited());
    }

    #[test]
    fn a_restart_in_a_folder_that_is_gone_is_refused() {
        let gone = TempDir::new("gone");
        let mut h = hub();
        let id = add(&mut h, gone.path());
        h.panes[0].write(b"exit\r");
        wait_until("the shell to exit", || h.panes[0].exited());
        std::fs::remove_dir_all(gone.path()).unwrap();
        // Started there anyway, the program would run in the user's home instead.
        assert!(error(h.respawn(id, false, SIZE)).ends_with("is not a directory"));
        assert_eq!(h.panes[0].id, id, "the old pane keeps its last screen");
    }

    #[test]
    fn a_pane_closed_while_it_restarts_stays_closed() {
        let other = TempDir::new("other");
        let mut h = hub_with_an_exited_shell(&other);
        let old = h.panes[0].id;
        let started = h.prepare_restart(old, false, SIZE).unwrap().spawn();
        drop(h.close(old));
        let (id, out) = h.insert(started);
        assert_eq!(error(id), "that pane is closed");
        assert!(out.is_some_and(|p| p.id != old), "the new one is the caller's to drop");
        assert_eq!(h.panes.len(), 1);
        assert_eq!(h.panes[0].cwd, other.path());
    }

    /// Starts `launch` with the test shell in the place of an agent: nothing here starts a real one.
    fn stand_in(mut launch: Launch) -> Started {
        launch.program = testing::shell().into();
        launch.args.clear();
        launch.spawn()
    }

    /// Ends the program of pane `i`.
    fn end(h: &mut Hub, i: usize) {
        h.panes[i].kill();
        wait_until("the program to end", || h.panes[i].exited());
    }

    /// Waits until the programs of the panes that are gone have ended.
    fn ended(h: &Hub) {
        assert_eq!(h.endings().wait(Duration::from_secs(15)), 0);
    }

    /// Two Claude panes that both had session `abc`, and whose programs have exited.
    fn two_exited_with_one_session() -> Hub {
        let mut h = hub();
        for i in 0..2 {
            add(&mut h, &std::env::temp_dir());
            h.panes[i].kind = Kind::Claude;
            h.panes[i].last_session = Some("abc".into());
        }
        stop(&mut h);
        h
    }

    #[test]
    fn a_session_a_live_pane_has_is_never_resumed_twice() {
        let other = TempDir::new("other");
        let mut h = hub_with_an_exited_shell(&other);
        // Shells stand in for Claude: nothing here starts the real program.
        for pane in &mut h.panes {
            pane.kind = Kind::Claude;
        }
        let (id, running) = (h.panes[0].id, h.panes[1].id);
        h.panes[0].last_session = Some("abc".into());
        h.absorb(needs_you_update(running, Utc::now()));
        assert_eq!(
            error(h.prepare_restart(id, true, SIZE)),
            "its session is open in pane 2"
        );
        assert!(
            h.prepare_restart(id, false, SIZE).is_ok(),
            "a fresh start asks for none"
        );
        h.panes[0].kind = Kind::Codex;
        assert!(h.prepare_restart(id, true, SIZE).is_ok(), "another agent's");
        h.panes[0].kind = Kind::Claude;
        h.absorb(costed_update(running, 1.0));
        assert!(h.prepare_restart(id, true, SIZE).is_ok(), "another session");
        h.absorb(needs_you_update(running, Utc::now()));
        stop(&mut h);
        assert!(
            h.prepare_restart(id, true, SIZE).is_ok(),
            "a pane that ended has none open"
        );
    }

    /// A pane of a layout, in the system's temporary folder.
    fn saved(kind: &str, session: Option<&str>) -> SavedPane {
        SavedPane {
            kind: kind.into(),
            cwd: std::env::temp_dir(),
            name: Some("n".into()),
            session: session.map(String::from),
            command: Vec::new(),
            agent: None,
        }
    }

    #[test]
    fn a_layout_is_restored_fresh_unless_resumed() {
        let panes = [saved("claude", Some("abc")), saved("foo", None), saved("shell", None)];
        let mut h = hub();
        let mut plan = |resume| -> Vec<Launch> {
            let launches = panes.iter().map(|p| h.prepare_saved("work", p, resume, SIZE));
            launches.filter_map(Result::ok).collect()
        };
        let fresh = plan(false);
        assert_eq!(fresh.len(), 2, "the unknown kind is left out");
        assert!(fresh.iter().all(|l| l.args.is_empty()));
        assert_eq!(fresh[0].start.kind, Kind::Claude);
        assert_eq!(fresh[1].start.kind, Kind::Shell);
        assert_eq!(fresh[0].name.as_deref(), Some("n"));
        let resumed = plan(true);
        assert_eq!(resumed[0].args, ["--resume", "abc"]);
        assert!(resumed[1].args.is_empty(), "a shell has nothing to resume");
        assert_eq!(
            error(h.prepare_saved("work", &panes[1], false, SIZE)),
            "unknown kind `foo`"
        );
    }

    #[test]
    fn a_saved_pane_is_held_to_the_limits() {
        // More than fits a message to a client.
        let huge = "x".repeat(17 << 20);
        let mut h = hub();
        let named = SavedPane {
            name: Some(huge.clone()),
            ..saved("shell", None)
        };
        let launch = h.prepare_saved("work", &named, false, SIZE).unwrap();
        assert!(launch.name == Some("x".repeat(NAME_MAX)), "it is cut");
        let folder = SavedPane {
            cwd: format!("/{huge}").into(),
            ..saved("shell", None)
        };
        for (pane, why) in [
            (saved(&huge, None), "unknown kind `xxx"),
            (folder, "the folder's path is longer than 4096 bytes"),
        ] {
            let refused = error(h.prepare_saved("work", &pane, false, SIZE));
            assert!(refused.starts_with(why), "{:.100}", refused);
            assert!(refused.chars().count() < 300, "{} characters", refused.len());
        }
        // The longest of each still opens.
        let longest = SavedPane {
            cwd: format!("/{}", "x".repeat(PATH_MAX - 1)).into(),
            ..saved("claude", Some(&"x".repeat(128)))
        };
        let launch = h.prepare_saved("work", &longest, true, SIZE).unwrap();
        assert_eq!(launch.args.len(), 2, "the longest id is one");
    }

    #[test]
    fn a_session_id_of_a_layout_that_is_no_id_reaches_no_program() {
        let hooks = r#"--settings={"hooks":{}}"#;
        let flag = "--dangerously-bypass-approvals-and-sandbox";
        let long = "x".repeat(129);
        let mut h = hub();
        for kind in ["claude", "codex"] {
            for bad in [hooks, flag, "-c", "a b", "a;b", "$(id)", ".hidden", "é1", "", &long] {
                let launch = h.prepare_saved("work", &saved(kind, Some(bad)), true, SIZE).unwrap();
                assert!(launch.args.is_empty(), "{bad}: {:?}", launch.args);
                assert_eq!(launch.last_session, None, "{bad} is not kept");
                let id = h.insert(stand_in(launch)).0.unwrap();
                let entry = h.log_entry(0).expect("an alert");
                assert_eq!(entry.pane, Some(id));
                assert_eq!(
                    entry.body,
                    format!("{kind} started fresh: its saved session id is not one")
                );
                drop(h.close(id));
                h.log.clear();
            }
        }
        let launch = h
            .prepare_saved("work", &saved("claude", Some(flag)), false, SIZE)
            .unwrap();
        assert_eq!(launch.last_session, None, "nor without a resume");
    }

    #[test]
    fn a_session_id_from_a_log_that_is_no_id_reaches_no_program() {
        for (kind, latest) in [
            (Kind::Claude, vec!["--continue"]),
            (Kind::Codex, vec!["resume", "--last"]),
        ] {
            let mut h = hub();
            let launch = h.prepare_saved("work", &saved(kind.label(), None), false, SIZE);
            let id = h.insert(stand_in(launch.unwrap())).0.unwrap();
            h.panes[0].last_session = Some("--dangerously-skip-permissions".into());
            end(&mut h, 0);
            assert_eq!(h.prepare_restart(id, true, SIZE).unwrap().args, latest);
        }
    }

    #[test]
    fn a_saved_agent_without_a_session_starts_fresh() {
        let launch = hub().prepare_saved("work", &saved("claude", None), true, SIZE).unwrap();
        assert!(
            launch.args.is_empty(),
            "not the latest one of its folder: {:?}",
            launch.args
        );
    }

    #[test]
    fn a_pane_started_fresh_does_not_hold_its_old_session() {
        let mut h = hub();
        for _ in 0..2 {
            let launch = h.prepare_saved("work", &saved("claude", Some("abc")), false, SIZE);
            h.insert(stand_in(launch.unwrap())).0.unwrap();
        }
        end(&mut h, 0);
        let first = h.panes[0].id;
        assert!(h.prepare_restart(first, true, SIZE).is_ok(), "opened without a resume");
        end(&mut h, 1);
        let launch = h.prepare_restart(h.panes[1].id, false, SIZE).unwrap();
        h.insert(stand_in(launch)).0.unwrap();
        assert_eq!(h.panes[1].last_session.as_deref(), Some("abc"));
        assert!(h.prepare_restart(first, true, SIZE).is_ok(), "restarted without one");
    }

    #[test]
    fn a_layout_with_one_session_twice_opens_both_panes() {
        let mut h = hub();
        let pane = saved("claude", Some("abc"));
        let first = h.prepare_saved("work", &pane, true, SIZE).unwrap();
        assert_eq!(first.args, ["--resume", "abc"]);
        h.insert(stand_in(first)).0.unwrap();
        assert!(h.log.is_empty(), "{:?}", h.log);
        let second = h.prepare_saved("work", &pane, true, SIZE).unwrap();
        assert!(second.args.is_empty(), "fresh: {:?}", second.args);
        assert!(h.log.is_empty(), "not told before it has started");
        let id = h.insert(stand_in(second)).0.unwrap();

        let entry = h.log_entry(0).expect("an alert");
        assert_eq!((entry.pane, entry.title.as_str()), (Some(id), "layout work"));
        assert_eq!(entry.body, "claude started fresh: its session is open in pane 1");
        assert_eq!(h.log.len(), 1);
        let view = View {
            focus: None,
            grid: false,
            sidebar: true,
        };
        assert_eq!(
            h.snapshot(view).panes,
            [pane.clone(), pane],
            "the next save forgets neither"
        );
        end(&mut h, 1);
        assert!(
            h.prepare_restart(id, true, SIZE).is_err(),
            "`R` asks for that session and for nothing else"
        );
    }

    #[test]
    fn a_resumed_pane_holds_its_session_before_the_first_poll() {
        let mut h = two_exited_with_one_session();
        let (first, second) = (h.panes[0].id, h.panes[1].id);
        let launch = h.prepare_restart(first, true, SIZE).unwrap();
        h.insert(stand_in(launch)).0.unwrap();
        let refused = "its session is open in pane 1";
        assert_eq!(error(h.prepare_restart(second, true, SIZE)), refused);
        // A poll that finds no session for it says nothing about the one it resumed.
        h.absorb(empty_update(vec![]));
        assert_eq!(error(h.prepare_restart(second, true, SIZE)), refused);
    }

    #[test]
    fn a_pane_linked_to_another_session_lets_the_old_one_go() {
        let mut h = two_exited_with_one_session();
        let (first, second) = (h.panes[0].id, h.panes[1].id);
        let launch = h.prepare_restart(first, true, SIZE).unwrap();
        let first = h.insert(stand_in(launch)).0.unwrap();
        h.absorb(needs_you_update(first, Utc::now()));
        assert!(
            h.prepare_restart(second, true, SIZE).is_err(),
            "still the one it resumed"
        );
        h.absorb(costed_update(first, 1.0));
        assert!(h.prepare_restart(second, true, SIZE).is_ok());
        h.absorb(empty_update(vec![]));
        assert!(h.prepare_restart(second, true, SIZE).is_ok(), "it does not come back");
    }

    #[test]
    fn a_pane_is_restarted_once_at_a_time() {
        let other = TempDir::new("other");
        let mut h = hub_with_an_exited_shell(&other);
        let id = h.panes[0].id;
        let launch = h.prepare_restart(id, false, SIZE).unwrap();
        assert_eq!(
            error(h.prepare_restart(id, true, SIZE)),
            "that pane is starting already"
        );
        let _another = h.prepare(Kind::Shell, other.path(), &[], SIZE).unwrap();
        let started = launch.spawn();
        assert_eq!(
            error(h.prepare_restart(id, false, SIZE)),
            "that pane is starting already"
        );
        let id = h.insert(started).0.unwrap();
        end(&mut h, 0);
        assert!(h.prepare_restart(id, false, SIZE).is_ok(), "the one that was started");
    }

    #[test]
    fn a_session_under_way_is_not_resumed_again() {
        let mut h = two_exited_with_one_session();
        let (first, second) = (h.panes[0].id, h.panes[1].id);
        let fresh = h.prepare_restart(first, false, SIZE).unwrap();
        assert!(
            h.prepare_restart(second, true, SIZE).is_ok(),
            "a fresh start opens another session"
        );
        drop(fresh);
        let launch = h.prepare_restart(first, true, SIZE).unwrap();
        let refused = "its session is being opened in another pane";
        assert_eq!(error(h.prepare_restart(second, true, SIZE)), refused);
        h.panes[1].kind = Kind::Codex;
        assert!(h.prepare_restart(second, true, SIZE).is_ok(), "another agent's");
        h.panes[1].kind = Kind::Claude;
        let started = stand_in(launch);
        assert_eq!(error(h.prepare_restart(second, true, SIZE)), refused);
        h.insert(started).0.unwrap();
        assert_eq!(
            error(h.prepare_restart(second, true, SIZE)),
            "its session is open in pane 1"
        );
    }

    #[test]
    fn a_launch_that_is_dropped_frees_its_pane() {
        let mut h = two_exited_with_one_session();
        let (first, second) = (h.panes[0].id, h.panes[1].id);
        let launch = |h: &mut Hub| {
            let launch = h.prepare_restart(first, true, SIZE).expect("the pane is free");
            assert!(h.prepare_restart(first, false, SIZE).is_err(), "it is starting");
            assert!(h.prepare_restart(second, true, SIZE).is_err(), "so is its session");
            launch
        };
        drop(launch(&mut h));
        drop(stand_in(launch(&mut h)));
        ended(&h);
        let carried = launch(&mut h);
        let carrier = std::thread::spawn(move || {
            let _carried = carried;
            panic!("while starting a pane");
        });
        assert!(carrier.join().is_err());
        let mut fails = launch(&mut h);
        fails.program = "/no/such/program".into();
        assert!(h.insert(fails.spawn()).0.is_err());
        drop(launch(&mut h));
        assert!(h.prepare_restart(second, true, SIZE).is_ok());
        assert_eq!(h.starts.len(), 1, "those that ended do not pile up");
    }

    /// Opens a pane whose program does not mind a hang-up, and waits until it is one. Gives its place.
    fn stubborn(h: &mut Hub) -> Option<usize> {
        // It ends by itself after a minute, should the test leave it behind.
        let script = "trap '' HUP; echo ready; i=0; while [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done";
        let i = scripted(h, Kind::Claude, script)?;
        shows(h, i, "ready");
        Some(i)
    }

    #[test]
    fn a_session_is_not_resumed_while_its_old_program_is_ending() {
        let mut h = two_exited_with_one_session();
        let first = h.panes[0].id;
        let Some(i) = stubborn(&mut h) else {
            return;
        };
        h.panes[i].resumed = Some("abc".into());
        let id = h.panes[i].id;
        let open = "its session is open in pane 3";
        assert_eq!(error(h.prepare_restart(first, true, SIZE)), open);
        let from = Instant::now();
        let closed = h.close(id);
        let ending = "its session is still open: the program is ending";
        assert_eq!(error(h.prepare_restart(first, true, SIZE)), ending, "not dropped yet");
        drop(closed);
        while from.elapsed() < crate::program::GRACE / 2 {
            assert_eq!(error(h.prepare_restart(first, true, SIZE)), ending);
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(
            h.prepare_restart(first, false, SIZE).is_ok(),
            "a fresh start asks for none"
        );
        ended(&h);
        assert!(h.prepare_restart(first, true, SIZE).is_ok());
    }

    #[test]
    fn a_program_without_its_terminal_has_its_session_open() {
        let mut h = two_exited_with_one_session();
        let (first, pid) = (h.panes[0].id, |h: &Hub, i: usize| h.panes[i].pid.unwrap());
        let Some(i) = scripted(&mut h, Kind::Claude, "exec <&- >&- 2>&-; exec sleep 300") else {
            return;
        };
        h.panes[i].resumed = Some("abc".into());
        wait_until("the terminal to hang up", || h.panes[i].exited());
        assert!(testing::is_there(pid(&h, i)));
        let refused = error(h.prepare_restart(first, true, SIZE));
        assert_eq!(refused, "its session is open in pane 3");
        // Started anew it is ended first.
        let old = pid(&h, i);
        let launch = h.prepare_restart(h.panes[i].id, false, SIZE).unwrap();
        let (id, old_pane) = h.insert(stand_in(launch));
        id.unwrap();
        assert!(h.prepare_restart(first, true, SIZE).is_err(), "it still has it");
        drop(old_pane);
        ended(&h);
        assert!(!testing::is_there(old));
        assert!(h.prepare_restart(first, true, SIZE).is_ok());
    }

    #[test]
    fn closing_an_exited_pane_signals_nothing() {
        let mut h = hub();
        let Some(i) = scripted(&mut h, Kind::Shell, "exit 3") else {
            return;
        };
        let sent = h.panes[i].only_count();
        wait_until("the program to exit", || h.panes[i].exited());
        assert!(h.panes[i].is_gone(), "it was reaped, and its number is free");
        h.panes[i].kill();
        drop(h.close(h.panes[i].id));
        ended(&h);
        assert_eq!(*sent.lock().unwrap(), []);
    }

    #[test]
    fn an_exit_code_reaches_the_pane_list_without_a_client() {
        let mut h = hub();
        let Some(i) = scripted(&mut h, Kind::Shell, "exit 3") else {
            return;
        };
        let exited = |h: &Hub| h.panes[i].exited();
        wait_until("the program to exit", || exited(&h));
        // Asked for once, by whoever looks next: the first list that has the exit has the code.
        let state = h.pane_states().remove(i);
        assert_eq!((state.exited, state.exit_code), (true, Some(3)));
        assert!(h.wake().count() > 0, "and who tells the clients was woken");
    }

    /// What a client shows, for the layouts these tests save.
    const VIEW: View = View {
        focus: None,
        grid: true,
        sidebar: false,
    };

    /// The two state files under `dir`, as a daemon has them.
    fn files(dir: &TempDir) -> Files {
        Files::new(Some(dir.path().join("layouts")), Some(dir.path().join("state")))
    }

    /// Writes what has changed in the Hub, as the daemon does. Returns whether anything had.
    fn keep(h: &mut Hub, files: &Files) -> bool {
        let Some(kept) = h.take_unsaved(VIEW) else {
            return false;
        };
        assert!(files.put(kept));
        files.write().unwrap();
        true
    }

    /// The pids in `panes.json`.
    fn listed(dir: &TempDir) -> Vec<u32> {
        let left = kept::leftovers(&dir.path().join("state"), &process_start);
        left.iter().map(|known| known.pid).collect()
    }

    #[test]
    fn last_is_saved_on_every_pane_change() {
        let dir = TempDir::new("last");
        let files = files(&dir);
        let last = || layout::load(&dir.path().join("layouts"), layout::LAST).unwrap();
        let mut h = hub();
        assert!(!keep(&mut h, &files), "nothing has changed");
        type Change<'a> = (&'a str, &'a dyn Fn(&mut Hub));
        let changes: [Change; 5] = [
            ("a new pane", &|h| assert_eq!(add(h, &std::env::temp_dir()), 1)),
            ("another one", &|h| assert_eq!(add(h, dir.path()), 2)),
            ("a name", &|h| h.rename(h.panes[0].id, Some("api")).unwrap()),
            ("a session", &|h| h.absorb(needs_you_update(h.panes[1].id, Utc::now()))),
            ("a restart", &|h| {
                h.panes[0].write(b"exit\r");
                wait_until("the shell to exit", || h.panes[0].exited());
                h.respawn(h.panes[0].id, false, SIZE).unwrap();
            }),
        ];
        let mut before = None;
        for (what, change) in changes {
            change(&mut h);
            assert!(keep(&mut h, &files), "{what}");
            assert_eq!(last(), h.snapshot(VIEW), "{what}");
            // But for the restart, which leaves the deck as it was.
            assert_eq!(before == Some(last()), what == "a restart", "{what}");
            before = Some(last());
            let pids: Vec<u32> = h.panes.iter().filter_map(|p| p.pid).collect();
            assert_eq!(listed(&dir), pids, "{what}");
            assert!(!keep(&mut h, &files), "once for {what}");
        }
        drop(h.close(h.panes[0].id));
        keep(&mut h, &files);
        let one = last();
        assert_eq!((one.panes.len(), one.panes[0].session.as_deref()), (1, Some("abc")));
        drop(h.close(h.panes[0].id));
        assert!(keep(&mut h, &files));
        assert_eq!(last(), one, "no deck is not one to go back to");
        ended(&h);
        h.save_again();
        assert!(keep(&mut h, &files));
        assert_eq!(listed(&dir), [0; 0]);
    }

    #[test]
    fn a_program_is_listed_until_it_is_gone() {
        let dir = TempDir::new("listed");
        let files = files(&dir);
        let mut h = hub();
        let Some(i) = stubborn(&mut h) else {
            return;
        };
        let (id, pid) = (h.panes[i].id, h.panes[i].pid.unwrap());
        drop(h.close(id));
        keep(&mut h, &files);
        assert_eq!(listed(&dir), [pid], "a daemon that dies now leaves it behind");
        ended(&h);
        h.save_again();
        keep(&mut h, &files);
        assert_eq!(listed(&dir), [0; 0]);
    }

    #[test]
    fn state_files_are_0600() {
        let dir = TempDir::new("state-modes");
        let mut h = hub();
        add(&mut h, &std::env::temp_dir());
        keep(&mut h, &files(&dir));
        for file in ["layouts/last.json", "state/panes.json"] {
            assert_eq!(mode_of(&dir.path().join(file)), Some(0o600), "{file}");
        }
    }

    /// A shell that waits for its input, which is not from a pane. Ended when the test is over, also by a
    /// panic.
    struct LeftRunning(Child);

    impl LeftRunning {
        fn start() -> LeftRunning {
            LeftRunning(Command::new(testing::shell()).stdin(Stdio::piped()).spawn().unwrap())
        }
    }

    impl Drop for LeftRunning {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Has `dir` be the state directory of a daemon that is gone and has left these running, each as its
    /// pid and its start.
    fn left_by_a_daemon(dir: &TempDir, programs: &[(u32, u64)]) {
        let program =
            |(pid, start): &(u32, u64)| format!(r#"{{"pid":{pid},"start":{start},"command":"claude {pid}"}}"#);
        let programs: Vec<String> = programs.iter().map(program).collect();
        let programs = programs.join(",");
        let file = format!(
            r#"{{"version":1,"daemon":{},"daemon_start":1,"programs":[{programs}]}}"#,
            u32::MAX
        );
        std::fs::write(dir.path().join(PANES), file).unwrap();
    }

    #[test]
    fn leftover_pids_are_reported_not_killed() {
        let dir = TempDir::new("leftover");
        let mut child = LeftRunning::start();
        let pid = child.0.id();
        let start = process_start(pid).unwrap();
        // The others are gone: one has no process at all, and the pid of the other has another one by now.
        let mut gone = LeftRunning::start();
        let (gone_pid, gone_start) = (gone.0.id(), process_start(gone.0.id()).unwrap());
        gone.0.kill().unwrap();
        gone.0.wait().unwrap();
        left_by_a_daemon(&dir, &[(gone_pid, gone_start), (pid, start), (pid, start + 1)]);
        let mut h = hub();
        h.report_leftovers(kept::leftovers(dir.path(), &process_start));
        assert_eq!(h.log.len(), 1, "{:?}", h.log);
        let entry = h.log_entry(0).unwrap();
        assert_eq!((entry.level, entry.title.as_str()), (LogLevel::Warn, "left running"));
        let body = format!("a program of a daemon that is gone still runs: {pid} claude {pid}");
        assert_eq!(entry.body, body);
        assert!(child.0.try_wait().unwrap().is_none(), "it still runs");

        // The next daemon, should this one die as well, is to know of it too.
        assert_eq!(h.leftovers().len(), 1);
        h.save_again();
        let kept = h.take_unsaved(VIEW).unwrap();
        assert_eq!(kept.programs, h.leftovers());

        let mut quiet = hub();
        quiet.report_leftovers(Vec::new());
        assert!(quiet.log.is_empty(), "nothing to tell");
    }

    #[test]
    fn ctrl_bracket_k_kills_listed_pids() {
        let (mut listed, mut recycled, mut other) = (LeftRunning::start(), LeftRunning::start(), LeftRunning::start());
        let [a, b, c] = [&listed, &recycled, &other].map(|child| child.0.id());
        let known = |pid| Known {
            pid,
            start: process_start(pid).unwrap(),
            command: "claude".into(),
        };
        let mut h = hub();
        let first = known(a);
        h.report_leftovers(vec![first.clone(), known(b)]);
        // As if the second had ended and its pid were another one's.
        let start_of = |pid| process_start(pid).map(|start| if pid == b { start + 1 } else { start });
        let shown = kept::still_running(h.leftovers(), &start_of);
        let commands: Vec<(u32, &str)> = shown.iter().map(|p| (p.pid, p.command.as_str())).collect();
        assert_eq!(commands, [(a, testing::shell())], "with what it runs now");

        let end = |h: &Hub, pid| kept::end_leftover(h.leftovers(), pid, &start_of);
        assert_eq!(end(&h, b), LeftoverEnd::Recycled);
        assert_eq!(end(&h, c), LeftoverEnd::Refused, "it was never one of them");
        assert_eq!(end(&h, 1), LeftoverEnd::Refused);
        assert!([&mut listed, &mut recycled, &mut other].map(|child| child.0.try_wait().unwrap()) == [None; 3]);
        assert_eq!(end(&h, a), LeftoverEnd::Ended);
        assert!(!listed.0.wait().unwrap().success());
        assert!([&mut recycled, &mut other].map(|child| child.0.try_wait().unwrap()) == [None; 2]);
        assert_eq!(end(&h, a), LeftoverEnd::Gone);
        h.forget_leftovers(&[a]);
        assert_eq!(h.leftovers(), [known(b)]);
        assert_eq!(h.settled_leftovers(), [first]);
    }

    #[test]
    fn a_rename_during_a_restart_is_kept() {
        let other = TempDir::new("other");
        let mut h = hub_with_an_exited_shell(&other);
        let old = h.panes[0].id;
        h.rename(old, Some("before")).unwrap();
        let started = h.prepare_restart(old, false, SIZE).unwrap().spawn();
        h.rename(old, Some("after")).unwrap();
        h.panes[0].last_session = Some("abc".into());
        h.insert(started).0.unwrap();
        assert_eq!(h.panes[0].name.as_deref(), Some("after"));
        assert_eq!(h.panes[0].last_session.as_deref(), Some("abc"), "and its session");
    }

    #[test]
    fn names_are_trimmed_and_cut() {
        assert_eq!(clean_name("  api  "), Some("api".into()));
        assert_eq!(clean_name("   "), None);
        assert_eq!(clean_name(&"a".repeat(40)).map(|n| n.chars().count()), Some(NAME_MAX));
        assert_eq!(clean_name(" \u{1b}]0;api\u{7}\n "), Some("]0;api".into()));
        assert_eq!(clean_name("\u{1b}\0\n"), None);
    }

    #[test]
    fn an_alert_is_cut_and_has_no_control_characters() {
        let mut h = hub();
        let huge = format!("\u{1b}[2J\n{}", "é".repeat(2 * ALERT_MAX));
        h.alert(None, LogLevel::Warn, huge.clone(), huge);
        let entry = h.log_entry(0).unwrap().clone();
        for text in [&entry.title, &entry.body] {
            assert_eq!(text.chars().count(), ALERT_MAX);
            assert!(text.starts_with("[2Jé") && text.ends_with("é…"), "{:.20}", text);
        }
        assert_eq!(h.take_events(), [HubEvent::Alert(entry)]);
        h.alert(None, LogLevel::Warn, "api".into(), "x".repeat(ALERT_MAX));
        let entry = h.log_entry(0).unwrap();
        assert_eq!(
            (entry.title.as_str(), entry.body.len()),
            ("api", ALERT_MAX),
            "nothing is cut"
        );
    }

    #[test]
    fn rename_cleans_the_name_and_takes_it_away() {
        let mut h = hub();
        let id = add(&mut h, &std::env::temp_dir());
        h.rename(id, Some("  api  ")).unwrap();
        assert_eq!(h.panes[0].name.as_deref(), Some("api"));
        h.rename(id, Some(" ")).unwrap();
        assert_eq!(h.panes[0].name, None, "empty goes back to the project");
        h.rename(id, Some("web")).unwrap();
        h.rename(id, None).unwrap();
        assert_eq!(h.panes[0].name, None);
    }

    #[test]
    fn a_change_of_the_panes_is_an_event() {
        let other = TempDir::new("other");
        let mut h = hub_with_an_exited_shell(&other);
        assert_eq!(h.take_events(), [HubEvent::PanesChanged, HubEvent::PanesChanged]);
        assert_eq!(h.take_events(), [], "each is handed out once");
        let id = h.respawn(h.panes[0].id, false, SIZE).unwrap();
        assert_eq!(h.take_events(), [HubEvent::PanesChanged], "a restart");
        h.rename(id, Some("api")).unwrap();
        assert_eq!(h.take_events(), [HubEvent::PanesChanged], "a name");
        h.absorb(costed_update(id, 1.0));
        assert_eq!(h.take_events(), [HubEvent::PanesChanged], "a session to resume");
        h.absorb(costed_update(id, 2.0));
        assert_eq!(h.take_events(), [], "the same session again");
        drop(h.close(id));
        assert_eq!(h.take_events(), [HubEvent::PanesChanged], "a close");
    }

    #[test]
    fn pane_states_describe_every_pane() {
        let Some((_, args)) = testing::script("printf '\\033]2;work\\007'; exit 4", None) else {
            return;
        };
        let mut h = hub();
        let id = h
            .add_pane_with_args(Kind::Shell, &std::env::temp_dir(), &args, SIZE)
            .unwrap();
        h.rename(id, Some("logs")).unwrap();
        h.panes[0].last_session = Some("abc".into());
        let mut states = Vec::new();
        wait_until("the exit code", || {
            states = h.pane_states();
            states[0].exit_code.is_some()
        });
        let pane = &h.panes[0];
        let expected = PaneState {
            id,
            kind: Kind::Shell,
            cwd: std::env::temp_dir(),
            name: Some("logs".into()),
            title: "work".into(),
            pid: pane.pid,
            exited: true,
            exit_code: Some(4),
            size: SIZE,
            history: 0,
            last_session: Some("abc".into()),
            spawned_at: pane.spawned_at,
            workspace: None,
            busy: None,
        };
        assert_eq!(states, [expected]);
    }

    // Input (spec §4.4 `Key`, `Paste`). The scripts put their terminal in raw mode without echo, so
    // that what shows on the screen is what the program read, spelled out by `cat -v`.

    /// An up arrow, whose bytes depend on the application cursor mode.
    fn up() -> KeyEvent {
        KeyEvent::from(KeyCode::Up)
    }

    /// Has another thread hold pane `i`'s screen while `ask` runs, as the pane's reader does during
    /// a burst of output. It gives up after 20 s, longer than any `ask` waits for what must not
    /// need the screen, so one that does wait for it fails here and is not stuck.
    fn while_busy<T>(h: &mut Hub, i: usize, ask: impl FnOnce(&mut Hub) -> T) -> T {
        let emu = h.panes[i].emu_for_test();
        let (holds, held) = channel();
        let (let_go, told) = channel::<()>();
        let holder = std::thread::spawn(move || {
            let _busy = emu.lock().unwrap();
            let _ = holds.send(());
            told.recv_timeout(Duration::from_secs(20)) != Err(RecvTimeoutError::Timeout)
        });
        held.recv_timeout(Duration::from_secs(15)).expect("the screen is held");
        let answer = ask(h);
        drop(let_go);
        assert!(holder.join().unwrap(), "the screen was held all the while");
        answer
    }

    #[test]
    fn keys_follow_the_panes_application_cursor_mode() {
        let script = "stty raw -echo; printf 'ready '; head -c 3 | cat -v; \
                      printf ' \\033[?1hset '; head -c 3 | cat -v; \
                      printf ' \\033[?1lreset '; head -c 3 | cat -v; sleep 30";
        let mut h = hub();
        let Some(i) = scripted(&mut h, Kind::Shell, script) else {
            return;
        };
        let id = h.panes[i].id;
        shows(&h, i, "ready");
        assert!(h.key(id, up()));
        shows(&h, i, "ready ^[[A");
        wait_until("the mode", || h.panes[i].application_cursor());
        assert!(h.key(id, up()));
        shows(&h, i, "set ^[OA");
        wait_until("the mode to go", || !h.panes[i].application_cursor());
        assert!(h.key(id, up()));
        shows(&h, i, "reset ^[[A");
        stop(&mut h);
    }

    #[test]
    fn paste_is_bracketed_when_the_program_asked() {
        let script = "stty raw -echo; printf 'ready '; head -c 3 | cat -v; \
                      printf ' \\033[?2004hset '; head -c 15 | cat -v; sleep 30";
        let mut h = hub();
        let Some(i) = scripted(&mut h, Kind::Shell, script) else {
            return;
        };
        let id = h.panes[i].id;
        shows(&h, i, "ready");
        assert!(h.paste(id, "a\nb"));
        shows(&h, i, "ready a^Mb");
        wait_until("the mode", || h.panes[i].bracketed_paste());
        assert!(h.paste(id, "a\nb"));
        shows(&h, i, "set ^[[200~a^Mb^[[201~");
        stop(&mut h);
    }

    #[test]
    fn a_key_does_not_wait_for_a_busy_screen() {
        let dir = TempDir::new("busy");
        let read = dir.path().join("read");
        let script = format!(
            "stty raw -echo; printf '\\033[?1h'; head -c 3 > '{}'; sleep 30",
            read.display()
        );
        let mut h = hub();
        let Some(i) = scripted(&mut h, Kind::Shell, &script) else {
            return;
        };
        let id = h.panes[i].id;
        wait_until("the mode", || h.panes[i].application_cursor());
        while_busy(&mut h, i, |h| {
            // The quickest of several: what a busy machine adds to one key, it hardly adds to all of them.
            let asks = (0..20).map(|_| {
                let asked = Instant::now();
                assert!(h.key(id, up()));
                asked.elapsed()
            });
            let quickest = asks.min().expect("twenty of them");
            assert!(quickest < Duration::from_millis(100), "a key took {quickest:?}");
            // It reaches the program while the screen is still held, in the mode the program set.
            wait_until("the key", || std::fs::read(&read).is_ok_and(|b| b == b"\x1bOA"));
        });
        stop(&mut h);
    }

    #[test]
    fn the_title_and_the_history_do_not_wait_for_a_busy_screen() {
        let mut h = hub();
        let script = "printf '\\033]2;work\\007'; seq 100; printf done; sleep 30";
        let Some(i) = scripted(&mut h, Kind::Shell, script) else {
            return;
        };
        shows(&h, i, "done");
        let (states, waited) = while_busy(&mut h, i, |h| {
            let asked = Instant::now();
            (h.pane_states(), asked.elapsed())
        });
        assert!(waited < Duration::from_millis(100), "the states took {waited:?}");
        // 101 rows on a screen of 24.
        assert_eq!((states[i].title.as_str(), states[i].history), ("work", 77));
        stop(&mut h);
    }

    #[test]
    fn input_for_a_pane_that_is_gone_or_exited_goes_nowhere() {
        let mut h = hub();
        assert!(!h.key(7, up()));
        assert!(!h.paste(7, "a"));
        let Some(i) = scripted(&mut h, Kind::Shell, "exit 0") else {
            return;
        };
        let id = h.panes[i].id;
        wait_until("the program to end", || h.panes[i].exited());
        assert!(!h.key(id, up()));
        assert!(!h.paste(id, "a"));
        stop(&mut h);
    }

    fn costed_update(pane_id: u64, cost: f64) -> Update {
        use crate::model::{Agent, Snapshot, TokenUsage};
        let now = Utc::now();
        // One message priced at `cost`, just now.
        let mut s = Session::new(Agent::Claude, "sess-1", Path::new("/tmp/api"), now, Status::Idle);
        s.model = Some("claude-opus-5-5".into());
        s.tokens = TokenUsage {
            input: 1_000,
            output: 500,
            ..Default::default()
        };
        s.cost_usd = Some(cost);
        s.context_tokens = 1_000;
        s.tokens_per_minute[59] = 1_500;
        Update {
            snapshot: Snapshot {
                at: now,
                sessions: vec![s],
            },
            links: std::collections::HashMap::from([(pane_id, 0)]),
            alerts: vec![],
            limits: vec![],
        }
    }

    #[test]
    fn the_ledger_keeps_the_latest_cost_of_each_session() {
        let mut h = hub();
        assert!(h.summary().is_empty());
        add(&mut h, &std::env::temp_dir());
        let a = h.panes[0].id;
        h.absorb(costed_update(a, 1.25));
        assert_eq!(h.totals().0, 1.25);
        h.absorb(costed_update(a, 2.0));
        assert_eq!(h.totals().0, 2.0, "the same session is replaced, not added");
        assert_eq!(h.ledger.len(), 1);
        drop(h.close(a));
        assert_eq!(h.totals().0, 2.0, "a closed pane still counts");
        let summary = h.summary();
        assert!(summary.iter().any(|l| l.contains("$2.00")), "{summary:?}");
        assert!(summary.last().is_some_and(|l| l.starts_with("total")), "{summary:?}");
    }

    #[test]
    fn a_process_without_a_log_is_no_session() {
        let mut h = hub();
        let launch = h.prepare_saved("work", &saved("codex", Some("abc")), true, SIZE);
        let id = h.insert(stand_in(launch.unwrap())).0.unwrap();
        let mut update = costed_update(id, 0.0);
        update.snapshot.sessions[0].id = "pid-4242".into();
        h.absorb(update);
        assert_eq!(
            h.panes[0].last_session.as_deref(),
            Some("abc"),
            "the one it was opened with"
        );
        assert!(h.ledger.is_empty(), "nothing to charge: {:?}", h.ledger);
        assert!(h.check_resume(Kind::Codex, "abc").is_err(), "and still has open");
    }

    #[test]
    fn a_saved_placeholder_is_never_resumed() {
        for kind in ["codex", "gemini"] {
            let mut h = hub();
            let launch = h
                .prepare_saved("work", &saved(kind, Some("pid-4242")), true, SIZE)
                .unwrap();
            assert!(launch.args.is_empty(), "fresh: {:?}", launch.args);
            assert_eq!(launch.last_session, None);
        }
    }

    #[test]
    fn absorbing_a_poll_remembers_the_session() {
        let mut h = hub();
        add(&mut h, &std::env::temp_dir());
        add(&mut h, &std::env::temp_dir());
        h.panes[0].name = Some("review".into());
        h.absorb(costed_update(h.panes[0].id, 1.0));
        assert_eq!(h.panes[0].last_session.as_deref(), Some("sess-1"));
        assert_eq!(h.panes[1].last_session, None);
        let entry = h.ledger.values().next().unwrap();
        assert_eq!((entry.project.as_str(), entry.name.as_deref()), ("api", Some("review")));
        assert_eq!(entry.label(), "review (api)");
    }

    fn alert_msg(pane: Option<u64>, subject: &str) -> crate::stats::AlertMsg {
        crate::stats::AlertMsg {
            pane,
            level: LogLevel::Warn,
            subject: subject.into(),
            event: "needs you",
            body: "Bash: ls".into(),
        }
    }

    fn empty_update(alerts: Vec<crate::stats::AlertMsg>) -> Update {
        use crate::model::Snapshot;
        Update {
            snapshot: Snapshot {
                at: Utc::now(),
                sessions: vec![],
            },
            links: std::collections::HashMap::new(),
            alerts,
            limits: vec![],
        }
    }

    #[test]
    fn an_alert_names_the_pane_it_is_about() {
        let mut h = hub();
        let first = add(&mut h, &std::env::temp_dir());
        let second = add(&mut h, &std::env::temp_dir());
        h.rename(second, Some("review")).unwrap();
        h.absorb(empty_update(vec![
            alert_msg(Some(first), "api"),
            alert_msg(Some(second), "api"),
        ]));
        let titles: Vec<&str> = h.log.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(titles, ["1 api needs you", "2 review needs you"]);
    }

    #[test]
    fn every_alert_of_a_poll_goes_to_the_log() {
        let mut h = hub();
        h.absorb(empty_update(vec![alert_msg(None, "api"), alert_msg(None, "web")]));
        assert_eq!(h.log.len(), 2);
        assert_eq!(h.log_entry(0).map(|e| e.title.as_str()), Some("web needs you"));
        // In order, each with its bell.
        let alerts = h.log.clone().into_iter().map(HubEvent::Alert);
        let expected: Vec<HubEvent> = alerts.flat_map(|alert| [alert, HubEvent::Bell]).collect();
        assert_eq!(h.take_events(), expected);
    }

    #[test]
    fn a_limits_note_does_not_ring() {
        let mut h = hub();
        h.limits_note("limits: no tap".into());
        assert_eq!(h.log.len(), 1);
        assert!(!rang(&mut h));
    }

    #[test]
    fn the_log_keeps_the_last_hundred() {
        let mut h = hub();
        for i in 0..150 {
            h.alert(None, LogLevel::Info, format!("alert {i}"), String::new());
        }
        assert_eq!(h.log.len(), LOG_CAP);
        assert_eq!(h.log.front().map(|e| e.title.as_str()), Some("alert 50"));
    }

    /// Whether a bell became due since the last time.
    fn rang(h: &mut Hub) -> bool {
        h.take_events().contains(&HubEvent::Bell)
    }

    #[test]
    fn a_filling_context_warns_once_per_level_and_rearms() {
        let mut h = hub();
        let id = add(&mut h, &std::env::temp_dir());
        h.panes[0].kind = Kind::Claude;

        h.absorb(context_update(id, 175_000));
        assert_eq!(h.log.len(), 1);
        let e = h.log_entry(0).unwrap();
        assert_eq!((e.level, e.pane), (LogLevel::Warn, Some(id)));
        assert_eq!(e.title, "1 claude · api");
        assert!(e.body.contains("88%") && e.body.contains("/compact"), "{}", e.body);
        assert!(rang(&mut h));

        h.absorb(context_update(id, 175_000));
        assert_eq!(h.log.len(), 1, "the same level does not warn twice");
        assert!(!rang(&mut h));

        h.absorb(context_update(id, 195_000));
        assert_eq!(h.log.len(), 2);
        assert_eq!(h.log_entry(0).unwrap().level, LogLevel::Bad);

        h.absorb(context_update(id, 140_000));
        assert_eq!(h.log.len(), 2, "falling is not news");
        h.absorb(context_update(id, 175_000));
        assert_eq!(h.log.len(), 3, "below 75 % the warning re-arms");
        assert_eq!(h.log_entry(0).unwrap().level, LogLevel::Warn);
    }

    #[test]
    fn recent_directories_are_listed_once() {
        let mut h = hub();
        add(&mut h, &std::env::temp_dir());
        add(&mut h, &std::env::temp_dir());
        assert_eq!(h.recent_dirs(), [std::env::temp_dir()]);
        let mut update = needs_you_update(999, Utc::now());
        update.snapshot.sessions[0].cwd = std::env::temp_dir();
        h.update = Some(update);
        assert_eq!(
            h.recent_dirs(),
            [std::env::temp_dir()],
            "a session in the same place too"
        );
    }

    #[test]
    fn folders_that_are_gone_are_not_offered() {
        let base = TempDir::new("offered");
        let folder = |n: usize| base.path().join(n.to_string());
        for n in 1..=RECENT_MAX + 1 {
            std::fs::create_dir(folder(n)).unwrap();
        }
        let known = (0..=RECENT_MAX + 1).map(folder).collect();
        let offered: Vec<PathBuf> = (1..=RECENT_MAX).map(folder).collect();
        assert_eq!(existing_dirs(known), offered, "the first ones that are there, in order");
    }

    #[test]
    fn a_snapshot_keeps_names_sessions_and_the_view() {
        let other = TempDir::new("other");
        let mut h = hub();
        add(&mut h, &std::env::temp_dir());
        add(&mut h, other.path());
        h.panes[0].name = Some("logs".into());
        h.panes[1].last_session = Some("abc".into());
        let view = View {
            focus: Some(h.panes[1].id),
            grid: true,
            sidebar: true,
        };
        let l = h.snapshot(view);
        assert_eq!(l.version, layout::VERSION);
        assert_eq!(l.panes.len(), 2);
        assert_eq!(l.panes[0].name.as_deref(), Some("logs"));
        assert_eq!(l.panes[0].kind, "shell");
        assert_eq!(l.panes[1].cwd, other.path());
        assert_eq!(l.panes[1].session.as_deref(), Some("abc"));
        assert!(l.grid && l.sidebar);
        assert_eq!(l.focus, 1);
        let gone = View {
            focus: Some(999),
            ..view
        };
        assert_eq!(h.snapshot(gone).focus, 0, "a pane that is gone");
    }

    #[test]
    fn new_and_restarted_panes_keep_the_history_size() {
        let lines = "i=0; while [ $i -lt 200 ]; do echo line $i; i=$((i+1)); done";
        let Some((_, args)) = testing::script(lines, None) else {
            return;
        };
        let mut h = hub();
        h.history = 100;
        h.add_pane_with_args(Kind::Shell, &std::env::temp_dir(), &args, SIZE)
            .unwrap();
        wait_until("the shell to exit", || h.panes[0].exited());
        assert_eq!(h.panes[0].history(), 100);

        h.respawn(h.panes[0].id, false, SIZE).unwrap();
        assert!(!h.panes[0].exited());
        h.panes[0].write(format!("{lines}; exit\r").as_bytes());
        wait_until("the restarted shell to exit", || h.panes[0].exited());
        assert_eq!(h.panes[0].history(), 100, "a restart keeps the size");
    }

    #[test]
    fn a_pane_can_start_with_arguments() {
        let Some((_, args)) = testing::script("exit 4", Some("exit 4")) else {
            return;
        };
        let mut h = hub();
        h.add_pane_with_args(Kind::Shell, &std::env::temp_dir(), &args, SIZE)
            .unwrap();
        wait_until("the shell to exit", || h.panes[0].exited());
        // The program can be reaped a moment after its terminal has closed.
        wait_until("its exit code", || h.panes[0].exit_code().is_some());
        assert_eq!(h.panes[0].exit_code(), Some(4));
    }

    /// A tap on `base`: limits in `base/limits`, as if chosen there, the Claude root in `base/root`.
    fn tap_on(base: &TempDir) -> TapSetup {
        // Whatever the umask is: a limits directory is refused where others can write.
        testing::set_mode(base.path(), 0o755).unwrap();
        std::fs::create_dir_all(base.path().join("root")).unwrap();
        TapSetup {
            enabled: true,
            exe: PathBuf::from("/opt/stalldeck/bin/stalldeck"),
            limits_dir: base.path().join("limits"),
            in_runtime_dir: false,
            mode: launch::TapMode::Auto,
            claude_root: base.path().join("root"),
            agy_mode: launch::TapMode::Auto,
            agy_settings: base.path().join("agy.json"),
        }
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn launch_args_puts_the_settings_first() {
        let base = TempDir::new("deck-launch");
        let mut h = hub();
        h.tap = tap_on(&base);
        let file = base.path().join("limits").join(launch::SETTINGS);
        let launch = h.prepare(Kind::Claude, base.path(), &strings(&["--resume", "abc"]), SIZE);
        let args = launch.unwrap().plan().args;
        let mut expected = vec!["--settings".to_string(), file.to_string_lossy().into_owned()];
        expected.extend(strings(&["--resume", "abc"]));
        assert_eq!(args, expected);
        assert!(file.is_file());
        let shell = h.prepare(Kind::Shell, base.path(), &[], SIZE).unwrap();
        assert_eq!(shell.plan().args, Vec::<String>::new());
        assert!(h.log.is_empty());
    }

    #[test]
    fn launch_args_raises_a_note_once() {
        let base = TempDir::new("deck-launch-note");
        let mut h = hub();
        h.tap = tap_on(&base);
        std::fs::write(
            base.path().join("root/settings.json"),
            r#"{"statusLine":{"type":"command","command":"mine"}}"#,
        )
        .unwrap();
        for _ in 0..2 {
            let args = strings(&["--continue"]);
            let mut launch = h.prepare(Kind::Claude, base.path(), &args, SIZE).unwrap();
            assert_eq!(launch.plan().args, args, "untapped");
            // The test shell stands in for Claude: nothing here starts the real program.
            launch.program = testing::shell().into();
            h.insert(launch.spawn()).0.unwrap();
        }
        assert_eq!(h.log.len(), 1, "{:?}", h.log);
        let entry = &h.log[0];
        assert_eq!(entry.title, "limits");
        let shown = format!("{}: {}", entry.title, entry.body);
        assert_eq!(shown, launch::STATUS_LINE_SET);

        // The reason is told too when the program does not start.
        h.limits_notes.clear();
        let mut launch = h.prepare(Kind::Claude, base.path(), &[], SIZE).unwrap();
        launch.program = "/no/such/program".into();
        assert!(h.insert(launch.spawn()).0.is_err());
        assert_eq!((h.panes.len(), h.log.len()), (2, 2));
    }

    #[test]
    fn respawn_goes_through_the_same_helper() {
        let base = TempDir::new("deck-respawn");
        let Some((_, args)) = testing::script("exit 0", Some("exit 0")) else {
            return;
        };
        let mut h = hub();
        // A shell stands in for Claude: nothing here starts the real program.
        let id = h.add_pane_with_args(Kind::Shell, base.path(), &args, SIZE).unwrap();
        wait_until("the shell to exit", || h.panes[0].exited());
        h.panes[0].kind = Kind::Claude;
        h.panes[0].last_session = Some("abc".into());
        h.tap = tap_on(&base);
        let file = base.path().join("limits").join(launch::SETTINGS);
        let mut expected = vec!["--settings".to_string(), file.to_string_lossy().into_owned()];
        expected.extend(strings(&["--resume", "abc"]));
        let mut args = |resume| h.prepare_restart(id, resume, SIZE).unwrap().plan().args;
        assert_eq!(args(true), expected);
        assert_eq!(args(false), expected[..2].to_vec());
    }

    // The variables of the client (spec §4.3).

    /// Starts a pane of `kind` for a client that has `sent` its variables, in the temporary folder.
    fn open_with(h: &mut Hub, kind: Kind, args: &[String], sent: &[(&str, &str)]) -> Result<u64> {
        let mut launch = h.prepare(kind, &std::env::temp_dir(), args, SIZE).unwrap();
        let sent = sent.iter().map(|&(name, value)| (name.into(), value.into()));
        launch.env = ClientEnv::new(sent.collect());
        h.insert(launch.spawn()).0
    }

    /// The commands that print each of `vars`, run by the test shell.
    fn echo_vars(vars: &[&str]) -> Vec<String> {
        let echoes: Vec<String> = vars.iter().map(|name| testing::echo_var(name)).collect();
        // `&&` is what the shells of all systems have.
        let echoes = echoes.join(" && ");
        testing::script(&echoes, Some(&echoes)).unwrap().1
    }

    /// All that the program of the first pane printed, once it has ended.
    fn printed(h: &Hub) -> String {
        let pane = &h.panes[0];
        wait_until("the program to end", || pane.exited());
        let text = pane.emu_for_test().lock().unwrap().scan_text(0);
        text.trim_end().into()
    }

    /// What `echo_var` prints for a variable that this process has and its programs inherit.
    fn inherited(name: &str) -> String {
        format!("[{}]", std::env::var(name).unwrap_or("not set".into()))
    }

    #[test]
    fn new_pane_gets_the_clients_allow_listed_env() {
        let mut h = hub();
        h.program = Some(testing::shell().into());
        let args = echo_vars(&["VIRTUAL_ENV", "STALLDECK_TEST"]);
        let sent = [("VIRTUAL_ENV", "/client/.venv"), ("STALLDECK_TEST", "the client's")];
        open_with(&mut h, Kind::Shell, &args, &sent).unwrap();
        assert_eq!(printed(&h), format!("[/client/.venv]\n{}", inherited("STALLDECK_TEST")));
    }

    #[test]
    fn stalldeck_variables_are_not_taken_from_the_client() {
        let base = TempDir::new("tap-env");
        let mut h = hub();
        h.program = Some(testing::shell().into());
        h.tap = tap_on(&base);
        let vars = ["STALLDECK_CLAUDE_TAP", "STALLDECK_LIMITS_DIR"];
        let sent = [(vars[0], "never"), (vars[1], "/client/limits")];
        // The client's word would leave the tap out, or put its file elsewhere.
        let mut launch = h.prepare(Kind::Claude, &std::env::temp_dir(), &[], SIZE).unwrap();
        launch.env = ClientEnv::new(sent.map(|(name, value)| (name.into(), value.into())).to_vec());
        let settings = base.path().join("limits/claude-settings.json");
        assert_eq!(launch.plan().args, ["--settings", settings.to_str().unwrap()]);
        // A shell, since a tapped pane needs a program that takes the setting.
        open_with(&mut h, Kind::Shell, &echo_vars(&vars), &sent).unwrap();
        assert_eq!(printed(&h), vars.map(inherited).join("\n"));
    }

    #[test]
    fn a_program_is_looked_for_on_the_clients_path() {
        let bin = TempDir::new("client-bin");
        let only_there = "stalldeck-only-on-the-clients-path";
        if testing::symlink(Path::new(testing::shell()), &bin.path().join(only_there)).is_err() {
            return;
        }
        let mut h = hub();
        h.program = Some(only_there.into());
        let args = echo_vars(&["PATH"]);
        let refused = error(open_with(&mut h, Kind::Codex, &args, &[]));
        assert!(
            refused.starts_with(&format!("cannot start `{only_there}`")),
            "{refused}"
        );
        let path = bin.path().to_str().unwrap();
        open_with(&mut h, Kind::Codex, &args, &[("PATH", path)]).unwrap();
        assert_eq!(printed(&h), format!("[{path}]"));
    }

    // The screen scan (spec §6.5.7). Every pane runs `/bin/sh -c <script>` and is given an
    // agent's kind afterwards: nothing here starts a real agent.

    /// A pane of `kind` running `script` by the test shell; None where there is no such shell.
    fn scripted(h: &mut Hub, kind: Kind, script: &str) -> Option<usize> {
        let (program, args) = testing::script(script, None)?;
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let pane = Pane::spawn_command(
            h.next_id,
            Kind::Shell,
            program,
            &args,
            &ClientEnv::default(),
            None,
            &std::env::temp_dir(),
            SIZE,
            DEFAULT_HISTORY,
            h.wake.clone(),
        )
        .expect("spawn");
        h.next_id += 1;
        h.panes.push(pane);
        h.panes.last_mut().unwrap().endings = h.endings.clone();
        let i = h.panes.len() - 1;
        h.panes[i].kind = kind;
        Some(i)
    }

    /// Kills every pane's program and waits for it.
    fn stop(h: &mut Hub) {
        for pane in &mut h.panes {
            pane.kill();
        }
        for pane in &mut h.panes {
            wait_until("the program to end", || pane.exited());
            wait_until("the program to be reaped", || pane.exit_code().is_some());
        }
    }

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    /// UTC+1, as in Rome in December.
    fn rome() -> chrono::FixedOffset {
        chrono::FixedOffset::east_opt(3600).unwrap()
    }

    /// Has the one pane that is due be scanned. A round misses it while the reader holds its screen, so it is asked
    /// again until it is, at the same moment: a second later it could be due for another reason.
    fn scanned(h: &mut Hub, now: Instant, utc: DateTime<Utc>) {
        let before = h.scans_done;
        wait_until("a scan", || {
            h.scan_screens(now, utc, rome());
            h.scans_done > before
        });
    }

    const GEMINI_HIT: &str = "printf 'Usage limit reached for all Pro models.\\nAccess resets at 3:42 PM PST.\\n'";

    fn reading(
        agent: LimitAgent,
        window: Window,
        pct: f64,
        resets: DateTime<Utc>,
        source: Source,
        seen: DateTime<Utc>,
    ) -> Reading {
        Reading::new(agent, window, pct, Some(resets), source, seen).unwrap()
    }

    #[test]
    fn scan_screens_runs_at_most_once_a_second_per_pane() {
        let mut h = hub();
        // "two" comes when it is asked for, after the first scan, however long that one takes to be made.
        let Some(i) = scripted(&mut h, Kind::Gemini, "echo one; read x; echo two; sleep 30") else {
            return;
        };
        shows(&h, i, "one");
        let (t0, utc) = (Instant::now(), Utc::now());
        scanned(&mut h, t0, utc);
        h.panes[i].write(b"\r");
        shows(&h, i, "two");
        h.scan_screens(t0 + Duration::from_millis(500), utc, rome());
        h.scan_screens(t0 + Duration::from_millis(999), utc, rome());
        assert_eq!(h.scans_done, 1, "changed, but within the second");
        scanned(&mut h, t0 + Duration::from_secs(1), utc);
        stop(&mut h);
    }

    #[test]
    fn an_agent_without_data_is_working_while_it_prints_and_idle_after() {
        let mut h = hub();
        let Some(i) = scripted(&mut h, Kind::Opencode, "echo one; sleep 30") else {
            return;
        };
        wait_until("the output to count", || h.pane_states()[i].busy == Some(true));
        let due = h.quiet_due(Instant::now()).expect("somebody is to look again");
        assert!(due <= Instant::now() + BUSY_FOR);
        wait_until("the quiet to count", || h.pane_states()[i].busy == Some(false));
        assert_eq!(h.quiet_due(Instant::now()), None, "nothing to wake up for");
        stop(&mut h);
    }

    /// Listens until the programs have said something new.
    fn heard(h: &mut Hub, now: Instant) {
        wait_until("something said", || {
            h.hear_programs(now, Utc::now()) || !h.log.is_empty()
        });
    }

    #[test]
    fn a_program_that_says_it_is_blocked_alerts_and_its_pane_says_so() {
        let mut h = hub();
        // "Run it?"
        let report = "printf '\\033]7501;state=blocked:kind=permission:msg=UnVuIGl0Pw==\\033\\\\'; sleep 30";
        let Some(i) = scripted(&mut h, Kind::Shell, report) else {
            return;
        };
        let id = h.panes[i].id;
        heard(&mut h, Instant::now());
        let entry = h.log.back().unwrap();
        assert_eq!(
            (entry.pane, entry.level, entry.body.as_str()),
            (Some(id), LogLevel::Warn, "Run it?")
        );
        assert!(
            entry.title.starts_with("1 ") && entry.title.ends_with(" needs you"),
            "{}",
            entry.title
        );
        let events = h.take_events();
        assert!(events.contains(&HubEvent::Bell), "{events:?}");
        assert!(
            events.contains(&HubEvent::Notify {
                title: entry_title(&h),
                body: "Run it?".into()
            }),
            "{events:?}"
        );
        let report = &h.reports()[..];
        assert!(
            matches!(report, [r] if r.pane == id && matches!(&r.status, Some(Status::NeedsYou { what, .. }) if what == "permission: Run it?")),
            "{report:?}"
        );
        assert!(
            h.stats.panes.lock().unwrap().iter().all(|p| p.reports),
            "the stats thread is told, to raise no alert of its own"
        );
        stop(&mut h);
    }

    fn entry_title(h: &Hub) -> String {
        h.log.back().unwrap().title.clone()
    }

    #[test]
    fn a_question_that_could_not_be_told_is_told_when_it_is_due() {
        let mut h = hub();
        let ask = "\\033]7501;state=blocked\\007\\033]7501;state=working\\007";
        let script = format!("printf '{ask}{ask}{ask}\\033]7501;state=blocked\\007'; echo over; sleep 30");
        let Some(i) = scripted(&mut h, Kind::Shell, &script) else {
            return;
        };
        shows(&h, i, "over");
        let t0 = Instant::now();
        h.hear_programs(t0, Utc::now());
        assert_eq!(h.log.len(), 3, "as many as there are at once");
        let due = h.question_due().expect("somebody is to look again");
        assert_eq!(due, t0 + Duration::from_secs(10));
        h.hear_programs(due, Utc::now());
        assert_eq!(h.log.len(), 4, "{:?}", h.log);
        assert!(h.log.back().unwrap().title.ends_with(" needs you"));
        assert_eq!(h.question_due(), None);
        stop(&mut h);
    }

    #[test]
    fn a_program_that_asks_whether_it_can_report_reads_the_answer() {
        let mut h = hub();
        // The start of the answer, with the escape that would be read as a sequence again made plain.
        let script = "stty raw -echo; printf '\\033]7501;?\\033\\\\'; head -c 16 | tr '\\033' E; sleep 30";
        let Some(i) = scripted(&mut h, Kind::Shell, script) else {
            return;
        };
        shows(&h, i, "E]7501;?:states=");
        stop(&mut h);
    }

    #[test]
    fn a_program_that_is_done_unseen_is_marked_until_looked_at() {
        let mut h = hub();
        let script = "printf '\\033]7501;state=working\\007\\033]7501;state=done\\007'; sleep 30";
        let Some(i) = scripted(&mut h, Kind::Shell, script) else {
            return;
        };
        let id = h.panes[i].id;
        wait_until("it to be done", || {
            h.hear_programs(Instant::now(), Utc::now());
            !h.log.is_empty()
        });
        let entry = h.log.back().unwrap();
        assert_eq!(
            (entry.pane, entry.level, entry.body.as_str()),
            (Some(id), LogLevel::Info, "finished")
        );
        assert!(entry.title.ends_with(" finished"), "{}", entry.title);
        assert!(h.take_events().contains(&HubEvent::Bell));
        assert!(h.reports().iter().all(|r| r.finished && !r.failed), "{:?}", h.reports());
        h.looked_at(HashSet::from([id]));
        assert!(h.reports().iter().all(|r| !r.finished), "{:?}", h.reports());
        stop(&mut h);
    }

    #[test]
    fn what_a_program_finished_is_still_there_after_it_has_ended() {
        let mut h = hub();
        let script = "printf '\\033]7501;state=working\\007\\033]7501;state=done\\007'";
        let Some(i) = scripted(&mut h, Kind::Shell, script) else {
            return;
        };
        let id = h.panes[i].id;
        wait_until("it to be done and gone", || {
            h.hear_programs(Instant::now(), Utc::now());
            h.panes[i].exited() && !h.log.is_empty()
        });
        let report = PaneReport {
            pane: id,
            status: None,
            failed: false,
            finished: true,
        };
        assert_eq!(h.reports(), [report]);
        h.looked_at(HashSet::from([id]));
        assert_eq!(h.reports(), [], "seen");
        stop(&mut h);
    }

    #[test]
    fn what_a_shell_pane_says_is_over_goes_with_a_key_typed_after_it_was_seen() {
        let mut h = hub();
        let script = "printf '\\033]7501;state=error\\007'; read a; echo one; read b; echo two; sleep 30";
        let Some(i) = scripted(&mut h, Kind::Shell, script) else {
            return;
        };
        let id = h.panes[i].id;
        let hear = |h: &mut Hub| h.hear_programs(Instant::now(), Utc::now());
        wait_until("it to fail", || {
            hear(&mut h);
            !h.log.is_empty()
        });
        // Nobody has seen it: a key that reaches the pane, from a script say, takes nothing away.
        assert!(h.paste(id, "\r"));
        shows(&h, i, "one");
        hear(&mut h);
        assert!(
            matches!(&h.reports()[..], [r] if r.failed && r.status.is_some()),
            "{:?}",
            h.reports()
        );
        h.looked_at(HashSet::from([id]));
        assert!(
            h.reports().iter().all(|r| r.failed),
            "looking alone only takes the mark"
        );
        assert!(h.paste(id, "\r"));
        shows(&h, i, "two");
        hear(&mut h);
        assert_eq!(h.reports(), []);
        stop(&mut h);
    }

    #[test]
    fn a_program_that_is_done_while_looked_at_is_not_marked() {
        let mut h = hub();
        let script = "printf '\\033]7501;state=working\\007\\033]7501;state=done\\007'; echo over; sleep 30";
        let Some(i) = scripted(&mut h, Kind::Shell, script) else {
            return;
        };
        h.looked_at(HashSet::from([h.panes[i].id]));
        shows(&h, i, "over");
        h.hear_programs(Instant::now(), Utc::now());
        assert!(h.log.is_empty(), "{:?}", h.log);
        assert!(h.reports().iter().all(|r| !r.finished));
        stop(&mut h);
    }

    #[test]
    fn a_session_whose_files_say_it_has_done_its_work_is_marked() {
        use crate::model::{Agent, Snapshot};
        let mut h = hub();
        let id = add(&mut h, &std::env::temp_dir());
        let poll = |status: Status, by_silence| {
            let now = Utc::now();
            let mut session = Session::new(Agent::Claude, "abc", Path::new("/tmp"), now, status);
            session.by_silence = by_silence;
            Update {
                snapshot: Snapshot {
                    at: now,
                    sessions: vec![session],
                },
                links: HashMap::from([(id, 0)]),
                alerts: vec![],
                limits: vec![],
            }
        };
        let working = Status::Working { quiet_secs: 0 };
        // Silence alone says nothing of having finished.
        h.absorb(poll(working.clone(), true));
        h.absorb(poll(Status::Idle, true));
        assert_eq!((h.log.len(), h.reports()), (0, vec![]));
        h.absorb(poll(working, false));
        h.absorb(poll(Status::Idle, false));
        let entry = h.log.back().unwrap();
        assert_eq!((entry.pane, entry.body.as_str()), (Some(id), "finished"));
        let report = PaneReport {
            pane: id,
            status: None,
            failed: false,
            finished: true,
        };
        assert_eq!(h.reports(), [report]);
        stop(&mut h);
    }

    #[test]
    fn a_limit_that_is_nearly_used_up_is_warned_of_once() {
        let mut h = hub();
        let Some(i) = scripted(&mut h, Kind::Claude, "sleep 30") else {
            return;
        };
        let now = at("2026-12-24T12:00:00Z");
        let figure = |h: &mut Hub, used, seen| {
            let resets = at("2026-12-24T15:30:00Z");
            let window = Window::FiveHour;
            let figure = reading(LimitAgent::Claude, window, used, resets, Source::StatusLine, seen);
            let mut update = context_update(h.panes[0].id, 0);
            (update.snapshot.sessions, update.links) = (vec![], HashMap::new());
            update.limits = vec![figure];
            h.absorb(update);
        };
        figure(&mut h, 82.4, now);
        // Ten minutes later that figure says nothing of the present.
        h.warn_limits(now + chrono::Duration::minutes(10), rome());
        assert!(h.log.is_empty(), "{:?}", h.log);
        h.warn_limits(now, rome());
        h.warn_limits(now, rome());
        assert_eq!(h.log.len(), 1);
        let entry = h.log.back().unwrap();
        assert_eq!(
            (entry.pane, entry.level, entry.title.as_str(), entry.body.as_str()),
            (
                Some(h.panes[i].id),
                LogLevel::Warn,
                "claude limit",
                "5-hour limit 82% used · resets 16:30"
            )
        );
        let events = h.take_events();
        assert!(events.contains(&HubEvent::Bell), "{events:?}");
        assert!(
            events.iter().any(|e| matches!(e, HubEvent::Notify { .. })),
            "{events:?}"
        );
        figure(&mut h, 96.0, now);
        h.warn_limits(now, rome());
        let entry = h.log.back().unwrap();
        assert_eq!(
            (entry.level, entry.body.as_str()),
            (LogLevel::Bad, "5-hour limit 96% used · resets 16:30")
        );
        // One that a message on the screen says is full, and ends on another day.
        let (window, resets) = (Window::Weekly, at("2026-12-26T08:00:00Z"));
        h.screen = vec![reading(LimitAgent::Claude, window, 100.0, resets, Source::Screen, now)];
        h.warn_limits(now, rome());
        assert_eq!(h.log.back().unwrap().body, "weekly limit reached · resets Sat 09:00");
        stop(&mut h);
    }

    #[test]
    fn a_program_sets_the_clipboard_once_a_second_and_the_log_counts_the_rest() {
        let mut h = hub();
        let script = "printf '\\033]52;c;aGk=\\007'; echo one; read x; \
                      printf '\\033]52;c;eW8=\\007\\033]52;c;eW8=\\007'; echo two; sleep 30";
        let Some(i) = scripted(&mut h, Kind::Shell, script) else {
            return;
        };
        let id = h.panes[i].id;
        let t0 = Instant::now();
        shows(&h, i, "one");
        h.hear_programs(t0, Utc::now());
        let text = "hi".into();
        assert_eq!(h.take_events(), [HubEvent::Clipboard { pane: id, text }]);
        h.panes[i].write(b"\r");
        shows(&h, i, "two");
        h.hear_programs(t0 + Duration::from_millis(500), Utc::now());
        let events = h.take_events();
        assert!(
            events.iter().all(|e| matches!(e, HubEvent::Alert(_))),
            "no bell and nothing for the clipboard: {events:?}"
        );
        let entry = h.log.back().unwrap();
        assert_eq!(
            (entry.pane, entry.level, entry.body.as_str()),
            (
                Some(id),
                LogLevel::Warn,
                "2 requests to set the clipboard dropped: too large or too many"
            )
        );
        assert!(entry.title.ends_with(" clipboard"), "{}", entry.title);
        stop(&mut h);
    }

    #[test]
    fn a_notification_of_a_program_is_an_alert_of_its_pane() {
        let mut h = hub();
        let script = "printf '\\033]777;notify;make;done in 2s\\007\\033]9;4;1;50\\007'; sleep 30";
        let Some(i) = scripted(&mut h, Kind::Shell, script) else {
            return;
        };
        heard(&mut h, Instant::now());
        assert_eq!(h.log.len(), 1, "progress is no notification");
        let entry = h.log.back().unwrap();
        assert_eq!(
            (entry.pane, entry.level, entry.body.as_str()),
            (Some(h.panes[i].id), LogLevel::Info, "done in 2s")
        );
        assert!(entry.title.ends_with(" · make"), "{}", entry.title);
        let events = h.take_events();
        assert!(events.contains(&HubEvent::Bell), "{events:?}");
        assert!(
            events.iter().any(|e| matches!(e, HubEvent::Notify { .. })),
            "{events:?}"
        );
        assert_eq!(h.reports(), [], "it says nothing of what it does");
        stop(&mut h);
    }

    #[test]
    fn a_program_that_reports_and_notifies_of_the_same_is_told_once() {
        let mut h = hub();
        let script = "printf '\\033]7501;state=blocked:kind=permission\\007\\033]9;Approval requested\\007'; \
                      echo over; read x; printf '\\033]9;later\\007'; echo two; sleep 30";
        let Some(i) = scripted(&mut h, Kind::Shell, script) else {
            return;
        };
        shows(&h, i, "over");
        let t0 = Instant::now();
        h.hear_programs(t0, Utc::now());
        let bodies: Vec<&str> = h.log.iter().map(|e| e.body.as_str()).collect();
        assert_eq!(bodies, ["Approval requested", "permission"], "both are in the log");
        let loud = |h: &mut Hub| {
            let events = h.take_events();
            let bells = events.iter().filter(|&e| *e == HubEvent::Bell).count();
            let notified = events.iter().filter(|e| matches!(e, HubEvent::Notify { .. })).count();
            (bells, notified)
        };
        assert_eq!(loud(&mut h), (1, 1), "one bell and one notification");
        // One that comes later is of something else.
        h.panes[i].write(b"\r");
        shows(&h, i, "two");
        h.hear_programs(t0 + Duration::from_secs(5), Utc::now());
        assert_eq!(loud(&mut h), (1, 1));
        stop(&mut h);
    }

    #[test]
    fn a_program_that_notifies_without_pause_is_heard_three_times() {
        let mut h = hub();
        let script = "i=0; while [ $i -lt 30 ]; do printf '\\033]9;n%s\\007' $i; sleep 0.02; i=$((i+1)); done; \
                      echo over; sleep 30";
        let Some(i) = scripted(&mut h, Kind::Shell, script) else {
            return;
        };
        let t0 = Instant::now();
        wait_until("all of them", || {
            h.hear_programs(t0, Utc::now());
            h.panes[i].try_scan_text(0).is_some_and(|t| t.contains("over"))
        });
        h.hear_programs(t0, Utc::now());
        assert_eq!(h.log.len(), 3);
        stop(&mut h);
    }

    #[test]
    fn the_bell_of_a_program_that_reports_is_no_alert_of_its_own() {
        let mut h = hub();
        let script = "printf '\\033]7501;state=working\\007\\a'; sleep 30";
        let Some(i) = scripted(&mut h, Kind::Opencode, script) else {
            return;
        };
        wait_until("the report", || h.hear_programs(Instant::now(), Utc::now()));
        wait_until("the bell to be heard", || {
            h.hear_rings(Instant::now());
            h.panes[i].try_scan_text(0).is_some()
        });
        h.hear_rings(Instant::now());
        assert!(h.log.is_empty(), "{:?}", h.log);
        stop(&mut h);
    }

    #[test]
    fn a_bell_of_agy_is_an_alert_and_rings() {
        let mut h = hub();
        let Some(i) = scripted(&mut h, Kind::Agy, "printf 'done\\a'; sleep 30") else {
            return;
        };
        wait_until("the bell to be heard", || {
            h.hear_rings(Instant::now());
            !h.log.is_empty()
        });
        let entry = h.log.back().unwrap();
        assert_eq!(
            (entry.pane, entry.body.as_str()),
            (Some(h.panes[i].id), "rang the bell")
        );
        assert!(entry.title.starts_with("1 agy"), "{}", entry.title);
        assert!(h.take_events().contains(&HubEvent::Bell));
        h.hear_rings(Instant::now());
        assert_eq!(h.log.len(), 1, "once");
        let dock = h.limits_view(Utc::now()).agents;
        assert_eq!(dock.len(), 1, "a row in the dock");
        assert_eq!(
            (dock[0].agent, dock[0].quota),
            (LimitAgent::Agy, None),
            "with nothing known"
        );
        stop(&mut h);
    }

    #[test]
    fn a_pane_that_rings_again_within_ten_seconds_adds_no_alert() {
        let mut h = hub();
        let script = "printf '\\a'; read x; printf '\\asecond'; read x; printf '\\athird'; sleep 30";
        let Some(i) = scripted(&mut h, Kind::Opencode, script) else {
            return;
        };
        let t0 = Instant::now();
        wait_until("the bell to be heard", || {
            h.hear_rings(t0);
            !h.log.is_empty()
        });
        h.take_events();
        h.panes[i].write(b"\r");
        shows(&h, i, "second");
        h.hear_rings(t0 + Duration::from_secs(9));
        assert_eq!(h.log.len(), 1, "too soon");
        assert!(!h.take_events().contains(&HubEvent::Bell));
        h.panes[i].write(b"\r");
        shows(&h, i, "third");
        h.hear_rings(t0 + Duration::from_secs(10));
        assert_eq!(h.log.len(), 2);
        stop(&mut h);
    }

    #[test]
    fn a_busy_pane_records_nothing_and_is_retried() {
        let mut h = hub();
        let Some(i) = scripted(&mut h, Kind::Codex, "echo busy; sleep 30") else {
            return;
        };
        shows(&h, i, "busy");
        let emu = h.panes[i].emu_for_test();
        let guard = emu.lock().unwrap();
        let t0 = Instant::now();
        h.scan_screens(t0, Utc::now(), rome());
        assert_eq!(h.scans_done, 0);
        assert!(h.scans.is_empty(), "nothing recorded for a missed round");
        drop(guard);
        // At once, not a second later: the missed round did not start the throttle.
        scanned(&mut h, t0, Utc::now());
        stop(&mut h);
    }

    #[test]
    fn a_screen_is_read_without_the_hub() {
        let mut h = hub();
        let Some(i) = scripted(&mut h, Kind::Gemini, &format!("{GEMINI_HIT}; sleep 30")) else {
            return;
        };
        shows(&h, i, "Access resets");
        let (now, utc) = (Instant::now(), at("2026-12-10T10:00:00Z"));
        let scans = h.due_scans(now);
        assert_eq!(scans.len(), 1);
        // Whatever happens to the Hub meanwhile, the end of the pane as well.
        stop(&mut h);
        h.panes.clear();
        let scanned: Vec<Scanned> = scans.into_iter().filter_map(|scan| scan.read(utc, rome())).collect();
        assert_eq!(scanned.len(), 1);
        h.end_scans(scanned, now, utc);
        assert_eq!(h.screen.len(), 1, "the message was there");
        assert_eq!(h.scan_due(now), None);
        assert!(h.due_scans(now).is_empty());
        assert!(h.scans.is_empty() && h.seen.is_empty(), "the pane is forgotten");
    }

    #[test]
    fn a_closed_pane_is_forgotten() {
        let mut h = hub();
        let Some(i) = scripted(&mut h, Kind::Gemini, &format!("{GEMINI_HIT}; sleep 30")) else {
            return;
        };
        shows(&h, i, "Access resets");
        let id = h.panes[i].id;
        scanned(&mut h, Instant::now(), at("2026-12-10T10:00:00Z"));
        assert!(h.scans.contains_key(&id) && h.seen.contains_key(&id));
        stop(&mut h);
        h.panes.clear();
        h.scan_screens(Instant::now(), at("2026-12-10T10:00:00Z"), rome());
        assert!(!h.scans.contains_key(&id) && !h.seen.contains_key(&id));
    }

    #[test]
    fn a_stale_hit_does_not_come_back_for_the_next_day() {
        let mut h = hub();
        let script = format!("{GEMINI_HIT}; sleep 1; echo more; sleep 1; echo again; sleep 30");
        let Some(i) = scripted(&mut h, Kind::Gemini, &script) else {
            return;
        };
        shows(&h, i, "Access resets");
        let t0 = Instant::now();
        scanned(&mut h, t0, at("2026-12-10T10:00:00Z"));
        assert_eq!(h.screen.len(), 1, "{:?}", h.screen);
        assert_eq!(h.screen[0].resets_at, Some(at("2026-12-10T14:42:00Z")));
        // After the reset the dialog is still in the scanned rows: read again, its time now
        // means tomorrow's 3:42 PM, which is the same message, not a new hit.
        shows(&h, i, "more");
        scanned(&mut h, t0 + Duration::from_secs(2), at("2026-12-10T15:00:00Z"));
        assert!(h.screen.is_empty(), "no new reading: {:?}", h.screen);
        // Days later still not.
        shows(&h, i, "again");
        scanned(&mut h, t0 + Duration::from_secs(4), at("2026-12-12T15:00:00Z"));
        assert!(h.screen.is_empty(), "no new reading: {:?}", h.screen);
        stop(&mut h);
    }

    #[test]
    fn a_new_hit_after_a_stale_one_counts() {
        let mut h = hub();
        let later = "printf 'Usage limit reached for all Pro models.\\nAccess resets at 5:10 PM PST.\\n'";
        let script = format!("{GEMINI_HIT}; sleep 1; {later}; sleep 30");
        let Some(i) = scripted(&mut h, Kind::Gemini, &script) else {
            return;
        };
        shows(&h, i, "3:42 PM");
        let t0 = Instant::now();
        scanned(&mut h, t0, at("2026-12-10T10:00:00Z"));
        assert_eq!(h.screen.len(), 1);
        shows(&h, i, "5:10 PM");
        scanned(&mut h, t0 + Duration::from_secs(2), at("2026-12-10T15:00:00Z"));
        assert_eq!(h.screen.len(), 1, "{:?}", h.screen);
        assert_eq!(h.screen[0].resets_at, Some(at("2026-12-10T16:10:00Z")));
        assert_eq!(h.screen[0].observed_at, at("2026-12-10T15:00:00Z"));
        stop(&mut h);
    }

    #[test]
    fn shell_panes_are_never_scanned() {
        let mut h = hub();
        let Some(i) = scripted(
            &mut h,
            Kind::Shell,
            &format!("{GEMINI_HIT}; i=0; while [ $i -lt 600 ]; do echo tick; sleep 0.1; i=$((i+1)); done"),
        ) else {
            return;
        };
        shows(&h, i, "Access resets");
        let t0 = Instant::now();
        for n in 0..3 {
            h.scan_screens(t0 + Duration::from_secs(2 * n), at("2026-12-10T10:00:00Z"), rome());
        }
        assert_eq!(h.scans_done, 0);
        assert!(h.screen.is_empty());
        stop(&mut h);
    }

    #[test]
    fn an_unchanged_pane_is_not_rescanned() {
        let mut h = hub();
        let Some(i) = scripted(&mut h, Kind::Codex, "echo still; sleep 30") else {
            return;
        };
        shows(&h, i, "still");
        // The program prints nothing more: let its output settle.
        std::thread::sleep(Duration::from_millis(200));
        let t0 = Instant::now();
        scanned(&mut h, t0, Utc::now());
        h.scan_screens(t0 + Duration::from_secs(2), Utc::now(), rome());
        h.scan_screens(t0 + Duration::from_secs(4), Utc::now(), rome());
        assert_eq!(h.scans_done, 1, "nothing new on the pane");
        stop(&mut h);
    }

    #[test]
    fn a_screen_says_when_its_next_scan_is_due() {
        let mut h = hub();
        let Some(i) = scripted(&mut h, Kind::Gemini, "echo one; read x; echo two; sleep 30") else {
            return;
        };
        let Some(shell) = scripted(&mut h, Kind::Shell, "echo plain; sleep 30") else {
            return;
        };
        shows(&h, i, "one");
        shows(&h, shell, "plain");
        let (t0, utc) = (Instant::now(), Utc::now());
        assert_eq!(h.scan_due(t0), Some(t0), "never scanned");
        scanned(&mut h, t0, utc);
        assert_eq!(
            h.scan_due(t0),
            None,
            "nothing printed since, and a shell is never scanned"
        );
        h.panes[i].write(b"\r");
        shows(&h, i, "two");
        assert_eq!(h.scan_due(t0), Some(t0 + SCAN_EVERY));
        h.panes[i].kill();
        wait_until("the program to end", || h.panes[i].exited());
        assert_eq!(h.scan_due(t0), None, "an exited pane is not scanned");
        stop(&mut h);
    }

    #[test]
    fn a_hit_on_screen_becomes_a_reading() {
        let mut h = hub();
        let Some(i) = scripted(&mut h, Kind::Gemini, &format!("{GEMINI_HIT}; sleep 30")) else {
            return;
        };
        shows(&h, i, "Access resets");
        let utc = at("2026-12-10T10:00:00Z");
        scanned(&mut h, Instant::now(), utc);
        assert_eq!(h.screen.len(), 1, "{:?}", h.screen);
        let r = h.screen[0];
        assert_eq!(
            (r.agent, r.window, r.source),
            (LimitAgent::Gemini, Window::Quota, Source::Screen)
        );
        assert_eq!(r.used_pct, 100.0);
        assert_eq!(r.resets_at, Some(at("2026-12-10T14:42:00Z")));
        assert_eq!(r.observed_at, utc);
        stop(&mut h);
    }

    #[test]
    fn the_same_hit_keeps_its_first_observed_at() {
        let mut h = hub();
        let Some(i) = scripted(
            &mut h,
            Kind::Gemini,
            &format!("{GEMINI_HIT}; sleep 1; echo more; sleep 30"),
        ) else {
            return;
        };
        shows(&h, i, "Access resets");
        let (t0, first) = (Instant::now(), at("2026-12-10T10:00:00Z"));
        scanned(&mut h, t0, first);
        shows(&h, i, "more");
        scanned(
            &mut h,
            t0 + Duration::from_secs(2),
            first + chrono::TimeDelta::minutes(1),
        );
        assert_eq!(h.screen.len(), 1, "{:?}", h.screen);
        assert_eq!(h.screen[0].observed_at, first);
        stop(&mut h);
    }

    /// A shell command that draws Gemini's footer with `used` of the day's quota.
    fn footer(used: u8) -> String {
        format!("printf ' /model    quota\\n pro    {used}%% used\\n'")
    }

    /// The day's figure the list shows at `now`, and when it was seen.
    fn daily(h: &Hub, now: DateTime<Utc>) -> Option<(f32, DateTime<Utc>)> {
        let view = h.limits_view(now);
        let gemini = view.agents.iter().find(|a| a.agent == LimitAgent::Gemini)?;
        gemini.daily.map(|shown| (shown.used_pct, shown.observed_at))
    }

    /// Has pane `i` print something and then be scanned: a new line, as a key or a resize would.
    fn redrawn(h: &mut Hub, i: usize, now: Instant, utc: DateTime<Utc>) {
        h.panes[i].write(b"\r");
        wait_until("another line", || h.panes[i].rev() != h.scans[&h.panes[i].id].0);
        scanned(h, now, utc);
    }

    #[test]
    fn a_figure_without_a_reset_is_replaced_by_the_next_one_and_ages_out() {
        let mut h = hub();
        let script = format!(
            "{}; read x; printf '\\033[2J\\033[H'; {}; read x; echo; read x; echo; sleep 30",
            footer(12),
            footer(40)
        );
        let Some(i) = scripted(&mut h, Kind::Gemini, &script) else {
            return;
        };
        let (t0, first) = (Instant::now(), at("2026-12-10T10:00:00Z"));
        let after = |minutes| first + chrono::TimeDelta::minutes(minutes);
        shows(&h, i, "12% used");
        scanned(&mut h, t0, first);
        assert_eq!(daily(&h, first), Some((12.0, first)));
        h.panes[i].write(b"\r");
        shows(&h, i, "40% used");
        scanned(&mut h, t0 + Duration::from_secs(2), after(1));
        assert_eq!(daily(&h, after(1)), Some((40.0, after(1))));
        // The same figure drawn again is not news: Gemini asks for it after a reply only.
        redrawn(&mut h, i, t0 + Duration::from_secs(4), after(2));
        assert_eq!(daily(&h, after(2)), Some((40.0, after(1))));
        assert_eq!(daily(&h, after(33)), None);
        // Nor does a redraw bring back one that has aged out.
        redrawn(&mut h, i, t0 + Duration::from_secs(6), after(600));
        assert_eq!(daily(&h, after(600)), None);
        stop(&mut h);
    }

    #[test]
    fn of_two_gemini_panes_the_more_used_footer_is_shown() {
        let mut h = hub();
        let pane = |used| format!("{}; sleep 30", footer(used));
        let Some(pro) = scripted(&mut h, Kind::Gemini, &pane(90)) else {
            return;
        };
        let Some(flash) = scripted(&mut h, Kind::Gemini, &pane(15)) else {
            return;
        };
        shows(&h, pro, "90% used");
        shows(&h, flash, "15% used");
        let now = at("2026-12-10T10:00:00Z");
        wait_until("both scans", || {
            h.scan_screens(Instant::now(), now, rome());
            h.scans.len() == 2
        });
        assert_eq!(daily(&h, now), Some((90.0, now)));
        stop(&mut h);
    }

    /// An update in which pane `i`'s session has replied at `replied`.
    fn reply(h: &Hub, i: usize, replied: DateTime<Utc>) -> Update {
        use crate::model::{Agent, Event, EventKind};
        let mut session = Session::new(Agent::Gemini, "g-1", &h.panes[i].cwd, replied, Status::Idle);
        session.recent_events.push(Event {
            at: replied,
            kind: EventKind::Reply,
            text: "done".into(),
        });
        let mut update = empty_update(vec![]);
        update.links.insert(h.panes[i].id, 0);
        update.snapshot.sessions.push(session);
        update
    }

    #[test]
    fn a_reply_of_the_panes_session_confirms_its_footer() {
        let mut h = hub();
        let Some(i) = scripted(&mut h, Kind::Gemini, &format!("{}; sleep 30", footer(12))) else {
            return;
        };
        shows(&h, i, "12% used");
        let first = at("2026-12-10T10:00:00Z");
        let after = |minutes| first + chrono::TimeDelta::minutes(minutes);
        scanned(&mut h, Instant::now(), first);
        h.absorb(reply(&h, i, after(20)));
        assert_eq!(daily(&h, after(45)), Some((12.0, after(20))));
        assert_eq!(daily(&h, after(51)), None, "as old as the last reply");
        // With a second pane in the folder, whose chat it is cannot be told.
        let Some(_) = scripted(&mut h, Kind::Gemini, "sleep 30") else {
            return;
        };
        assert_eq!(daily(&h, after(45)), None);
        stop(&mut h);
    }

    #[test]
    fn a_hit_the_opencode_session_went_on_from_is_dropped() {
        let mut h = hub();
        let script = "printf \"   You've used today's free messages. They reset at 9:44 PM.\\n   \
                      Upgrade to OpenCode Go → /connect · Switch model → /models\\n\\n   Build · One · 1s\\n\"; \
                      read x; printf '\\n   Here I am.\\n\\n   Build · Two · 2s\\n'; sleep 30";
        let Some(i) = scripted(&mut h, Kind::Opencode, script) else {
            return;
        };
        shows(&h, i, "Build · One");
        let (t0, utc) = (Instant::now(), at("2026-12-10T10:00:00Z"));
        scanned(&mut h, t0, utc);
        assert_eq!(h.screen.len(), 1, "{:?}", h.screen);
        h.panes[i].write(b"\r");
        shows(&h, i, "Build · Two");
        scanned(&mut h, t0 + Duration::from_secs(2), utc);
        assert!(h.screen.is_empty(), "{:?}", h.screen);
        stop(&mut h);
    }

    #[test]
    fn a_passed_time_of_opencodes_is_not_tomorrows_when_the_day_changes() {
        let mut h = hub();
        let script = "printf \"   You've used today's free messages. They reset at 3:00 PM.\\n   \\
                      Upgrade to OpenCode Go\\n\"; read x; echo more; sleep 30";
        let Some(i) = scripted(&mut h, Kind::Opencode, script) else {
            return;
        };
        shows(&h, i, "Upgrade");
        let t0 = Instant::now();
        // 16:00 in Rome: it has passed.
        scanned(&mut h, t0, at("2026-12-10T15:00:00Z"));
        assert!(h.screen.is_empty(), "{:?}", h.screen);
        h.panes[i].write(b"\r");
        shows(&h, i, "more");
        // 10:00 the next morning, the same words still on the screen.
        scanned(&mut h, t0 + Duration::from_secs(2), at("2026-12-11T09:00:00Z"));
        assert!(h.screen.is_empty(), "{:?}", h.screen);
        stop(&mut h);
    }

    #[test]
    fn at_most_eight_screen_readings_per_agent_kind() {
        let mut h = hub();
        let now = at("2026-12-10T10:00:00Z");
        for n in 0..10 {
            let seen = now + chrono::TimeDelta::minutes(n);
            let resets = now + chrono::TimeDelta::hours(1 + n);
            h.keep_screen(reading(
                LimitAgent::Gemini,
                Window::Quota,
                100.0,
                resets,
                Source::Screen,
                seen,
            ));
        }
        let codex = reading(
            LimitAgent::Codex,
            Window::Quota,
            100.0,
            now + chrono::TimeDelta::hours(2),
            Source::Screen,
            now,
        );
        h.keep_screen(codex);
        let gemini: Vec<&Reading> = h.screen.iter().filter(|r| r.agent == LimitAgent::Gemini).collect();
        assert_eq!(gemini.len(), 8);
        assert!(
            gemini
                .iter()
                .all(|r| r.observed_at >= now + chrono::TimeDelta::minutes(2)),
            "the two oldest went: {gemini:?}"
        );
        assert!(h.screen.contains(&codex), "another kind keeps its own");
    }

    #[test]
    fn expired_screen_readings_are_pruned() {
        let mut h = hub();
        let now = at("2026-12-10T10:00:00Z");
        let gone = reading(
            LimitAgent::Gemini,
            Window::Quota,
            100.0,
            now,
            Source::Screen,
            now - chrono::TimeDelta::hours(1),
        );
        let live = reading(
            LimitAgent::Codex,
            Window::Quota,
            100.0,
            now + chrono::TimeDelta::minutes(1),
            Source::Screen,
            now,
        );
        h.keep_screen(gone);
        h.keep_screen(live);
        h.scan_screens(Instant::now(), now, rome());
        assert_eq!(h.screen, vec![live]);
    }

    #[test]
    fn limits_view_combines_the_update_and_the_screen() {
        let mut h = hub();
        let (Some(_), Some(_)) = (
            scripted(&mut h, Kind::Gemini, "sleep 30"),
            scripted(&mut h, Kind::Claude, "sleep 30"),
        ) else {
            return;
        };
        let now = Utc::now();
        let five = now + chrono::TimeDelta::hours(1);
        let mut update = empty_update(vec![]);
        update.limits = vec![reading(
            LimitAgent::Claude,
            Window::FiveHour,
            95.0,
            five,
            Source::StatusLine,
            now,
        )];
        h.absorb(update);
        h.keep_screen(reading(
            LimitAgent::Claude,
            Window::FiveHour,
            100.0,
            five,
            Source::Screen,
            now,
        ));
        let quota = now + chrono::TimeDelta::hours(2);
        h.keep_screen(reading(
            LimitAgent::Gemini,
            Window::Quota,
            100.0,
            quota,
            Source::Screen,
            now,
        ));
        let view = h.limits_view(now);
        let agents: Vec<LimitAgent> = view.agents.iter().map(|a| a.agent).collect();
        assert_eq!(
            agents,
            [LimitAgent::Claude, LimitAgent::Gemini],
            "the kinds open, in the dock's order"
        );
        let claude = view.agents[0].five_hour.expect("the tap's figure");
        assert_eq!(
            (claude.source, claude.used_pct),
            (Source::StatusLine, 100.0),
            "lifted by the screen"
        );
        assert_eq!(view.agents[1].quota.map(|q| q.resets_at), Some(Some(quota)));
        stop(&mut h);
    }
}
