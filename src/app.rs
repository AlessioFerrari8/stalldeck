//! Deck state and key handling. The terminal and the event loop live in main.rs.

use crate::hub::{self, Hub, HubEvent, View};
use crate::layout::{self, SavedPane};
use crate::model::Status;
use crate::platform;
use crate::pty::Kind;
use crate::stats::Stats;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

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

    /// The key typed to the program when the prefix is pressed twice.
    pub fn key(self) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(self.0), KeyModifiers::CONTROL)
    }
}

/// What one person at one terminal sees and does, on top of the [`Hub`], which has the panes and
/// what is known about them.
pub struct Deck {
    pub hub: Hub,
    /// The place of the focused pane among the Hub's.
    pub focus: usize,
    /// All panes tiled, instead of only the focused one.
    pub grid: bool,
    /// In the grid, the focused pane shown alone for a while; `z` or `Enter` tiles again.
    pub zoom: bool,
    pub sidebar: bool,
    pub mode: Mode,
    pub prefix: Prefix,
    pub flash: Option<(String, Instant)>,
    pub launch_cwd: PathBuf,
    /// Inner size (rows, cols) a new pane starts with; refreshed on every draw.
    pub pane_size: (u16, u16),
    /// Whether each of `Kind::ALL` can be started: its program is on `PATH`. Read once, at
    /// start; a shell is always available.
    pub available: [bool; 4],
    /// Alerts that arrived since the log was last opened.
    pub unread: usize,
    /// Whether a context warning rings the terminal bell (`--no-bell` turns it off).
    pub bell: bool,
    /// A bell is due: the main loop rings it after the next frame and clears this.
    pub pending_bell: bool,
}

impl Deck {
    pub fn new(prefix: Prefix, stats: Stats, dirty: Arc<AtomicBool>, launch_cwd: PathBuf) -> Self {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let available = Kind::ALL.map(|k| k == Kind::Shell || platform::on_path(&k.program(), &path));
        Self {
            hub: Hub::new(stats, dirty),
            focus: 0,
            grid: false,
            zoom: false,
            sidebar: true,
            mode: Mode::Normal,
            prefix,
            flash: None,
            launch_cwd,
            pane_size: (24, 80),
            available,
            unread: 0,
            bell: false,
            pending_bell: false,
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

    /// Takes what happened in the Hub since the last time; every change made to it is followed by
    /// this. An alert is shown in the footer as `title: body` and counted as unread unless the log
    /// is open. With the log open the selection moves down with the entry it was on, since it
    /// counts from the newest; when that entry was the oldest and fell off, it stays on the oldest.
    pub fn apply_events(&mut self) {
        for event in self.hub.take_events() {
            match event {
                HubEvent::Alert(entry) => {
                    self.flash(format!("{}: {}", entry.title, entry.body));
                    match &mut self.mode {
                        Mode::Log { sel } => *sel = (*sel + 1).min(self.hub.log.len().saturating_sub(1)),
                        _ => self.unread += 1,
                    }
                }
                HubEvent::Bell => self.pending_bell |= self.bell,
                HubEvent::PanesChanged => {
                    self.focus = self.focus.min(self.hub.panes.len().saturating_sub(1));
                }
            }
        }
    }

    pub fn current_flash(&self) -> Option<&str> {
        self.flash
            .as_ref()
            .filter(|(_, at)| at.elapsed() < FLASH_FOR)
            .map(|(t, _)| t.as_str())
    }

    /// Starts `kind` in `cwd` and focuses it.
    pub fn add_pane(&mut self, kind: Kind, cwd: &Path) -> Result<()> {
        self.add_pane_with_args(kind, cwd, &[])
    }

    /// Starts `kind`'s program with `args` (like `Kind::resume_args`) in `cwd`, and focuses it.
    /// A relative `cwd` is taken from the folder the deck was started in and kept absolute, so
    /// a saved layout opens the same folders wherever it is restored from.
    pub fn add_pane_with_args(&mut self, kind: Kind, cwd: &Path, args: &[String]) -> Result<()> {
        let cwd = self.in_launch_cwd(cwd);
        let added = self.hub.add_pane_with_args(kind, &cwd, args, self.pane_size);
        self.apply_events();
        self.focus_pane(added?);
        Ok(())
    }

    /// Opens a pane of the layout named `layout` again (see `Hub::prepare_saved`), and focuses it.
    pub fn add_saved_pane(&mut self, layout: &str, saved: &SavedPane, resume: bool) -> Result<()> {
        let saved = SavedPane {
            cwd: self.in_launch_cwd(&saved.cwd),
            ..saved.clone()
        };
        let started = self.hub.prepare_saved(layout, &saved, resume, self.pane_size)?.spawn();
        let added = self.hub.insert(started).0;
        self.apply_events();
        self.focus_pane(added?);
        Ok(())
    }

    /// `dir` made absolute, from the folder the deck was started in.
    fn in_launch_cwd(&self, dir: &Path) -> PathBuf {
        let joined = self.launch_cwd.join(dir);
        std::path::absolute(&joined).unwrap_or(joined)
    }

    pub fn close_focused(&mut self) {
        if let Some(id) = self.focused() {
            drop(self.hub.close(id));
            self.apply_events();
        }
    }

    /// `r` and `R`: restarts the focused pane once its program has exited. A pane that still
    /// runs is left alone: closing it is `x`, never a side effect.
    fn restart_focused(&mut self, resume: bool) {
        let Some(pane) = self.hub.panes.get(self.focus) else {
            self.flash("no pane to restart");
            return;
        };
        if !pane.exited() {
            self.flash(format!("still running · {} x closes it", self.prefix.label()));
            return;
        }
        let restarted = self.hub.respawn(pane.id, resume, self.pane_size);
        self.apply_events();
        if let Err(e) = restarted {
            self.flash(format!("{e:#}"));
        }
    }

    /// The id of the focused pane.
    fn focused(&self) -> Option<u64> {
        self.hub.panes.get(self.focus).map(|p| p.id)
    }

    /// Focuses pane `id`, when it is still open. Returns whether it is.
    fn focus_pane(&mut self, id: u64) -> bool {
        let place = self.hub.panes.iter().position(|p| p.id == id);
        self.focus = place.unwrap_or(self.focus);
        place.is_some()
    }

    pub fn focus_index(&mut self, i: usize) {
        if i < self.hub.panes.len() {
            self.focus = i;
        }
    }

    pub fn focus_next(&mut self, step: isize) {
        let n = self.hub.panes.len() as isize;
        if n > 0 {
            self.focus = (self.focus as isize + step).rem_euclid(n) as usize;
        }
    }

    /// Takes the newest poll, if any. Returns true when something changed.
    pub fn poll_stats(&mut self) -> bool {
        let changed = self.hub.poll_stats();
        self.apply_events();
        changed
    }

    /// The view a saved layout keeps.
    fn view(&self) -> View {
        View {
            focus: self.focused(),
            grid: self.grid,
            sidebar: self.sidebar,
        }
    }

    /// Saves the deck's layout as `name`. Returns where it went.
    pub fn save_layout(&self, name: &str) -> Result<PathBuf> {
        let dir = self
            .hub
            .layouts_dir
            .as_deref()
            .with_context(|| format!("no place to save layouts: {}", platform::config_dir_missing()))?;
        layout::save(dir, name, &self.hub.snapshot(self.view()))
    }

    /// The directories the new pane dialog offers.
    pub fn recent_dirs(&self) -> Vec<PathBuf> {
        hub::existing_dirs(self.hub.recent_dirs())
    }

    pub fn needs_you(&self) -> usize {
        self.hub
            .panes
            .iter()
            .filter(|p| {
                self.hub
                    .session(p)
                    .is_some_and(|s| matches!(s.status, Status::NeedsYou { .. }))
            })
            .count()
    }

    /// Panes whose agent waits: (pane index, status rank, since when). Rank 0 needs you,
    /// rank 1 hit a usage limit.
    pub fn waiting(&self) -> Vec<(usize, u8, Option<DateTime<Utc>>)> {
        self.hub
            .panes
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                let s = self.hub.session(p)?;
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
                        .hub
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
                        if let Some(id) = self.focused() {
                            let renamed = self.hub.rename(id, Some(&input));
                            self.apply_events();
                            if let Err(e) = renamed {
                                self.flash(format!("{e:#}"));
                            }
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
        let last = self.hub.log.len().saturating_sub(1);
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
                if let Some(pane) = self.hub.log_entry(sel).map(|e| e.pane)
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

    fn on_command(&mut self, key: KeyEvent) -> Action {
        if self.prefix.matches(&key) {
            // Prefix twice sends the key itself to the program.
            self.send_key(self.prefix.key());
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
                if let Some(p) = self.hub.panes.get(self.focus) {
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
                if self.hub.panes.is_empty() {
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
                if !self.hub.panes.is_empty() {
                    self.mode = Mode::Scroll;
                }
            }
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('q') => {
                return if self.hub.panes.iter().any(|p| !p.exited()) {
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
        let Some(pane) = self.hub.panes.get_mut(self.focus) else {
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
        if let Some(p) = self.hub.panes.get_mut(index) {
            p.scroll = if up {
                (p.scroll + 3).min(p.history())
            } else {
                p.scroll.saturating_sub(3)
            };
        }
    }

    fn send_key(&mut self, key: KeyEvent) {
        if let Some(id) = self.focused_live() {
            self.hub.key(id, key);
        }
    }

    /// The id of the focused pane, taken back to its live screen for an input.
    fn focused_live(&mut self) -> Option<u64> {
        let pane = self.hub.panes.get_mut(self.focus)?;
        pane.scroll = 0;
        Some(pane.id)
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
                if let Some(id) = self.focused_live() {
                    self.hub.paste(id, text);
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
    use crate::hub::testing::{context_update, needs_you_update, shows, stats, wait_until};
    use crate::hub::{LOG_CAP, LogLevel};
    use crate::keys;
    use crate::platform::testing::{self, TempDir};
    use crate::stats::AlertMsg;
    use std::sync::mpsc::channel;

    fn deck() -> Deck {
        let dirty = Arc::new(AtomicBool::new(false));
        Deck::new(Prefix('b'), stats(&dirty), dirty, PathBuf::from("/tmp"))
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
        let other = TempDir::new("other");
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.add_pane(Kind::Shell, other.path()).unwrap();
        assert_eq!((d.hub.panes.len(), d.focus), (2, 1));
        d.on_key(ctrl('b'));
        d.on_key(key('1'));
        assert_eq!(d.focus, 0);
        d.on_key(ctrl('b'));
        d.on_key(key('x'));
        assert_eq!((d.hub.panes.len(), d.focus), (1, 0));
        assert_eq!(d.hub.panes[0].cwd, other.path());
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
        assert_eq!(d.hub.panes[0].cwd, folder);
        assert_eq!(d.hub.panes[1].cwd, folder);
        assert_eq!(
            d.hub.snapshot(d.view()).panes[0].cwd,
            folder,
            "the layout saves it absolute"
        );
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
        d.hub.update = Some(needs_you_update(d.hub.panes[1].id, Utc::now()));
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

    /// Two shells, the second one in `other`; the first one exits with code 3 and is focused.
    fn deck_with_an_exited_shell(other: &TempDir) -> Deck {
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.add_pane(Kind::Shell, other.path()).unwrap();
        d.focus_index(0);
        d.hub.panes[0].write(b"exit 3\r");
        wait_until("the shell to exit", || d.hub.panes[0].exited());
        d
    }

    #[test]
    fn r_and_shift_r_restart_the_focused_pane() {
        let other = TempDir::new("other");
        for c in ['r', 'R'] {
            let mut d = deck_with_an_exited_shell(&other);
            let (old, neighbour) = (d.hub.panes[0].id, d.hub.panes[1].id);
            d.on_key(ctrl('b'));
            d.on_key(key(c));
            assert_ne!(d.hub.panes[0].id, old, "{c}");
            assert!(!d.hub.panes[0].exited());
            assert_eq!(d.hub.panes[1].id, neighbour);
            assert_eq!(d.focus, 0);
            assert!(d.current_flash().is_none(), "{:?}", d.current_flash());
        }
    }

    #[test]
    fn resuming_a_session_that_is_open_says_so() {
        let other = TempDir::new("other");
        let mut d = deck_with_an_exited_shell(&other);
        // Shells stand in for Claude, and the folder is none: nothing starts the real program.
        for pane in &mut d.hub.panes {
            pane.kind = Kind::Claude;
            pane.cwd = "/definitely/not/here".into();
        }
        d.hub.panes[0].last_session = Some("abc".into());
        d.hub.absorb(needs_you_update(d.hub.panes[1].id, Utc::now()));
        let old = d.hub.panes[0].id;
        d.on_key(ctrl('b'));
        d.on_key(key('R'));
        assert_eq!(d.current_flash(), Some("its session is open in pane 2"));
        assert_eq!(d.hub.panes[0].id, old);
    }

    #[test]
    fn restart_leaves_a_running_pane_alone() {
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        let id = d.hub.panes[0].id;
        d.on_key(ctrl('b'));
        d.on_key(key('r'));
        assert_eq!(d.hub.panes[0].id, id);
        assert!(!d.hub.panes[0].exited());
        assert!(d.current_flash().is_some_and(|f| f.contains("still running")));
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
        assert_eq!(d.hub.panes[0].name.as_deref(), Some("rvw"));

        d.on_key(ctrl('b'));
        d.on_key(key(','));
        assert_eq!(d.mode, Mode::Rename { input: "rvw".into() }, "it starts from the name");
        d.on_key(key('x'));
        d.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(d.hub.panes[0].name.as_deref(), Some("rvw"), "Esc keeps the name");

        d.on_key(ctrl('b'));
        d.on_key(key(','));
        for _ in 0..3 {
            d.on_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        }
        d.on_key(enter);
        assert_eq!(d.hub.panes[0].name, None, "empty goes back to the project");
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

    #[test]
    fn every_alert_of_a_poll_is_unread_and_the_last_one_shows() {
        let (tx, rx) = channel();
        let stats = Stats {
            rx,
            panes: Arc::default(),
            process_data: true,
        };
        let mut d = Deck::new(Prefix('b'), stats, Arc::default(), PathBuf::from("/tmp"));
        d.bell = true;
        assert!(!d.poll_stats(), "no poll yet");
        let mut update = needs_you_update(999, Utc::now());
        update.alerts = ["api needs you", "web needs you"]
            .map(|title| AlertMsg {
                pane: None,
                level: LogLevel::Warn,
                title: title.into(),
                body: "Bash: ls".into(),
            })
            .into();
        tx.send(update).unwrap();
        assert!(d.poll_stats());
        assert_eq!((d.hub.log.len(), d.unread), (2, 2));
        assert_eq!(d.current_flash(), Some("web needs you: Bash: ls"), "the last one shows");
        assert!(!d.pending_bell, "stalltop rings for its own alerts");
    }

    #[test]
    fn a_context_warning_rings_the_bell() {
        let mut d = deck();
        d.bell = true;
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.hub.panes[0].kind = Kind::Claude;
        d.hub.absorb(context_update(d.hub.panes[0].id, 190_000));
        d.apply_events();
        assert!(d.pending_bell);
    }

    #[test]
    fn without_a_bell_a_context_warning_stays_quiet() {
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.hub.panes[0].kind = Kind::Claude;
        d.hub.absorb(context_update(d.hub.panes[0].id, 190_000));
        d.apply_events();
        assert_eq!(d.hub.log.len(), 1);
        assert!(!d.pending_bell);
    }

    /// An alert about `pane`, as it reaches the deck.
    fn alert(d: &mut Deck, pane: Option<u64>, level: LogLevel, title: &str, body: &str) {
        d.hub.alert(pane, level, title.into(), body.into());
        d.apply_events();
    }

    #[test]
    fn the_log_opens_marks_read_and_goes_to_the_pane() {
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.focus_index(0);
        let pane = d.hub.panes[1].id;
        alert(&mut d, Some(pane), LogLevel::Warn, "2 claude", "x");
        alert(&mut d, None, LogLevel::Info, "other", "y");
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
            alert(&mut d, None, LogLevel::Info, t, "");
        }
        d.mode = Mode::Log { sel: 2 };
        assert_eq!(d.hub.log_entry(2).unwrap().title, "a");
        alert(&mut d, None, LogLevel::Bad, "d", "");
        assert_eq!(d.mode, Mode::Log { sel: 3 });
        assert_eq!(
            d.hub.log_entry(3).unwrap().title,
            "a",
            "still the entry the user picked"
        );
        assert_eq!(d.unread, 3, "the open log reads the new one");

        // A full log drops its oldest: a selection on it stays on the new oldest.
        while d.hub.log.len() < LOG_CAP {
            alert(&mut d, None, LogLevel::Info, "x", "");
        }
        d.mode = Mode::Log { sel: LOG_CAP - 1 };
        alert(&mut d, None, LogLevel::Info, "y", "");
        assert_eq!(d.mode, Mode::Log { sel: LOG_CAP - 1 });
        assert!(d.hub.log_entry(LOG_CAP - 1).is_some());
    }

    #[test]
    fn enter_on_the_entry_of_a_closed_pane_stays_put() {
        let mut d = deck();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        let pane = d.hub.panes[1].id;
        alert(&mut d, Some(pane), LogLevel::Warn, "2 claude", "x");
        d.close_focused();
        d.mode = Mode::Log { sel: 0 };
        d.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!((d.mode.clone(), d.focus), (Mode::Normal, 0));
        assert_eq!(d.current_flash(), Some("that pane is closed"));
        // An empty log does not mind either.
        d.hub.log.clear();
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
        assert_eq!(d.hub.panes.len(), 1, "and does nothing else");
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
    fn w_saves_the_layout_under_a_valid_name() {
        let tmp = TempDir::new("save");
        let dir = tmp.path().join("layouts");
        std::fs::create_dir(&dir).unwrap();
        let mut d = deck();
        d.hub.layouts_dir = Some(dir.clone());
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

    #[test]
    fn a_saved_layout_has_the_view() {
        let tmp = TempDir::new("view");
        let mut d = deck();
        d.hub.layouts_dir = Some(tmp.path().to_path_buf());
        for _ in 0..3 {
            d.add_pane(Kind::Shell, &std::env::temp_dir()).unwrap();
        }
        d.focus_index(1);
        d.grid = true;
        d.sidebar = false;
        d.save_layout("work").unwrap();
        let l = layout::load(tmp.path(), "work").unwrap();
        assert_eq!((l.panes.len(), l.focus, l.grid, l.sidebar), (3, 1, true, false));
    }

    /// A deck with one pane, a shell that runs `script`; None where the system has no form of it.
    fn deck_running(script: &str) -> Option<Deck> {
        let (_, args) = testing::script(script, None)?;
        let mut d = deck();
        d.add_pane_with_args(Kind::Shell, &std::env::temp_dir(), &args).unwrap();
        Some(d)
    }

    #[test]
    fn the_prefix_twice_types_its_own_key() {
        let Some(mut d) = deck_running("stty raw -echo; printf 'ready '; head -c 1 | cat -v; sleep 30") else {
            return;
        };
        shows(&d.hub, 0, "ready");
        d.hub.panes[0].scroll = 1;
        d.on_key(ctrl('b'));
        d.on_key(ctrl('b'));
        shows(&d.hub, 0, "ready ^B");
        assert_eq!((d.mode.clone(), d.hub.panes[0].scroll), (Mode::Normal, 0));
    }

    #[test]
    fn a_paste_goes_to_the_program_unless_a_dialog_takes_it() {
        let Some(mut d) = deck_running("stty raw -echo; printf 'ready '; head -c 3 | cat -v; sleep 30") else {
            return;
        };
        shows(&d.hub, 0, "ready");
        d.mode = Mode::Rename { input: String::new() };
        d.on_paste("logs");
        assert_eq!(d.mode, Mode::Rename { input: "logs".into() });
        d.mode = Mode::Normal;
        d.hub.panes[0].scroll = 1;
        d.on_paste("a\nb");
        shows(&d.hub, 0, "ready a^Mb");
        assert_eq!(d.hub.panes[0].scroll, 0, "back to the live screen");
    }

    /// A shell that prints `line 0` to `line 199`, then stays, so the history keeps still.
    fn deck_with_history() -> Option<Deck> {
        let script = "i=0; while [ $i -lt 200 ]; do echo line $i; i=$((i+1)); done; sleep 30";
        let mut d = deck_running(script)?;
        wait_until("the last line", || {
            d.hub.panes[0].frame().is_some_and(|f| {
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
        let h = d.hub.panes[0].history();
        assert!(h > 100, "{h}");
        let code = |c| KeyEvent::new(c, KeyModifiers::NONE);
        d.on_key(ctrl('b'));
        d.on_key(key('['));
        assert_eq!(d.mode, Mode::Scroll);
        d.on_key(key('g'));
        assert_eq!(d.hub.panes[0].scroll, h, "g goes to the oldest row");
        d.on_key(key('k'));
        d.on_key(code(KeyCode::PageUp));
        assert_eq!(d.hub.panes[0].scroll, h, "no further than the history");
        d.on_key(key('j'));
        assert_eq!(d.hub.panes[0].scroll, h - 1);
        d.on_key(key('G'));
        assert_eq!(d.hub.panes[0].scroll, 0);
        d.on_key(key('k'));
        assert_eq!(d.hub.panes[0].scroll, 1);
        d.on_key(code(KeyCode::Esc));
        assert_eq!((d.mode.clone(), d.hub.panes[0].scroll), (Mode::Normal, 0));

        d.scroll_pane(0, true);
        assert_eq!(d.hub.panes[0].scroll, 3);
        for _ in 0..200 {
            d.scroll_pane(0, true);
        }
        assert_eq!(d.hub.panes[0].scroll, h, "the wheel stops at the oldest row too");
        d.on_key(key('x'));
        assert_eq!(d.hub.panes[0].scroll, 0, "typing goes back to the live screen");
    }

    #[test]
    fn home_is_expanded() {
        let home = platform::home_dir(&platform::process_env).unwrap();
        assert_eq!(expand_home("~"), PathBuf::from(&home));
        assert_eq!(expand_home("~/x"), PathBuf::from(&home).join("x"));
        assert_eq!(expand_home("/a"), PathBuf::from("/a"));
        assert_eq!(expand_home("~bob"), PathBuf::from("~bob"));
    }
}
