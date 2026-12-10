//! Deck state and key handling. The terminal and the event loop live in main.rs.

use crate::keys;
use crate::link::PaneKey;
use crate::pty::{Kind, Pane};
use crate::stats::{Stats, Update};
use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use stalltop::model::{Session, Status};
use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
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
    /// Typing the directory for the new pane.
    NewDir {
        kind: Kind,
        input: String,
    },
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
    stats: Stats,
    dirty: Arc<AtomicBool>,
    next_id: u64,
}

impl Deck {
    pub fn new(prefix: Prefix, stats: Stats, dirty: Arc<AtomicBool>, launch_cwd: PathBuf) -> Self {
        let path = std::env::var_os("PATH").unwrap_or_default();
        let available = Kind::ALL.map(|k| k == Kind::Shell || on_path(&k.program(), &path));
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

    pub fn current_flash(&self) -> Option<&str> {
        self.flash
            .as_ref()
            .filter(|(_, at)| at.elapsed() < FLASH_FOR)
            .map(|(t, _)| t.as_str())
    }

    /// Starts `kind` in `cwd` and focuses it.
    pub fn add_pane(&mut self, kind: Kind, cwd: &Path) -> Result<()> {
        if !cwd.is_dir() {
            bail!("{} is not a directory", cwd.display());
        }
        let pane = Pane::spawn(self.next_id, kind, cwd, self.pane_size, self.dirty.clone())?;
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
        let keys: Vec<PaneKey> = self
            .panes
            .iter()
            .map(|p| PaneKey {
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

    /// Takes the newest poll, if any. Returns true when something changed.
    pub fn poll_stats(&mut self) -> bool {
        let mut changed = false;
        while let Ok(update) = self.stats.rx.try_recv() {
            if let Some((title, body)) = update.alerts.last() {
                self.flash = Some((format!("{title}: {body}"), Instant::now()));
            }
            self.update = Some(update);
            changed = true;
        }
        changed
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

    /// Cost and tokens of the sessions running in this deck. The cost leaves out
    /// sessions whose model has no known price.
    pub fn totals(&self) -> (f64, u64) {
        self.panes
            .iter()
            .filter_map(|p| self.session(p))
            .fold((0.0, 0), |(cost, tokens), s| {
                (cost + s.cost_usd.unwrap_or(0.0), tokens + s.tokens.total())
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
                    };
                }
                Action::None
            }
            Mode::NewDir { kind, mut input } => {
                match key.code {
                    KeyCode::Esc => self.mode = Mode::Normal,
                    KeyCode::Enter => {
                        self.mode = Mode::Normal;
                        let dir = expand_home(input.trim());
                        if let Err(e) = self.add_pane(kind, &dir) {
                            self.flash(format!("{e:#}"));
                        }
                    }
                    KeyCode::Backspace => {
                        input.pop();
                        self.mode = Mode::NewDir { kind, input };
                    }
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                        input.push(c);
                        self.mode = Mode::NewDir { kind, input };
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
            Mode::Help => {
                self.mode = Mode::Normal;
                Action::None
            }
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
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => pane.scroll += 1,
            KeyCode::Down | KeyCode::Char('j') => pane.scroll = pane.scroll.saturating_sub(1),
            KeyCode::PageUp => pane.scroll += page,
            KeyCode::PageDown => pane.scroll = pane.scroll.saturating_sub(page),
            KeyCode::Home | KeyCode::Char('g') => pane.scroll = usize::MAX / 2,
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
            p.scroll = if up { p.scroll + 3 } else { p.scroll.saturating_sub(3) };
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
            Mode::NewDir { input, .. } => input.push_str(text.trim()),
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
pub fn next_waiting(cands: &[(usize, u8, Option<DateTime<Utc>>)], focus: usize) -> Option<usize> {
    let mut order: Vec<_> = cands.iter().filter(|c| c.1 <= 1).collect();
    order.sort_by_key(|&&(i, rank, since)| (rank, since, i));
    let next = match order.iter().position(|c| c.0 == focus) {
        Some(k) => order.get(k + 1).or(order.first()),
        None => order.first(),
    };
    next.map(|c| c.0)
}

/// Whether `program` is an executable file in one of the directories of `path` (a `PATH`
/// value). A program given with a `/` is checked where it is.
pub fn on_path(program: &str, path: &OsStr) -> bool {
    let executable = |p: &Path| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        return executable(Path::new(program));
    }
    std::env::split_paths(path).any(|dir| executable(&dir.join(program)))
}

pub fn expand_home(s: &str) -> PathBuf {
    match s.strip_prefix("~") {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
            home.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::{Options, start};

    fn deck() -> Deck {
        let dirty = Arc::new(AtomicBool::new(false));
        let stats = start(
            Options {
                home: Some(PathBuf::from("/nonexistent")),
                desktop: false,
                bell: false,
                interval: Duration::from_secs(3600),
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
        assert!(matches!(&d.mode, Mode::NewDir { kind: Kind::Shell, input } if input == "/tmp"));
        d.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(d.mode, Mode::Normal);
    }

    #[test]
    fn a_pane_is_created_focused_and_closed() {
        let mut d = deck();
        d.add_pane(Kind::Shell, Path::new("/tmp")).unwrap();
        d.add_pane(Kind::Shell, Path::new("/")).unwrap();
        assert_eq!((d.panes.len(), d.focus), (2, 1));
        d.on_key(ctrl('b'));
        d.on_key(key('1'));
        assert_eq!(d.focus, 0);
        d.on_key(ctrl('b'));
        d.on_key(key('x'));
        assert_eq!((d.panes.len(), d.focus), (1, 0));
        assert_eq!(d.panes[0].cwd, Path::new("/"));
    }

    #[test]
    fn focus_wraps_around() {
        let mut d = deck();
        for _ in 0..3 {
            d.add_pane(Kind::Shell, Path::new("/tmp")).unwrap();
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
        d.add_pane(Kind::Shell, Path::new("/tmp")).unwrap();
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
        use stalltop::model::{Activity, Agent, DayTotals, Snapshot, into_session};
        let status = Status::NeedsYou {
            what: "Bash: ls".into(),
            since,
        };
        let s = into_session(
            Agent::Claude,
            "abc",
            Some(1),
            Path::new("/tmp"),
            since,
            status,
            &Activity::default(),
            since,
        );
        Update {
            snapshot: Snapshot {
                at: since,
                sessions: vec![s],
                today: DayTotals::default(),
                providers: vec![],
            },
            links: std::collections::HashMap::from([(pane_id, 0)]),
            alerts: vec![],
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
        d.add_pane(Kind::Shell, Path::new("/tmp")).unwrap();
        d.add_pane(Kind::Shell, Path::new("/tmp")).unwrap();
        d.focus_waiting();
        assert_eq!(d.focus, 1);
        assert!(d.current_flash().is_some_and(|f| f.contains("nobody")));
    }

    #[test]
    fn prefix_space_jumps_to_the_pane_that_needs_you() {
        let mut d = deck();
        for _ in 0..3 {
            d.add_pane(Kind::Shell, Path::new("/tmp")).unwrap();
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
            d.add_pane(Kind::Shell, Path::new("/tmp")).unwrap();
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
    fn programs_are_found_on_the_path() {
        let dir = std::env::temp_dir().join(format!("stalldeck-on-path-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let agent = dir.join("fakeagent");
        std::fs::write(&agent, "#!/bin/sh\n").unwrap();
        let path = std::env::join_paths(["/nonexistent".into(), dir.clone()]).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let found = on_path("fakeagent", &path);
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o644)).unwrap();
        let not_executable = on_path("fakeagent", &path);
        let missing = on_path("otheragent", &path);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(found);
        assert!(!not_executable);
        assert!(!missing);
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

    #[test]
    fn home_is_expanded() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(expand_home("~"), PathBuf::from(&home));
        assert_eq!(expand_home("~/x"), PathBuf::from(&home).join("x"));
        assert_eq!(expand_home("/a"), PathBuf::from("/a"));
        assert_eq!(expand_home("~bob"), PathBuf::from("~bob"));
    }
}
