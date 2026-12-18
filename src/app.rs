//! Deck state and key handling. The terminal and the event loop live in main.rs.

use crate::context;
use crate::keys;
use crate::layout::{self, Layout, SavedPane};
use crate::limits::launch::{self, TapSetup};
use crate::limits::{LimitsView, Reading, Window, banner};
use crate::model::{self as fmt, Agent, Session, Status};
use crate::platform;
use crate::pty::{DEFAULT_HISTORY, Kind, Pane};
use crate::stats::{PaneInfo, Stats, Update};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, FixedOffset, Local, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// How long an alert or error stays in the footer.
const FLASH_FOR: Duration = Duration::from_secs(8);
/// The longest name a pane can be given.
pub const NAME_MAX: usize = 24;
/// How many alerts the log keeps; the oldest go first.
pub const LOG_CAP: usize = 100;
/// How many recent directories the new pane dialog offers.
pub const RECENT_MAX: usize = 8;
/// A pane's screen is scanned for limit messages at most this often (spec §6.5.7).
const SCAN_EVERY: Duration = Duration::from_secs(1);
/// The history rows a scan reads besides the screen.
const SCAN_ROWS: usize = 200;
/// The screen readings kept per agent kind.
const SCREEN_CAP: usize = 8;
/// The resets remembered per pane, to know an old message read again (`stale_repeat`).
const SEEN_CAP: usize = 32;
/// How many days later an old message's time can resolve to: a reset is never read further
/// ahead than a week and an hour.
const REPEAT_DAYS: i64 = 8;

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
        input: String,
        cands: Vec<String>,
        sel: Option<usize>,
        recent: bool,
    },
    /// Typing a new name for the focused pane.
    Rename {
        input: String,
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
    ConfirmQuit,
    Help,
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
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

    /// The byte sent to the program when the prefix is pressed twice.
    pub fn byte(self) -> u8 {
        keys::encode(KeyEvent::new(KeyCode::Char(self.0), KeyModifiers::CONTROL), false)
            .first()
            .copied()
            .unwrap_or(0)
    }
}

pub struct Deck {
    pub panes: Vec<Pane>,
    pub focus: usize,
    /// All panes tiled, instead of only the focused one.
    pub grid: bool,
    /// In the grid, the focused pane shown alone for a while; `z` or `Enter` tiles again.
    pub zoom: bool,
    pub sidebar: bool,
    pub mode: Mode,
    pub prefix: Prefix,
    pub update: Option<Update>,
    pub flash: Option<(String, Instant)>,
    pub launch_cwd: PathBuf,
    /// Inner size (rows, cols) a new pane starts with; refreshed on every draw.
    pub pane_size: (u16, u16),
    /// Whether each of `Kind::ALL` can be started: its program is on `PATH`. Read once, at
    /// start; a shell is always available.
    pub available: [bool; 4],
    /// Every session linked to a pane so far, by `Session::key()`, with its latest numbers.
    pub ledger: BTreeMap<String, LedgerEntry>,
    /// The alerts so far, oldest first, at most `LOG_CAP`.
    pub log: VecDeque<LogEntry>,
    /// Alerts that arrived since the log was last opened.
    pub unread: usize,
    /// Lines of scrollback every pane started from now on keeps (`--history`): new panes,
    /// panes of a restored layout, restarts and resumes all go through `Pane::spawn_command`
    /// here.
    pub history: usize,
    /// Whether a context warning rings the terminal bell (`--no-bell` turns it off).
    pub bell: bool,
    /// A bell is due: the main loop rings it after the next frame and clears this.
    pub pending_bell: bool,
    /// The context warning level of each session, by `Session::key()` (see `context::level`).
    pub ctx_levels: HashMap<String, u8>,
    /// Where layouts are saved (see `layout::dir`); `None` when there is no home to keep them
    /// in, and then nothing is saved.
    pub layouts_dir: Option<PathBuf>,
    /// How a Claude pane is tapped for its limits (spec §6.5.5); off until `main` sets it.
    pub tap: TapSetup,
    /// The limits notes raised so far, each raised once.
    limits_notes: HashSet<String>,
    /// Limit messages found on the agents' screens (spec §6.5.7), at most `SCREEN_CAP` per
    /// agent kind; kept after the message goes, until its window is over.
    screen: Vec<Reading>,
    /// Per pane id, the `Pane::rev` last scanned and when.
    scans: HashMap<u64, (u64, Instant)>,
    /// Per pane id, the (agent, window, reset) of every reading its screen gave, kept after
    /// the reset passes, at most `SEEN_CAP`: a message still on screen read again later.
    seen: HashMap<u64, Vec<(Agent, Window, DateTime<Utc>)>>,
    /// How many times a pane's text was scanned.
    #[cfg(test)]
    scans_done: usize,
    stats: Stats,
    dirty: Arc<AtomicBool>,
    next_id: u64,
}

impl Deck {
    pub fn new(prefix: Prefix, stats: Stats, dirty: Arc<AtomicBool>, launch_cwd: PathBuf) -> Self {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let available = Kind::ALL.map(|k| k == Kind::Shell || platform::on_path(&k.program(), &path));
        Self {
            panes: Vec::new(),
            focus: 0,
            grid: false,
            zoom: false,
            sidebar: true,
            mode: Mode::Normal,
            prefix,
            update: None,
            flash: None,
            launch_cwd,
            pane_size: (24, 80),
            available,
            ledger: BTreeMap::new(),
            log: VecDeque::new(),
            unread: 0,
            history: DEFAULT_HISTORY,
            bell: false,
            pending_bell: false,
            ctx_levels: HashMap::new(),
            layouts_dir: None,
            tap: TapSetup::off(),
            limits_notes: HashSet::new(),
            screen: Vec::new(),
            scans: HashMap::new(),
            seen: HashMap::new(),
            #[cfg(test)]
            scans_done: 0,
            stats,
            dirty,
            next_id: 1,
        }
    }

    /// Whether `kind`'s program was found on `PATH`.
    pub fn available(&self, kind: Kind) -> bool {
        Kind::ALL
            .iter()
            .position(|&k| k == kind)
            .is_some_and(|i| self.available[i])
    }

    pub fn flash(&mut self, text: impl Into<String>) {
        self.flash = Some((text.into(), Instant::now()));
    }

    /// Records an alert: into the log (the oldest goes past `LOG_CAP`), counted as unread
    /// unless the log is open, and shown in the footer as `title: body`. With the log open the
    /// selection moves down with the entry it was on, since it counts from the newest; when
    /// that entry was the oldest and fell off, it stays on the oldest.
    pub fn alert(&mut self, pane: Option<u64>, level: LogLevel, title: String, body: String) {
        self.flash(format!("{title}: {body}"));
        if self.log.len() == LOG_CAP {
            self.log.pop_front();
        }
        self.log.push_back(LogEntry {
            at: Local::now(),
            pane,
            level,
            title,
            body,
        });
        match &mut self.mode {
            Mode::Log { sel } => *sel = (*sel + 1).min(self.log.len() - 1),
            _ => self.unread += 1,
        }
    }

    /// The log entry `sel` places from the newest, as the log dialog lists them.
    pub fn log_entry(&self, sel: usize) -> Option<&LogEntry> {
        self.log.len().checked_sub(sel + 1).and_then(|i| self.log.get(i))
    }

    pub fn current_flash(&self) -> Option<&str> {
        self.flash
            .as_ref()
            .filter(|(_, at)| at.elapsed() < FLASH_FOR)
            .map(|(t, _)| t.as_str())
    }

    /// The arguments `kind`'s program starts with in `cwd`, given `args`: what the deck's two
    /// spawn sites, a new pane and a restart, both pass to `Pane::spawn_command`. A Claude pane
    /// gets the limits tap first (spec §6.5.5); a reason not to is raised once as an alert.
    pub fn launch_args(&mut self, kind: Kind, cwd: &Path, args: &[String]) -> Vec<String> {
        let plan = launch::plan(&self.tap, kind, cwd, args);
        if let Some(note) = plan.note {
            self.limits_note(note);
        }
        plan.args
    }

    /// Raises `note` (`limits: ...`) as an alert titled `limits`, once per deck.
    pub fn limits_note(&mut self, note: String) {
        if self.limits_notes.insert(note.clone()) {
            let body = note.strip_prefix("limits: ").unwrap_or(&note).to_string();
            self.alert(None, LogLevel::Warn, "limits".into(), body);
        }
    }

    /// Starts `kind` in `cwd` and focuses it.
    pub fn add_pane(&mut self, kind: Kind, cwd: &Path) -> Result<()> {
        self.add_pane_with_args(kind, cwd, &[])
    }

    /// Starts `kind`'s program with `args` (like `Kind::resume_args`) in `cwd`, and focuses it.
    /// A relative `cwd` is taken from the folder the deck was started in and kept absolute, so
    /// a saved layout opens the same folders wherever it is restored from.
    pub fn add_pane_with_args(&mut self, kind: Kind, cwd: &Path, args: &[String]) -> Result<()> {
        let joined = self.launch_cwd.join(cwd);
        let cwd = std::path::absolute(&joined).unwrap_or(joined);
        let cwd = cwd.as_path();
        if !cwd.is_dir() {
            bail!("{} is not a directory", cwd.display());
        }
        let args = self.launch_args(kind, cwd, args);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let pane = Pane::spawn_command(
            self.next_id,
            kind,
            kind.program(),
            &args,
            cwd,
            self.pane_size,
            self.history,
            self.dirty.clone(),
        )?;
        self.next_id += 1;
        self.panes.push(pane);
        self.focus = self.panes.len() - 1;
        self.publish_panes();
        Ok(())
    }

    pub fn close_focused(&mut self) {
        if self.focus < self.panes.len() {
            self.panes.remove(self.focus);
            self.focus = self.focus.min(self.panes.len().saturating_sub(1));
            self.publish_panes();
        }
    }

    /// Starts pane `i`'s program again in the same slot, kind and directory, under a new id.
    /// With `resume` the agent is asked to continue its last session. The old pane is
    /// dropped, which kills what is left of its program; its name and last session stay.
    fn respawn(&mut self, i: usize, resume: bool) -> Result<()> {
        let args = self.respawn_args(i, resume)?;
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let old = &self.panes[i];
        let kind = old.kind;
        let mut pane = Pane::spawn_command(
            self.next_id,
            kind,
            kind.program(),
            &args,
            &old.cwd,
            self.pane_size,
            self.history,
            self.dirty.clone(),
        )?;
        pane.name = old.name.clone();
        pane.last_session = old.last_session.clone();
        self.next_id += 1;
        self.panes[i] = pane;
        self.focus = i;
        self.publish_panes();
        Ok(())
    }

    /// The arguments pane `i`'s program starts again with: the resume ones with `resume`.
    fn respawn_args(&mut self, i: usize, resume: bool) -> Result<Vec<String>> {
        let old = self.panes.get(i).context("no pane to restart")?;
        let (kind, cwd) = (old.kind, old.cwd.clone());
        let args = if resume {
            kind.resume_args(old.last_session.as_deref())
        } else {
            Vec::new()
        };
        Ok(self.launch_args(kind, &cwd, &args))
    }

    /// `r` and `R`: restarts the focused pane once its program has exited. A pane that still
    /// runs is left alone: closing it is `x`, never a side effect.
    fn restart_focused(&mut self, resume: bool) {
        let Some(pane) = self.panes.get(self.focus) else {
            self.flash("no pane to restart");
            return;
        };
        if !pane.exited() {
            self.flash(format!("still running · {} x closes it", self.prefix.label()));
            return;
        }
        let resume = resume && pane.kind != Kind::Shell;
        if let Err(e) = self.respawn(self.focus, resume) {
            self.flash(format!("{e:#}"));
        }
    }

    pub fn focus_index(&mut self, i: usize) {
        if i < self.panes.len() {
            self.focus = i;
        }
    }

    pub fn focus_next(&mut self, step: isize) {
        let n = self.panes.len() as isize;
        if n > 0 {
            self.focus = (self.focus as isize + step).rem_euclid(n) as usize;
        }
    }

    fn publish_panes(&self) {
        let keys: Vec<PaneInfo> = self
            .panes
            .iter()
            .map(|p| PaneInfo {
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

    /// Reads the limit messages on the agents' screens (spec §6.5.7). A pane of an agent is
    /// scanned when its output changed and at least `SCAN_EVERY` after its last scan; its text
    /// is copied out without waiting for its lock (a busy or exited pane waits for the next
    /// round) and matched after the lock is gone. `now` paces the scans, `utc` dates the
    /// readings, and a time without a zone is in `local`. Readings whose window is over go.
    pub fn scan_screens(&mut self, now: Instant, utc: DateTime<Utc>, local: FixedOffset) {
        self.scans.retain(|id, _| self.panes.iter().any(|p| p.id == *id));
        self.seen.retain(|id, _| self.panes.iter().any(|p| p.id == *id));
        let mut found = Vec::new();
        for pane in &self.panes {
            let Some(agent) = pane.kind.agent() else { continue };
            let rev = pane.rev();
            if let Some(&(last, at)) = self.scans.get(&pane.id)
                && (last == rev || now.saturating_duration_since(at) < SCAN_EVERY)
            {
                continue;
            }
            let Some(text) = pane.try_scan_text(SCAN_ROWS) else {
                continue;
            };
            self.scans.insert(pane.id, (rev, now));
            #[cfg(test)]
            {
                self.scans_done += 1;
            }
            let seen = self.seen.entry(pane.id).or_default();
            for reading in banner::scan(agent, &text, utc, local) {
                let Some(reset) = reading.resets_at else { continue };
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
        self.screen.retain(|r| r.resets_at.is_some_and(|reset| reset > utc));
    }

    /// Keeps a reading found on a screen. The same one found again keeps its first
    /// `observed_at`; past `SCREEN_CAP` of one agent kind, the oldest seen goes.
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
    /// agent kind that has a pane open, in the order Claude, Codex, Gemini.
    pub fn limits_view(&self, now: DateTime<Utc>) -> LimitsView {
        let mut present: Vec<Agent> = self.panes.iter().filter_map(|p| p.kind.agent()).collect();
        present.sort();
        present.dedup();
        let polled = self.update.as_ref().map_or(&[][..], |u| u.limits.as_slice());
        let readings: Vec<Reading> = polled.iter().chain(&self.screen).copied().collect();
        crate::limits::view(&readings, &present, now)
    }

    /// Takes one poll: its alerts go to the log (the last one stays in the footer), every
    /// linked pane remembers its session, the ledger gets the latest numbers of each linked
    /// session, and a context that crossed a warning level raises an alert of its own. A ledger
    /// entry is replaced, never added to, since a session's numbers already count everything
    /// it did.
    pub fn absorb(&mut self, mut update: Update) {
        for a in std::mem::take(&mut update.alerts) {
            self.alert(a.pane, a.level, a.title, a.body);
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
        }
        for (i, s) in linked {
            let pane = &mut self.panes[i];
            pane.last_session = Some(s.id.clone());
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
        // stalltop's alerts ring from the stats thread already; this one is the deck's own.
        self.pending_bell |= self.bell;
    }

    /// The context warning level of `s` as of the last poll (0, 1 or 2).
    pub fn ctx_level(&self, s: &Session) -> u8 {
        self.ctx_levels.get(&s.key).copied().unwrap_or(0)
    }

    /// The deck as a layout: each pane's kind, directory, name and last session, plus the
    /// focus and the view.
    pub fn snapshot(&self) -> Layout {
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
                })
                .collect(),
            focus: self.focus,
            grid: self.grid,
            sidebar: self.sidebar,
        }
    }

    /// Saves the deck's layout as `name`. Returns where it went.
    pub fn save_layout(&self, name: &str) -> Result<PathBuf> {
        let dir = self
            .layouts_dir
            .as_deref()
            .with_context(|| format!("no place to save layouts: {}", platform::config_dir_missing()))?;
        layout::save(dir, name, &self.snapshot())
    }

    /// Directories worth offering for a new pane: those of the open panes and of every session
    /// seen in the last poll, the most recently active first, each once, at most `RECENT_MAX`.
    /// A pane counts from its session's last activity, or from its start before it has one.
    pub fn recent_dirs(&self) -> Vec<PathBuf> {
        let mut seen: Vec<(PathBuf, DateTime<Utc>)> = Vec::new();
        let mut note = |dir: &Path, at: DateTime<Utc>| match seen.iter_mut().find(|(d, _)| d == dir) {
            Some(e) => e.1 = e.1.max(at),
            None => seen.push((dir.to_path_buf(), at)),
        };
        for p in &self.panes {
            let at = self.session(p).map_or(p.spawned_at, |s| s.last_activity);
            note(&p.cwd, at);
        }
        if let Some(u) = &self.update {
            for s in &u.snapshot.sessions {
                note(&s.cwd, s.last_activity);
            }
        }
        // Stable: equal times keep the order above, panes first.
        seen.sort_by_key(|e| std::cmp::Reverse(e.1));
        seen.into_iter()
            .map(|(d, _)| d)
            .filter(|d| d.is_dir())
            .take(RECENT_MAX)
            .collect()
    }

    /// The ledger's entries in the order their sessions were first seen.
    pub fn ledger_rows(&self) -> Vec<&LedgerEntry> {
        let mut rows: Vec<&LedgerEntry> = self.ledger.values().collect();
        rows.sort_by_key(|e| e.first_seen);
        rows
    }

    /// The ledger as text, one aligned line per session (agent, project, model, tokens, cost)
    /// and a total line; empty when no session was ever linked. Printed when the deck ends.
    pub fn summary(&self) -> Vec<String> {
        let rows = self.ledger_rows();
        if rows.is_empty() {
            return Vec::new();
        }
        let mut table: Vec<[String; 5]> = rows
            .iter()
            .map(|e| {
                [
                    e.kind.label().to_string(),
                    e.label(),
                    fmt::model(e.model.as_deref()),
                    format!("{} tok", fmt::tokens(e.tokens)),
                    fmt::cost(e.cost),
                ]
            })
            .collect();
        let (cost, tokens) = self.totals();
        let sessions = if rows.len() == 1 { "session" } else { "sessions" };
        table.push([
            "total".into(),
            format!("{} {sessions}", rows.len()),
            String::new(),
            format!("{} tok", fmt::tokens(tokens)),
            fmt::cost(Some(cost)),
        ]);
        let width = |c: usize| table.iter().map(|r| r[c].chars().count()).max().unwrap_or(0);
        let w: Vec<usize> = (0..5).map(width).collect();
        table
            .iter()
            .map(|r| {
                format!(
                    "{:<a$}  {:<b$}  {:<c$}  {:>d$}  {:>e$}",
                    r[0],
                    r[1],
                    r[2],
                    r[3],
                    r[4],
                    a = w[0],
                    b = w[1],
                    c = w[2],
                    d = w[3],
                    e = w[4]
                )
                .trim_end()
                .to_string()
            })
            .collect()
    }

    /// The pane ids the stats thread is matching.
    #[cfg(test)]
    pub(crate) fn published_ids(&self) -> Vec<u64> {
        self.stats
            .panes
            .lock()
            .map(|k| k.iter().map(|p| p.id).collect())
            .unwrap_or_default()
    }

    pub fn session(&self, pane: &Pane) -> Option<&Session> {
        let u = self.update.as_ref()?;
        u.links.get(&pane.id).and_then(|&i| u.snapshot.sessions.get(i))
    }

    pub fn needs_you(&self) -> usize {
        self.panes
            .iter()
            .filter(|p| {
                self.session(p)
                    .is_some_and(|s| matches!(s.status, Status::NeedsYou { .. }))
            })
            .count()
    }

    /// Panes whose agent waits: (pane index, status rank, since when). Rank 0 needs you,
    /// rank 1 hit a usage limit.
    pub fn waiting(&self) -> Vec<(usize, u8, Option<DateTime<Utc>>)> {
        self.panes
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let s = self.session(p)?;
                let rank = s.status.rank();
                let since = match &s.status {
                    Status::NeedsYou { since, .. } => Some(*since),
                    _ => None,
                };
                (rank <= 1).then_some((i, rank, since))
            })
            .collect()
    }

    /// Focuses the next pane that waits: the one that has needed you longest first, then
    /// the rate-limited ones, round again from the top.
    pub fn focus_waiting(&mut self) {
        match next_waiting(&self.waiting(), self.focus) {
            Some(i) => self.focus_index(i),
            None => self.flash("nobody is waiting"),
        }
    }

    /// Cost and tokens of every session this deck has run, closed panes included. The cost
    /// leaves out sessions whose model has no known price.
    pub fn totals(&self) -> (f64, u64) {
        self.ledger.values().fold((0.0, 0), |(cost, tokens), e| {
            (cost + e.cost.unwrap_or(0.0), tokens + e.tokens)
        })
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        match self.mode.clone() {
            Mode::Normal => {
                if self.prefix.matches(&key) {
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
                if let KeyCode::Char(c) = key.code
                    && let Some(kind) = Kind::parse(&c.to_string())
                {
                    if !self.available(kind) {
                        self.flash(format!("{} is not on PATH", kind.label()));
                        return Action::None;
                    }
                    let dir = self
                        .panes
                        .get(self.focus)
                        .map(|p| p.cwd.clone())
                        .unwrap_or_else(|| self.launch_cwd.clone());
                    self.mode = Mode::NewDir {
                        kind,
                        input: dir.display().to_string(),
                        cands: Vec::new(),
                        sel: None,
                        recent: false,
                    };
                }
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
                        self.mode = Mode::Normal;
                        match self.save_layout(name) {
                            Ok(_) => self.flash(format!("layout saved as {name}")),
                            Err(e) => self.flash(format!("{e:#}")),
                        }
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
                        if let Some(p) = self.panes.get_mut(self.focus) {
                            p.name = clean_name(&input);
                        }
                    }
                    KeyCode::Backspace => {
                        input.pop();
                        self.mode = Mode::Rename { input };
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) && !c.is_control() => {
                        input.push(c);
                        self.mode = Mode::Rename { input };
                    }
                    _ => {}
                }
                Action::None
            }
            Mode::ConfirmQuit => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => Action::Quit,
                _ => {
                    self.mode = Mode::Normal;
                    Action::None
                }
            },
            Mode::Log { sel } => {
                self.on_log_key(key, sel);
                Action::None
            }
            Mode::Help | Mode::Costs | Mode::Inspect => {
                self.mode = Mode::Normal;
                Action::None
            }
        }
    }

    /// The new pane dialog: typing edits the directory, Tab completes it (then cycles through
    /// the folders that match), ↑↓ go through the recent directories, Ctrl-U clears and
    /// Ctrl-W drops the last segment, Enter starts the pane.
    fn on_new_dir_key(&mut self, key: KeyEvent) {
        let Mode::NewDir {
            kind,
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
                let dir = expand_home(input.trim());
                if let Err(e) = self.add_pane(kind, &dir) {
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
                    // The list is newest first: ↑ goes back in time, ↓ forward.
                    let s = match (key.code == KeyCode::Up, sel) {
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
            input,
            cands,
            sel,
            recent,
        };
    }

    /// The log dialog: move with ↑↓ (or k j), Enter goes to the pane of the entry if it is
    /// still open, Esc or q closes.
    fn on_log_key(&mut self, key: KeyEvent, sel: usize) {
        let last = self.log.len().saturating_sub(1);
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
                let target = self
                    .log_entry(sel)
                    .and_then(|e| e.pane)
                    .and_then(|id| self.panes.iter().position(|p| p.id == id));
                match target {
                    Some(i) => self.focus_index(i),
                    None if self.log_entry(sel).is_some() => self.flash("that pane is closed"),
                    None => {}
                }
                self.mode = Mode::Normal;
            }
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('!') => self.mode = Mode::Normal,
            _ => {}
        }
    }

    fn on_command(&mut self, key: KeyEvent) -> Action {
        if self.prefix.matches(&key) {
            // Prefix twice sends the key itself to the program.
            let byte = self.prefix.byte();
            self.write_focused(&[byte]);
            return Action::None;
        }
        match key.code {
            KeyCode::Char('n') | KeyCode::Char('c') => self.mode = Mode::NewKind,
            KeyCode::Char(d @ '1'..='9') => self.focus_index(d as usize - '1' as usize),
            KeyCode::Tab | KeyCode::Right | KeyCode::Down | KeyCode::Char('l') | KeyCode::Char('j') => {
                self.focus_next(1)
            }
            KeyCode::BackTab | KeyCode::Left | KeyCode::Up | KeyCode::Char('h') | KeyCode::Char('k') => {
                self.focus_next(-1)
            }
            KeyCode::Char('x') => self.close_focused(),
            KeyCode::Char('r') => self.restart_focused(false),
            KeyCode::Char('R') => self.restart_focused(true),
            KeyCode::Char(',') => {
                if let Some(p) = self.panes.get(self.focus) {
                    self.mode = Mode::Rename {
                        input: p.name.clone().unwrap_or_default(),
                    };
                }
            }
            KeyCode::Char('$') => self.mode = Mode::Costs,
            KeyCode::Char('w') => {
                self.mode = Mode::SaveLayout {
                    input: layout::LAST.into(),
                }
            }
            KeyCode::Char('!') => {
                self.unread = 0;
                self.mode = Mode::Log { sel: 0 };
            }
            KeyCode::Char('i') => {
                if self.panes.is_empty() {
                    self.flash("no pane to inspect");
                } else {
                    self.mode = Mode::Inspect;
                }
            }
            KeyCode::Char(' ') | KeyCode::Char('a') => self.focus_waiting(),
            KeyCode::Char('z') => {
                self.grid = !self.grid;
                self.zoom = false;
            }
            KeyCode::Enter => {
                if self.grid {
                    self.zoom = !self.zoom;
                } else {
                    self.flash("zoom works in grid (z)");
                }
            }
            KeyCode::Char('s') => self.sidebar = !self.sidebar,
            KeyCode::Char('[') | KeyCode::PageUp => {
                if !self.panes.is_empty() {
                    self.mode = Mode::Scroll;
                }
            }
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('q') => {
                return if self.panes.iter().any(|p| !p.exited()) {
                    self.mode = Mode::ConfirmQuit;
                    Action::None
                } else {
                    Action::Quit
                };
            }
            _ => {}
        }
        Action::None
    }

    fn on_scroll_key(&mut self, key: KeyEvent) {
        let page = self.pane_size.0.saturating_sub(1).max(1) as usize;
        let Some(pane) = self.panes.get_mut(self.focus) else {
            self.mode = Mode::Normal;
            return;
        };
        // The offset counts history rows, so it stops at the oldest one: the note then says
        // how far up the view really is.
        let top = pane.history();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => pane.scroll = (pane.scroll + 1).min(top),
            KeyCode::Down | KeyCode::Char('j') => pane.scroll = pane.scroll.saturating_sub(1),
            KeyCode::PageUp => pane.scroll = (pane.scroll + page).min(top),
            KeyCode::PageDown => pane.scroll = pane.scroll.saturating_sub(page),
            KeyCode::Home | KeyCode::Char('g') => pane.scroll = top,
            KeyCode::End | KeyCode::Char('G') => pane.scroll = 0,
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                pane.scroll = 0;
                self.mode = Mode::Normal;
            }
            _ => {}
        }
    }

    /// Mouse wheel over a pane: scroll its history.
    pub fn scroll_pane(&mut self, index: usize, up: bool) {
        self.focus_index(index);
        if let Some(p) = self.panes.get_mut(index) {
            p.scroll = if up {
                (p.scroll + 3).min(p.history())
            } else {
                p.scroll.saturating_sub(3)
            };
        }
    }

    fn send_key(&mut self, key: KeyEvent) {
        let Some(pane) = self.panes.get_mut(self.focus) else {
            return;
        };
        let bytes = keys::encode(key, pane.application_cursor());
        pane.scroll = 0;
        pane.write(&bytes);
    }

    fn write_focused(&mut self, bytes: &[u8]) {
        if let Some(p) = self.panes.get_mut(self.focus) {
            p.scroll = 0;
            p.write(bytes);
        }
    }

    pub fn on_paste(&mut self, text: &str) {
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
            Mode::Rename { input } => input.extend(text.chars().filter(|c| !c.is_control())),
            Mode::Normal | Mode::Prefix => {
                self.mode = Mode::Normal;
                if let Some(p) = self.panes.get_mut(self.focus) {
                    let bytes = keys::paste(text, p.bracketed_paste());
                    p.scroll = 0;
                    p.write(&bytes);
                }
            }
            _ => {}
        }
    }
}

/// Candidates are (pane index, status rank, since when); only ranks 0 (needs you) and 1
/// (rate-limited) count. They are visited by rank, then oldest first, then by index: from
/// the focused one to the one after it, round again at the end; from anywhere else, to the
/// first.
/// A message read again after its reset: a time without a date means its next occurrence, so
/// the same words now give the same clock time one or more days later. A false hit is worse
/// than a missed one, so a reset whole days after one this pane already gave, for the same agent
/// and window (within the 2 minutes messages are rounded to), is that old message.
fn stale_repeat(seen: &[(Agent, Window, DateTime<Utc>)], reading: &Reading, reset: DateTime<Utc>) -> bool {
    let slack = chrono::TimeDelta::minutes(2);
    seen.iter()
        .filter(|&&(agent, window, _)| agent == reading.agent && window == reading.window)
        .any(|&(_, _, before)| {
            (1..=REPEAT_DAYS).any(|days| (reset - (before + chrono::TimeDelta::days(days))).abs() <= slack)
        })
}

pub fn next_waiting(cands: &[(usize, u8, Option<DateTime<Utc>>)], focus: usize) -> Option<usize> {
    let mut order: Vec<_> = cands.iter().filter(|c| c.1 <= 1).collect();
    order.sort_by_key(|&&(i, rank, since)| (rank, since, i));
    let next = match order.iter().position(|c| c.0 == focus) {
        Some(k) => order.get(k + 1).or(order.first()),
        None => order.first(),
    };
    next.map(|c| c.0)
}

/// A pane name as typed: trimmed and cut to `NAME_MAX` characters; `None` when empty, which
/// shows the project again.
pub fn clean_name(s: &str) -> Option<String> {
    let s = s.trim();
    (!s.is_empty()).then(|| s.chars().take(NAME_MAX).collect::<String>().trim_end().to_string())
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
    use crate::limits::{Source, Window};
    use crate::model::Agent;
    use crate::platform::testing::{self, TempDir};
    use crate::stats::{Options, start};

    fn deck() -> Deck {
        let dirty = Arc::new(AtomicBool::new(false));
        let stats = start(
            Options {
                home: Some(PathBuf::from("/nonexistent")),
                desktop: false,
                bell: false,
                interval: Duration::from_secs(3600),
                limits_dir: None,
            },
            dirty.clone(),
        );
        Deck::new(Prefix('b'), stats, dirty, PathBuf::from("/tmp"))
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
        assert_eq!(Prefix(']').byte(), 0x1d);
        assert_eq!(Prefix('b').byte(), 2);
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
        let other = TempDir::new("other");
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.add_pane(Kind::Shell, other.path()).unwrap();
        assert_eq!((d.panes.len(), d.focus), (2, 1));
        d.on_key(ctrl('b'));
        d.on_key(key('1'));
        assert_eq!(d.focus, 0);
        d.on_key(ctrl('b'));
        d.on_key(key('x'));
        assert_eq!((d.panes.len(), d.focus), (1, 0));
        assert_eq!(d.panes[0].cwd, other.path());
    }

    #[test]
    fn a_relative_folder_is_kept_absolute() {
        let base = TempDir::new("relative");
        let folder = base.path().join("sub");
        std::fs::create_dir(&folder).unwrap();
        let mut d = deck();
        d.launch_cwd = base.path().to_path_buf();
        d.add_pane(Kind::Shell, Path::new("sub")).unwrap();
        d.add_pane(Kind::Shell, Path::new("./sub")).unwrap();
        assert_eq!(d.panes[0].cwd, folder);
        assert_eq!(d.panes[1].cwd, folder);
        assert_eq!(d.snapshot().panes[0].cwd, folder, "the layout saves it absolute");
        assert!(d.add_pane(Kind::Shell, Path::new("no-such-folder")).is_err());
    }

    #[test]
    fn focus_wraps_around() {
        let mut d = deck();
        for _ in 0..3 {
            d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        }
        d.focus_next(1);
        assert_eq!(d.focus, 0);
        d.focus_next(-1);
        assert_eq!(d.focus, 2);
    }

    #[test]
    fn bad_directory_is_refused() {
        let mut d = deck();
        assert!(d.add_pane(Kind::Shell, Path::new("/definitely/not/here")).is_err());
        assert!(d.panes.is_empty());
    }

    #[test]
    fn quitting_asks_only_while_something_runs() {
        let mut d = deck();
        d.on_key(ctrl('b'));
        assert_eq!(d.on_key(key('q')), Action::Quit);
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.on_key(ctrl('b'));
        assert_eq!(d.on_key(key('q')), Action::None);
        assert_eq!(d.mode, Mode::ConfirmQuit);
        assert_eq!(d.on_key(key('n')), Action::None);
        assert_eq!(d.mode, Mode::Normal);
        d.on_key(ctrl('b'));
        d.on_key(key('q'));
        assert_eq!(d.on_key(key('y')), Action::Quit);
    }

    fn needs_you_update(pane_id: u64, since: DateTime<Utc>) -> Update {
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
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.focus_waiting();
        assert_eq!(d.focus, 1);
        assert!(d.current_flash().is_some_and(|f| f.contains("nobody")));
    }

    #[test]
    fn prefix_space_jumps_to_the_pane_that_needs_you() {
        let mut d = deck();
        for _ in 0..3 {
            d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        }
        d.update = Some(needs_you_update(d.panes[1].id, Utc::now()));
        assert_eq!(d.focus, 2);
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
        for _ in 0..3 {
            d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        }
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

    /// A shell pane runs the user's interactive `$SHELL`, whose rc files can take seconds to
    /// start on a loaded machine. The limit is generous since a passing wait ends at once.
    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(15);
        while !done() {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Two shells, the second one in `other`; the first one exits with code 3 and is focused.
    fn deck_with_an_exited_shell(other: &TempDir) -> Deck {
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.add_pane(Kind::Shell, other.path()).unwrap();
        d.focus_index(0);
        d.panes[0].write(b"exit 3\r");
        wait_until("the shell to exit", || d.panes[0].exited());
        d
    }

    #[test]
    fn restart_keeps_the_slot() {
        let other = TempDir::new("other");
        let mut d = deck_with_an_exited_shell(&other);
        d.panes[0].name = Some("logs".into());
        let old = d.panes[0].id;
        d.on_key(ctrl('b'));
        d.on_key(key('r'));
        assert_eq!(d.panes.len(), 2);
        assert_ne!(d.panes[0].id, old, "a new program gets a new id");
        assert_eq!(d.panes[0].cwd, std::env::temp_dir());
        assert!(!d.panes[0].exited());
        assert_eq!(d.focus, 0);
        assert_eq!(d.panes[0].name.as_deref(), Some("logs"), "the name stays");
        assert_eq!(d.panes[1].cwd, other.path(), "the other pane is untouched");
    }

    #[test]
    fn restart_leaves_a_running_pane_alone() {
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        let id = d.panes[0].id;
        d.on_key(ctrl('b'));
        d.on_key(key('r'));
        assert_eq!(d.panes[0].id, id);
        assert!(!d.panes[0].exited());
        assert!(d.current_flash().is_some_and(|f| f.contains("still running")));
    }

    #[test]
    fn resume_on_a_shell_is_a_restart() {
        let other = TempDir::new("other");
        let mut d = deck_with_an_exited_shell(&other);
        d.panes[0].last_session = Some("abc".into());
        let old = d.panes[0].id;
        d.on_key(ctrl('b'));
        d.on_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT));
        assert_ne!(d.panes[0].id, old);
        assert!(!d.panes[0].exited());
        assert_eq!(d.panes[0].last_session.as_deref(), Some("abc"));
        assert!(d.current_flash().is_none(), "{:?}", d.current_flash());
    }

    #[test]
    fn a_restarted_pane_is_published() {
        let other = TempDir::new("other");
        let mut d = deck_with_an_exited_shell(&other);
        let old = d.panes[0].id;
        d.on_key(ctrl('b'));
        d.on_key(key('r'));
        let ids = d.published_ids();
        assert!(ids.contains(&d.panes[0].id), "{ids:?}");
        assert!(!ids.contains(&old), "{ids:?}");
        assert_eq!(ids.len(), 2);
    }

    #[test]
    fn rename_sets_and_clears_the_name() {
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        d.on_key(ctrl('b'));
        d.on_key(key(','));
        assert_eq!(d.mode, Mode::Rename { input: String::new() });
        for c in ['r', 'v', 'w'] {
            d.on_key(key(c));
        }
        d.on_key(enter);
        assert_eq!(d.panes[0].name.as_deref(), Some("rvw"));

        d.on_key(ctrl('b'));
        d.on_key(key(','));
        assert_eq!(d.mode, Mode::Rename { input: "rvw".into() }, "it starts from the name");
        d.on_key(key('x'));
        d.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(d.panes[0].name.as_deref(), Some("rvw"), "Esc keeps the name");

        d.on_key(ctrl('b'));
        d.on_key(key(','));
        for _ in 0..3 {
            d.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        }
        d.on_key(enter);
        assert_eq!(d.panes[0].name, None, "empty goes back to the project");
    }

    #[test]
    fn names_are_trimmed_and_cut() {
        assert_eq!(clean_name("  api  "), Some("api".into()));
        assert_eq!(clean_name("   "), None);
        assert_eq!(clean_name(&"a".repeat(40)).map(|n| n.chars().count()), Some(NAME_MAX));
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.mode = Mode::Rename { input: "a".into() };
        d.on_paste("b\nc");
        assert_eq!(
            d.mode,
            Mode::Rename { input: "abc".into() },
            "a paste has no line breaks"
        );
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
        let mut d = deck();
        assert!(d.summary().is_empty());
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        let a = d.panes[0].id;
        d.absorb(costed_update(a, 1.25));
        assert_eq!(d.totals().0, 1.25);
        d.absorb(costed_update(a, 2.0));
        assert_eq!(d.totals().0, 2.0, "the same session is replaced, not added");
        assert_eq!(d.ledger.len(), 1);
        d.close_focused();
        assert_eq!(d.totals().0, 2.0, "a closed pane still counts");
        let summary = d.summary();
        assert!(summary.iter().any(|l| l.contains("$2.00")), "{summary:?}");
        assert!(summary.last().is_some_and(|l| l.starts_with("total")), "{summary:?}");
    }

    #[test]
    fn absorbing_a_poll_remembers_the_session() {
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.panes[0].name = Some("review".into());
        d.absorb(costed_update(d.panes[0].id, 1.0));
        assert_eq!(d.panes[0].last_session.as_deref(), Some("sess-1"));
        assert_eq!(d.panes[1].last_session, None);
        let entry = d.ledger.values().next().unwrap();
        assert_eq!((entry.project.as_str(), entry.name.as_deref()), ("api", Some("review")));
        assert_eq!(entry.label(), "review (api)");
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

    fn alert_msg(pane: Option<u64>, title: &str) -> crate::stats::AlertMsg {
        crate::stats::AlertMsg {
            pane,
            level: LogLevel::Warn,
            title: title.into(),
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
    fn every_alert_of_a_poll_goes_to_the_log() {
        let mut d = deck();
        d.absorb(empty_update(vec![
            alert_msg(None, "api needs you"),
            alert_msg(None, "web needs you"),
        ]));
        assert_eq!((d.log.len(), d.unread), (2, 2));
        assert_eq!(d.current_flash(), Some("web needs you: Bash: ls"), "the last one shows");
        assert_eq!(d.log_entry(0).map(|e| e.title.as_str()), Some("web needs you"));
        assert!(!d.pending_bell, "stalltop rings for its own alerts");
    }

    #[test]
    fn the_log_keeps_the_last_hundred() {
        let mut d = deck();
        for i in 0..150 {
            d.alert(None, LogLevel::Info, format!("alert {i}"), String::new());
        }
        assert_eq!(d.log.len(), LOG_CAP);
        assert_eq!(d.log.front().map(|e| e.title.as_str()), Some("alert 50"));
    }

    /// A poll in which pane `pane_id`'s Claude session has `context` tokens in its prompt.
    fn context_update(pane_id: u64, context: u64) -> Update {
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

    #[test]
    fn a_filling_context_warns_once_per_level_and_rearms() {
        let mut d = deck();
        d.bell = true;
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.panes[0].kind = Kind::Claude;
        let id = d.panes[0].id;

        d.absorb(context_update(id, 175_000));
        assert_eq!(d.log.len(), 1);
        let e = d.log_entry(0).unwrap();
        assert_eq!((e.level, e.pane), (LogLevel::Warn, Some(id)));
        assert_eq!(e.title, "1 claude · api");
        assert!(e.body.contains("88%") && e.body.contains("/compact"), "{}", e.body);
        assert!(d.pending_bell);

        d.pending_bell = false;
        d.absorb(context_update(id, 175_000));
        assert_eq!(d.log.len(), 1, "the same level does not warn twice");
        assert!(!d.pending_bell);

        d.absorb(context_update(id, 195_000));
        assert_eq!(d.log.len(), 2);
        assert_eq!(d.log_entry(0).unwrap().level, LogLevel::Bad);

        d.absorb(context_update(id, 140_000));
        assert_eq!(d.log.len(), 2, "falling is not news");
        d.absorb(context_update(id, 175_000));
        assert_eq!(d.log.len(), 3, "below 75 % the warning re-arms");
        assert_eq!(d.log_entry(0).unwrap().level, LogLevel::Warn);
    }

    #[test]
    fn without_a_bell_a_context_warning_stays_quiet() {
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.panes[0].kind = Kind::Claude;
        d.absorb(context_update(d.panes[0].id, 190_000));
        assert_eq!(d.log.len(), 1);
        assert!(!d.pending_bell);
    }

    #[test]
    fn the_log_opens_marks_read_and_goes_to_the_pane() {
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.focus_index(0);
        d.alert(Some(d.panes[1].id), LogLevel::Warn, "2 claude".into(), "x".into());
        d.alert(None, LogLevel::Info, "other".into(), "y".into());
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
            d.alert(None, LogLevel::Info, t.into(), String::new());
        }
        d.mode = Mode::Log { sel: 2 };
        assert_eq!(d.log_entry(2).unwrap().title, "a");
        d.alert(None, LogLevel::Bad, "d".into(), String::new());
        assert_eq!(d.mode, Mode::Log { sel: 3 });
        assert_eq!(d.log_entry(3).unwrap().title, "a", "still the entry the user picked");
        assert_eq!(d.unread, 3, "the open log reads the new one");

        // A full log drops its oldest: a selection on it stays on the new oldest.
        while d.log.len() < LOG_CAP {
            d.alert(None, LogLevel::Info, "x".into(), String::new());
        }
        d.mode = Mode::Log { sel: LOG_CAP - 1 };
        d.alert(None, LogLevel::Info, "y".into(), String::new());
        assert_eq!(d.mode, Mode::Log { sel: LOG_CAP - 1 });
        assert!(d.log_entry(LOG_CAP - 1).is_some());
    }

    #[test]
    fn enter_on_the_entry_of_a_closed_pane_stays_put() {
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.alert(Some(d.panes[1].id), LogLevel::Warn, "2 claude".into(), "x".into());
        d.close_focused();
        d.mode = Mode::Log { sel: 0 };
        d.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!((d.mode.clone(), d.focus), (Mode::Normal, 0));
        // An empty log does not mind either.
        d.log.clear();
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
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.on_key(ctrl('b'));
        d.on_key(key('i'));
        assert_eq!(d.mode, Mode::Inspect);
        d.on_key(key('x'));
        assert_eq!(d.mode, Mode::Normal, "any key closes it");
        assert_eq!(d.panes.len(), 1, "and does nothing else");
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
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.add_pane(Kind::Shell, newest.path()).unwrap();
        d.mode = new_dir("/x");
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        let input = |d: &Deck| match &d.mode {
            Mode::NewDir { input, .. } => PathBuf::from(input),
            other => panic!("{other:?}"),
        };
        d.on_key(up);
        assert_eq!(input(&d), newest.path(), "the newest pane first");
        d.on_key(up);
        assert_eq!(input(&d), std::env::temp_dir());
        d.on_key(up);
        assert_eq!(input(&d), std::env::temp_dir(), "it stops at the oldest");
        d.on_key(down);
        assert_eq!(input(&d), newest.path());
    }

    #[test]
    fn recent_directories_are_listed_once() {
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        assert_eq!(d.recent_dirs(), [std::env::temp_dir()]);
        let mut update = needs_you_update(999, Utc::now());
        update.snapshot.sessions[0].cwd = std::env::temp_dir();
        d.update = Some(update);
        assert_eq!(
            d.recent_dirs(),
            [std::env::temp_dir()],
            "a session in the same place too"
        );
    }

    #[test]
    fn a_snapshot_keeps_names_sessions_and_the_view() {
        let other = TempDir::new("other");
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.add_pane(Kind::Shell, other.path()).unwrap();
        d.panes[0].name = Some("logs".into());
        d.panes[1].last_session = Some("abc".into());
        d.grid = true;
        let l = d.snapshot();
        assert_eq!(l.version, layout::VERSION);
        assert_eq!(l.panes.len(), 2);
        assert_eq!(l.panes[0].name.as_deref(), Some("logs"));
        assert_eq!(l.panes[0].kind, "shell");
        assert_eq!(l.panes[1].cwd, other.path());
        assert_eq!(l.panes[1].session.as_deref(), Some("abc"));
        assert!(l.grid && l.sidebar);
        assert_eq!(l.focus, 1);
    }

    #[test]
    fn w_saves_the_layout_under_a_valid_name() {
        let tmp = TempDir::new("save");
        let dir = tmp.path().join("layouts");
        std::fs::create_dir(&dir).unwrap();
        let mut d = deck();
        d.layouts_dir = Some(dir.clone());
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        d.on_key(ctrl('b'));
        d.on_key(key('w'));
        assert_eq!(d.mode, Mode::SaveLayout { input: "last".into() });
        d.on_key(ctrl('u'));
        for c in "demo".chars() {
            d.on_key(key(c));
        }
        d.on_key(enter);
        let saved = dir.join("demo.json").is_file();
        let flash = d.current_flash().map(String::from);

        d.on_key(ctrl('b'));
        d.on_key(key('w'));
        d.on_key(ctrl('u'));
        for c in "../x".chars() {
            d.on_key(key(c));
        }
        d.on_key(enter);
        let refused = d.current_flash().map(String::from);
        let still_open = d.mode.clone();
        let files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        let outside = dir.parent().unwrap().join("x.json").exists();

        assert!(saved);
        assert_eq!(flash.as_deref(), Some("layout saved as demo"));
        assert_eq!(refused.as_deref(), Some("use letters, digits, . _ -"));
        assert_eq!(
            still_open,
            Mode::SaveLayout { input: "../x".into() },
            "the name can be fixed"
        );
        assert_eq!(files, ["demo.json"]);
        assert!(!outside);
        d.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(d.mode, Mode::Normal);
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

    /// A shell that prints `line 0` to `line 199`, then stays, so the history keeps still.
    fn deck_with_history() -> Option<Deck> {
        let script = "i=0; while [ $i -lt 200 ]; do echo line $i; i=$((i+1)); done; sleep 30";
        let (_, args) = testing::script(script, None)?;
        let mut d = deck();
        d.add_pane_with_args(Kind::Shell, &std::env::temp_dir(), &args).unwrap();
        wait_until("the last line", || {
            d.panes[0].frame().is_some_and(|f| {
                f.lines.iter().any(|r| {
                    r.runs
                        .iter()
                        .map(|r| r.text.as_str())
                        .collect::<String>()
                        .contains("line 199")
                })
            })
        });
        Some(d)
    }

    #[test]
    fn scroll_mode_moves_through_history() {
        let Some(mut d) = deck_with_history() else {
            return;
        };
        let h = d.panes[0].history();
        assert!(h > 100, "{h}");
        let code = |c| KeyEvent::new(c, KeyModifiers::NONE);
        d.on_key(ctrl('b'));
        d.on_key(key('['));
        assert_eq!(d.mode, Mode::Scroll);
        d.on_key(key('g'));
        assert_eq!(d.panes[0].scroll, h, "g goes to the oldest row");
        d.on_key(key('k'));
        d.on_key(code(KeyCode::PageUp));
        assert_eq!(d.panes[0].scroll, h, "no further than the history");
        d.on_key(key('j'));
        assert_eq!(d.panes[0].scroll, h - 1);
        d.on_key(key('G'));
        assert_eq!(d.panes[0].scroll, 0);
        d.on_key(key('k'));
        assert_eq!(d.panes[0].scroll, 1);
        d.on_key(code(KeyCode::Esc));
        assert_eq!((d.mode.clone(), d.panes[0].scroll), (Mode::Normal, 0));

        d.scroll_pane(0, true);
        assert_eq!(d.panes[0].scroll, 3);
        for _ in 0..200 {
            d.scroll_pane(0, true);
        }
        assert_eq!(d.panes[0].scroll, h, "the wheel stops at the oldest row too");
        d.on_key(key('x'));
        assert_eq!(d.panes[0].scroll, 0, "typing goes back to the live screen");
    }

    #[test]
    fn new_and_restarted_panes_keep_the_history_size() {
        let lines = "i=0; while [ $i -lt 200 ]; do echo line $i; i=$((i+1)); done";
        let Some((_, args)) = testing::script(lines, None) else {
            return;
        };
        let mut d = deck();
        d.history = 100;
        d.add_pane_with_args(Kind::Shell, &std::env::temp_dir(), &args).unwrap();
        wait_until("the shell to exit", || d.panes[0].exited());
        assert_eq!(d.panes[0].history(), 100);

        d.on_key(ctrl('b'));
        d.on_key(key('r'));
        assert!(!d.panes[0].exited());
        d.panes[0].write(format!("{lines}; exit\r").as_bytes());
        wait_until("the restarted shell to exit", || d.panes[0].exited());
        assert_eq!(d.panes[0].history(), 100, "a restart keeps the size");
    }

    #[test]
    fn a_pane_can_start_with_arguments() {
        let Some((_, args)) = testing::script("exit 4", Some("exit 4")) else {
            return;
        };
        let mut d = deck();
        d.add_pane_with_args(Kind::Shell, &std::env::temp_dir(), &args).unwrap();
        wait_until("the shell to exit", || d.panes[0].exited());
        assert_eq!(d.panes[0].exit_code(), Some(4));
    }

    #[test]
    fn home_is_expanded() {
        let home = platform::home_dir(&platform::process_env).unwrap();
        assert_eq!(expand_home("~"), PathBuf::from(&home));
        assert_eq!(expand_home("~/x"), PathBuf::from(&home).join("x"));
        assert_eq!(expand_home("/a"), PathBuf::from("/a"));
        assert_eq!(expand_home("~bob"), PathBuf::from("~bob"));
    }

    /// A tap on `base`: limits in `base/limits`, the Claude root in `base/root`.
    fn tap_on(base: &TempDir) -> TapSetup {
        std::fs::create_dir_all(base.path().join("root")).unwrap();
        TapSetup {
            enabled: true,
            exe: PathBuf::from("/opt/stalldeck/bin/stalldeck"),
            limits_dir: base.path().join("limits"),
            mode: launch::TapMode::Auto,
            claude_root: base.path().join("root"),
        }
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn launch_args_puts_the_settings_first() {
        let base = TempDir::new("deck-launch");
        let mut d = deck();
        d.tap = tap_on(&base);
        let file = base.path().join("limits").join(launch::SETTINGS);
        let args = d.launch_args(Kind::Claude, base.path(), &strings(&["--resume", "abc"]));
        let mut expected = vec!["--settings".to_string(), file.to_string_lossy().into_owned()];
        expected.extend(strings(&["--resume", "abc"]));
        assert_eq!(args, expected);
        assert!(file.is_file());
        assert_eq!(d.launch_args(Kind::Shell, base.path(), &[]), Vec::<String>::new());
        assert!(d.log.is_empty());
    }

    #[test]
    fn launch_args_raises_a_note_once() {
        let base = TempDir::new("deck-launch-note");
        let mut d = deck();
        d.tap = tap_on(&base);
        std::fs::write(
            base.path().join("root/settings.json"),
            r#"{"statusLine":{"type":"command","command":"mine"}}"#,
        )
        .unwrap();
        for _ in 0..2 {
            let args = d.launch_args(Kind::Claude, base.path(), &strings(&["--continue"]));
            assert_eq!(args, strings(&["--continue"]), "untapped");
        }
        assert_eq!(d.log.len(), 1, "{:?}", d.log);
        let entry = &d.log[0];
        assert_eq!(entry.title, "limits");
        let shown = format!("{}: {}", entry.title, entry.body);
        assert_eq!(shown, launch::STATUS_LINE_SET);
    }

    #[test]
    fn respawn_goes_through_the_same_helper() {
        let base = TempDir::new("deck-respawn");
        let Some((_, args)) = testing::script("exit 0", Some("exit 0")) else {
            return;
        };
        let mut d = deck();
        // A shell stands in for Claude: nothing here starts the real program.
        d.add_pane_with_args(Kind::Shell, base.path(), &args).unwrap();
        d.panes[0].kind = Kind::Claude;
        d.panes[0].last_session = Some("abc".into());
        d.tap = tap_on(&base);
        let file = base.path().join("limits").join(launch::SETTINGS);
        let mut expected = vec!["--settings".to_string(), file.to_string_lossy().into_owned()];
        expected.extend(strings(&["--resume", "abc"]));
        assert_eq!(d.respawn_args(0, true).unwrap(), expected);
        assert_eq!(d.respawn_args(0, false).unwrap(), expected[..2].to_vec());
    }

    // The screen scan (spec §6.5.7). Every pane runs `/bin/sh -c <script>` and is given an
    // agent's kind afterwards: nothing here starts a real agent.

    /// A pane of `kind` running `script` by the test shell; None where there is no such shell.
    fn scripted(d: &mut Deck, kind: Kind, script: &str) -> Option<usize> {
        let (program, args) = testing::script(script, None)?;
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let pane = Pane::spawn_command(
            d.next_id,
            Kind::Shell,
            program,
            &args,
            &std::env::temp_dir(),
            (24, 80),
            DEFAULT_HISTORY,
            d.dirty.clone(),
        )
        .expect("spawn");
        d.next_id += 1;
        d.panes.push(pane);
        let i = d.panes.len() - 1;
        d.panes[i].kind = kind;
        Some(i)
    }

    /// Waits until pane `i`'s text holds `needle`.
    fn shows(d: &Deck, i: usize, needle: &str) {
        let pane = &d.panes[i];
        wait_until(needle, || pane.try_scan_text(0).is_some_and(|t| t.contains(needle)));
    }

    /// Kills every pane's program and waits for it.
    fn stop(d: &mut Deck) {
        for pane in &mut d.panes {
            pane.kill();
        }
        for pane in &mut d.panes {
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

    const GEMINI_HIT: &str = "printf 'Usage limit reached for all Pro models.\\nAccess resets at 3:42 PM PST.\\n'";

    fn reading(
        agent: Agent,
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
        let mut d = deck();
        let Some(i) = scripted(&mut d, Kind::Gemini, "echo one; sleep 0.5; echo two; sleep 30") else {
            return;
        };
        shows(&d, i, "one");
        // A scan can miss a round while the reader holds the screen: retry until one is made.
        let (t0, utc) = (Instant::now(), Utc::now());
        wait_until("a first scan", || {
            d.scan_screens(t0, utc, rome());
            d.scans_done == 1
        });
        shows(&d, i, "two");
        d.scan_screens(t0 + Duration::from_millis(500), utc, rome());
        d.scan_screens(t0 + Duration::from_millis(999), utc, rome());
        assert_eq!(d.scans_done, 1, "changed, but within the second");
        d.scan_screens(t0 + Duration::from_secs(1), utc, rome());
        assert_eq!(d.scans_done, 2);
        stop(&mut d);
    }

    #[test]
    fn a_busy_pane_records_nothing_and_is_retried() {
        let mut d = deck();
        let Some(i) = scripted(&mut d, Kind::Codex, "echo busy; sleep 30") else {
            return;
        };
        shows(&d, i, "busy");
        let emu = d.panes[i].emu_for_test();
        let guard = emu.lock().unwrap();
        let t0 = Instant::now();
        d.scan_screens(t0, Utc::now(), rome());
        assert_eq!(d.scans_done, 0);
        assert!(d.scans.is_empty(), "nothing recorded for a missed round");
        drop(guard);
        // At once, not a second later: the missed round did not start the throttle.
        d.scan_screens(t0, Utc::now(), rome());
        assert_eq!(d.scans_done, 1);
        stop(&mut d);
    }

    #[test]
    fn a_closed_pane_is_forgotten() {
        let mut d = deck();
        let Some(i) = scripted(&mut d, Kind::Gemini, &format!("{GEMINI_HIT}; sleep 30")) else {
            return;
        };
        shows(&d, i, "Access resets");
        let id = d.panes[i].id;
        d.scan_screens(Instant::now(), at("2026-12-10T10:00:00Z"), rome());
        assert!(d.scans.contains_key(&id) && d.seen.contains_key(&id));
        stop(&mut d);
        d.panes.clear();
        d.scan_screens(Instant::now(), at("2026-12-10T10:00:00Z"), rome());
        assert!(!d.scans.contains_key(&id) && !d.seen.contains_key(&id));
    }

    #[test]
    fn a_stale_hit_does_not_come_back_for_the_next_day() {
        let mut d = deck();
        let script = format!("{GEMINI_HIT}; sleep 1; echo more; sleep 1; echo again; sleep 30");
        let Some(i) = scripted(&mut d, Kind::Gemini, &script) else {
            return;
        };
        shows(&d, i, "Access resets");
        let t0 = Instant::now();
        d.scan_screens(t0, at("2026-12-10T10:00:00Z"), rome());
        assert_eq!(d.screen.len(), 1, "{:?}", d.screen);
        assert_eq!(d.screen[0].resets_at, Some(at("2026-12-10T14:42:00Z")));
        // After the reset the dialog is still in the scanned rows: read again, its time now
        // means tomorrow's 3:42 PM, which is the same message, not a new hit.
        shows(&d, i, "more");
        d.scan_screens(t0 + Duration::from_secs(2), at("2026-12-10T15:00:00Z"), rome());
        assert_eq!(d.scans_done, 2);
        assert!(d.screen.is_empty(), "no new reading: {:?}", d.screen);
        // Days later still not.
        shows(&d, i, "again");
        d.scan_screens(t0 + Duration::from_secs(4), at("2026-12-12T15:00:00Z"), rome());
        assert_eq!(d.scans_done, 3);
        assert!(d.screen.is_empty(), "no new reading: {:?}", d.screen);
        stop(&mut d);
    }

    #[test]
    fn a_new_hit_after_a_stale_one_counts() {
        let mut d = deck();
        let later = "printf 'Usage limit reached for all Pro models.\\nAccess resets at 5:10 PM PST.\\n'";
        let script = format!("{GEMINI_HIT}; sleep 1; {later}; sleep 30");
        let Some(i) = scripted(&mut d, Kind::Gemini, &script) else {
            return;
        };
        shows(&d, i, "3:42 PM");
        let t0 = Instant::now();
        d.scan_screens(t0, at("2026-12-10T10:00:00Z"), rome());
        assert_eq!(d.screen.len(), 1);
        shows(&d, i, "5:10 PM");
        d.scan_screens(t0 + Duration::from_secs(2), at("2026-12-10T15:00:00Z"), rome());
        assert_eq!(d.screen.len(), 1, "{:?}", d.screen);
        assert_eq!(d.screen[0].resets_at, Some(at("2026-12-10T16:10:00Z")));
        assert_eq!(d.screen[0].observed_at, at("2026-12-10T15:00:00Z"));
        stop(&mut d);
    }

    #[test]
    fn shell_panes_are_never_scanned() {
        let mut d = deck();
        let Some(i) = scripted(
            &mut d,
            Kind::Shell,
            &format!("{GEMINI_HIT}; while :; do echo tick; sleep 0.1; done"),
        ) else {
            return;
        };
        shows(&d, i, "Access resets");
        let t0 = Instant::now();
        for n in 0..3 {
            d.scan_screens(t0 + Duration::from_secs(2 * n), at("2026-12-10T10:00:00Z"), rome());
        }
        assert_eq!(d.scans_done, 0);
        assert!(d.screen.is_empty());
        stop(&mut d);
    }

    #[test]
    fn an_unchanged_pane_is_not_rescanned() {
        let mut d = deck();
        let Some(i) = scripted(&mut d, Kind::Codex, "echo still; sleep 30") else {
            return;
        };
        shows(&d, i, "still");
        // The program prints nothing more: let its output settle.
        std::thread::sleep(Duration::from_millis(200));
        let t0 = Instant::now();
        d.scan_screens(t0, Utc::now(), rome());
        assert_eq!(d.scans_done, 1);
        d.scan_screens(t0 + Duration::from_secs(2), Utc::now(), rome());
        d.scan_screens(t0 + Duration::from_secs(4), Utc::now(), rome());
        assert_eq!(d.scans_done, 1, "nothing new on the pane");
        stop(&mut d);
    }

    #[test]
    fn a_hit_on_screen_becomes_a_reading() {
        let mut d = deck();
        let Some(i) = scripted(&mut d, Kind::Gemini, &format!("{GEMINI_HIT}; sleep 30")) else {
            return;
        };
        shows(&d, i, "Access resets");
        let utc = at("2026-12-10T10:00:00Z");
        d.scan_screens(Instant::now(), utc, rome());
        assert_eq!(d.screen.len(), 1, "{:?}", d.screen);
        let r = d.screen[0];
        assert_eq!(
            (r.agent, r.window, r.source),
            (Agent::Gemini, Window::Quota, Source::Screen)
        );
        assert_eq!(r.used_pct, 100.0);
        assert_eq!(r.resets_at, Some(at("2026-12-10T14:42:00Z")));
        assert_eq!(r.observed_at, utc);
        stop(&mut d);
    }

    #[test]
    fn the_same_hit_keeps_its_first_observed_at() {
        let mut d = deck();
        let Some(i) = scripted(
            &mut d,
            Kind::Gemini,
            &format!("{GEMINI_HIT}; sleep 1; echo more; sleep 30"),
        ) else {
            return;
        };
        shows(&d, i, "Access resets");
        let (t0, first) = (Instant::now(), at("2026-12-10T10:00:00Z"));
        d.scan_screens(t0, first, rome());
        shows(&d, i, "more");
        d.scan_screens(
            t0 + Duration::from_secs(2),
            first + chrono::TimeDelta::minutes(1),
            rome(),
        );
        assert_eq!(d.scans_done, 2);
        assert_eq!(d.screen.len(), 1, "{:?}", d.screen);
        assert_eq!(d.screen[0].observed_at, first);
        stop(&mut d);
    }

    #[test]
    fn at_most_eight_screen_readings_per_agent_kind() {
        let mut d = deck();
        let now = at("2026-12-10T10:00:00Z");
        for n in 0..10 {
            let seen = now + chrono::TimeDelta::minutes(n);
            let resets = now + chrono::TimeDelta::hours(1 + n);
            d.keep_screen(reading(
                Agent::Gemini,
                Window::Quota,
                100.0,
                resets,
                Source::Screen,
                seen,
            ));
        }
        let codex = reading(
            Agent::Codex,
            Window::Quota,
            100.0,
            now + chrono::TimeDelta::hours(2),
            Source::Screen,
            now,
        );
        d.keep_screen(codex);
        let gemini: Vec<&Reading> = d.screen.iter().filter(|r| r.agent == Agent::Gemini).collect();
        assert_eq!(gemini.len(), 8);
        assert!(
            gemini
                .iter()
                .all(|r| r.observed_at >= now + chrono::TimeDelta::minutes(2)),
            "the two oldest went: {gemini:?}"
        );
        assert!(d.screen.contains(&codex), "another kind keeps its own");
    }

    #[test]
    fn expired_screen_readings_are_pruned() {
        let mut d = deck();
        let now = at("2026-12-10T10:00:00Z");
        let gone = reading(
            Agent::Gemini,
            Window::Quota,
            100.0,
            now,
            Source::Screen,
            now - chrono::TimeDelta::hours(1),
        );
        let live = reading(
            Agent::Codex,
            Window::Quota,
            100.0,
            now + chrono::TimeDelta::minutes(1),
            Source::Screen,
            now,
        );
        d.keep_screen(gone);
        d.keep_screen(live);
        d.scan_screens(Instant::now(), now, rome());
        assert_eq!(d.screen, vec![live]);
    }

    #[test]
    fn limits_view_combines_the_update_and_the_screen() {
        let mut d = deck();
        let (Some(_), Some(_)) = (
            scripted(&mut d, Kind::Gemini, "sleep 30"),
            scripted(&mut d, Kind::Claude, "sleep 30"),
        ) else {
            return;
        };
        let now = Utc::now();
        let five = now + chrono::TimeDelta::hours(1);
        let mut update = empty_update(vec![]);
        update.limits = vec![reading(
            Agent::Claude,
            Window::FiveHour,
            95.0,
            five,
            Source::StatusLine,
            now,
        )];
        d.absorb(update);
        d.keep_screen(reading(
            Agent::Claude,
            Window::FiveHour,
            100.0,
            five,
            Source::Screen,
            now,
        ));
        let quota = now + chrono::TimeDelta::hours(2);
        d.keep_screen(reading(Agent::Gemini, Window::Quota, 100.0, quota, Source::Screen, now));
        let view = d.limits_view(now);
        let agents: Vec<Agent> = view.agents.iter().map(|a| a.agent).collect();
        assert_eq!(
            agents,
            [Agent::Claude, Agent::Gemini],
            "the kinds open, in the dock's order"
        );
        let claude = view.agents[0].five_hour.expect("the tap's figure");
        assert_eq!(
            (claude.source, claude.used_pct),
            (Source::StatusLine, 100.0),
            "lifted by the screen"
        );
        assert_eq!(view.agents[1].quota.map(|q| q.resets_at), Some(Some(quota)));
        stop(&mut d);
    }
}
