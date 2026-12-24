//! Drawing. `layout` is shared with mouse handling so clicks hit what was drawn.

pub mod limits;
pub mod overlay;
pub mod pane;
pub mod sidebar;
pub mod theme;

use crate::app::{Deck, Ending, Mode, Preset};
use crate::command::CommandLine;
use crate::keymap::{Act, Key, Keymap};
use crate::model::{self as fmt, Session, Status};
use crate::platform;
use crate::pty::Kind;
use chrono::{DateTime, FixedOffset, Local, Offset, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::borrow::Cow;
use std::time::Duration;

/// Below this width the list would crowd the panes out.
const MIN_WIDTH_FOR_LIST: u16 = 72;
/// From this height on a rule sets the footer apart.
const MIN_HEIGHT_FOR_RULE: u16 = 16;
/// From this height on a pane has a blank row under its title, and the list one around its entries.
const AIRY: u16 = 12;

/// Cells of the list on a screen `width` wide, without the rule on its right.
pub fn list_width(width: u16) -> u16 {
    (width * 3 / 10).clamp(26, 32) - 1
}

/// The entries of the list, in the rows `room`: (pane index, rect), and the last row when it is to say how many
/// panes are not among them. Two rows each with a blank one between them, two rows, or one, whichever still has
/// them all and leaves `spare` rows under them, or else has them all. When not even that does, as many as there
/// are rows for, from the pane `first` on, or from as near to it as has the pane `focus` among them.
fn entries(room: Rect, n: usize, focus: usize, first: usize, spare: usize) -> (Vec<(usize, Rect)>, Option<Rect>) {
    let rows = usize::from(room.height);
    if n == 0 || rows == 0 {
        return (Vec::new(), None);
    }
    let row = |y: usize, height: u16| Rect {
        y: room.y + y as u16,
        height,
        ..room
    };
    for spare in [spare, 0] {
        for (height, pitch) in [(2, 3), (2, 2), (1, 1)] {
            if (n - 1) * pitch + usize::from(height) + spare <= rows {
                return ((0..n).map(|i| (i, row(i * pitch, height))).collect(), None);
            }
        }
    }
    let shown = rows - 1;
    // It moves only for a focus that would be outside: a click on an entry leaves it under the pointer.
    let first = first.min(focus).max((focus + 1).saturating_sub(shown)).min(n - shown);
    let seen = (first..first + shown).enumerate();
    (seen.map(|(y, i)| (i, row(y, 1))).collect(), Some(row(shown, 1)))
}

/// Where everything is on screen.
#[derive(Debug, Default, Clone)]
pub struct Frames {
    pub footer: Rect,
    /// The list of the panes, without the rule beside it.
    pub sidebar: Option<Rect>,
    /// Its last row, kept for `no process data on this system` when the stats source has none.
    pub note: Option<Rect>,
    /// Its entries: (pane index, rect of one or two rows).
    pub entries: Vec<(usize, Rect)>,
    /// The row that says how many panes are not among the entries.
    pub more: Option<Rect>,
    /// `+ New agent`.
    pub new: Option<Rect>,
    /// What is left under it, for the limits (spec §6.5.9).
    pub dock: Option<Rect>,
    /// Visible panes: (pane index, rect with its title line).
    pub panes: Vec<(usize, Rect)>,
    /// The thin rules between all of these, one cell wide or high.
    pub rules: Vec<Rect>,
    pub body: Rect,
}

impl Frames {
    /// The pane a left click at `at` focuses: that of its entry or the pane itself.
    pub fn focus_at(&self, at: Position) -> Option<usize> {
        let mut all = self.entries.iter().chain(&self.panes);
        all.find(|(_, r)| r.contains(at)).map(|(i, _)| *i)
    }
}

/// Cells `s` takes on screen.
fn cells(s: &str) -> usize {
    Span::raw(s).width()
}

/// `s` cut to `max` characters, with `…` as the last one when something was cut.
fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn spans_width(spans: &[Span]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// Where the program of a pane is drawn: under the title, with a column free on either side.
pub fn inside(pane: Rect) -> Rect {
    let above = if pane.height >= AIRY { 2 } else { 1 };
    Rect {
        x: pane.x + 1,
        y: pane.y + above,
        width: pane.width.saturating_sub(2),
        height: pane.height.saturating_sub(above),
    }
}

pub fn layout(area: Rect, deck: &Deck) -> Frames {
    let mut frames = Frames::default();
    let mut above = area.height.saturating_sub(1);
    frames.footer = Rect {
        y: area.y + above,
        height: area.height.min(1),
        ..area
    };
    if area.height >= MIN_HEIGHT_FOR_RULE {
        above -= 1;
        frames.rules.push(Rect {
            y: area.y + above,
            height: 1,
            ..area
        });
    }
    frames.body = Rect { height: above, ..area };

    let n = deck.remote.panes.len();
    if deck.sidebar && area.width >= MIN_WIDTH_FOR_LIST {
        let width = list_width(area.width);
        let list = Rect { width, ..frames.body };
        frames.rules.push(Rect {
            x: list.right(),
            width: 1,
            ..list
        });
        frames.body.x += width + 1;
        frames.body.width -= width + 1;
        lay_out_list(&mut frames, list, deck);
    }
    if n > 0 {
        let visible = deck.visible();
        if deck.grid && visible.len() > 1 && !deck.zoom {
            let (cells, rules) = arrange(frames.body, visible.len(), deck.preset);
            frames.panes = cells.into_iter().map(|(at, cell)| (visible[at], cell)).collect();
            frames.rules.extend(rules);
        } else {
            frames.panes = vec![(deck.focus.min(n - 1), frames.body)];
        }
    }
    frames
}

/// The list from the top: the name and the cost, the entries, `+ New agent`, and what is left for the limits.
fn lay_out_list(frames: &mut Frames, list: Rect, deck: &Deck) {
    let air = u16::from(list.height >= AIRY);
    let mut bottom = list.bottom();
    if !deck.remote.process_data && list.height > 4 {
        bottom -= 1;
        frames.note = Some(Rect {
            y: bottom,
            height: 1,
            ..list
        });
    }
    let top = (list.y + 1 + air).min(bottom);
    // One row less for `+ New agent`, and the blank one above it.
    let room = Rect {
        y: top,
        height: (bottom - top).saturating_sub(1 + air),
        ..list
    };
    // A blank row and one of limits, where there are any to show.
    let spare = if deck.remote.limit_agents().is_empty() { 0 } else { 2 };
    let n = deck.remote.panes.len();
    (frames.entries, frames.more) = entries(room, n, deck.focus, deck.list_first, spare);
    let last = frames
        .entries
        .iter()
        .map(|(_, r)| r.bottom())
        .chain(frames.more.map(|r| r.bottom()));
    let new = last.max().map_or(top, |end| end + air);
    if new < bottom {
        frames.new = Some(Rect {
            y: new,
            height: 1,
            ..list
        });
        frames.dock = Some(Rect {
            y: new + 1,
            height: bottom - new - 1,
            ..list
        });
    }
    frames.sidebar = Some(list);
}

/// The first cell of part `i` of `parts` of `size` cells from `first` on, and how many it has, with a cell for a
/// rule after each but the last.
fn part(first: u16, size: u16, parts: usize, i: usize) -> (u16, u16) {
    let edge = |i: usize| (usize::from(size) + 1) * i / parts;
    (first + edge(i) as u16, (edge(i + 1) - edge(i)).saturating_sub(1) as u16)
}

/// `n` panes in `area` as `preset` places them, each with its number from 0, and the rules between them.
fn arrange(area: Rect, n: usize, preset: Preset) -> (Vec<(usize, Rect)>, Vec<Rect>) {
    match preset {
        Preset::Grid => tile(area, n, (n as f64).sqrt().ceil() as usize),
        Preset::Columns => tile(area, n, n),
        Preset::Rows => tile(area, n, 1),
        Preset::Main if n < 2 => tile(area, n, 1),
        Preset::Main => {
            // Three fifths for the main one: what stands beside it is for keeping an eye on.
            let width = u16::try_from(u32::from(area.width) * 3 / 5).unwrap_or(area.width);
            let main = Rect { width, ..area };
            let beside = Rect {
                x: area.x + (width + 1).min(area.width),
                width: area.width.saturating_sub(width + 1),
                ..area
            };
            let (stack, mut rules) = tile(beside, n - 1, 1);
            rules.push(Rect {
                x: main.right(),
                width: u16::from(width < area.width),
                ..area
            });
            let stack = stack.into_iter().map(|(at, cell)| (at + 1, cell));
            (std::iter::once((0, main)).chain(stack).collect(), rules)
        }
    }
}

/// `n` panes tiled in rows of `cols` that fill `area`, but for the rules between them. The last row's panes share
/// its whole width.
fn tile(area: Rect, n: usize, cols: usize) -> (Vec<(usize, Rect)>, Vec<Rect>) {
    let rows = n.div_ceil(cols);
    let (mut panes, mut rules) = (Vec::new(), Vec::new());
    for r in 0..rows {
        let in_row = if r == rows - 1 { n - cols * (rows - 1) } else { cols };
        let (y, height) = part(area.y, area.height, rows, r);
        if r > 0 {
            rules.push(Rect {
                y: y.saturating_sub(1),
                height: 1,
                ..area
            });
        }
        for c in 0..in_row {
            let (x, width) = part(area.x, area.width, in_row, c);
            if c > 0 {
                rules.push(Rect::new(x.saturating_sub(1), y, 1, height));
            }
            panes.push((panes.len(), Rect::new(x, y, width, height)));
        }
    }
    (panes, rules)
}

/// Draws the rules, joined where they meet.
fn draw_rules(buf: &mut Buffer, rules: &[Rect]) {
    let on = |x: Option<u16>, y: Option<u16>| {
        let at = x.zip(y).map(Position::from);
        at.is_some_and(|at| rules.iter().any(|r| r.contains(at)))
    };
    for rule in rules {
        let upright = rule.width == 1;
        for at in rule.intersection(buf.area).positions() {
            let (x, y) = (Some(at.x), Some(at.y));
            let up = upright || on(x, at.y.checked_sub(1));
            let down = upright || on(x, at.y.checked_add(1));
            let left = !upright || on(at.x.checked_sub(1), y);
            let right = !upright || on(at.x.checked_add(1), y);
            let joined = match (up, down, left, right) {
                (true, true, false, false) => "│",
                (true, true, true, false) => "┤",
                (true, true, false, true) => "├",
                (true, true, true, true) => "┼",
                (true, false, ..) => "┴",
                (false, true, ..) => "┬",
                _ => "─",
            };
            buf[at].set_symbol(joined).set_style(theme::faint());
        }
    }
}

/// What the list and the title lines show about one pane.
#[derive(Debug, Clone)]
pub struct Info {
    pub number: usize,
    pub kind: Kind,
    pub project: String,
    /// Name the user gave the pane, if any.
    pub name: Option<String>,
    /// Window title the program set, if any.
    pub window_title: String,
    /// Where the program was started, with the home directory as `~`.
    pub cwd: String,
    pub focused: bool,
    pub exited: bool,
    /// Exit code, once the program is gone and has been reaped.
    pub exit_code: Option<u32>,
    /// The pane's process id, while the deck knows it.
    pub pid: Option<u32>,
    pub session: Option<Session>,
    /// The deck's context warning level for the session (0, 1 or 2; see `context::level`).
    pub ctx_level: u8,
    /// `PaneState::busy`.
    pub busy: Option<bool>,
    /// What it runs, when it is a command.
    pub command: Option<CommandLine>,
    /// The chords that restart it, resume its session and close it, those that are not switched off.
    pub ends: [Option<String>; 3],
    /// This client has marked it.
    pub marked: bool,
    /// What its program says it does (spec §3.4).
    pub reported: Option<Status>,
    /// Its program says that it failed.
    pub failed: bool,
    /// It has finished a piece of work that nobody has looked at.
    pub finished: bool,
}

impl Info {
    /// The pane's name, or its project when it has none.
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.project)
    }

    /// What stands before the name of one of the first nine: the digit that goes to it, with `Alt` or after the
    /// prefix, and which tells apart panes that read the same.
    pub fn digit(&self) -> String {
        let digit = match self.number {
            1..=9 => format!("{} ", self.number),
            _ => String::new(),
        };
        if self.marked { digit + "▪ " } else { digit }
    }

    /// What names it where a kind is named: its kind, or for a command the program or the custom agent.
    pub fn label(&self) -> String {
        match &self.command {
            Some(command) => command.label(),
            None => self.kind.label().into(),
        }
    }

    /// Whether a restart has no session to go on with.
    pub fn resumes_nothing(&self) -> bool {
        matches!(self.kind, Kind::Shell | Kind::Command)
    }

    /// The project, when a name stands in for it and says something else.
    pub fn project_aside(&self) -> Option<&str> {
        self.name
            .as_deref()
            .is_some_and(|n| n != self.project)
            .then_some(self.project.as_str())
    }

    pub fn status(&self) -> Option<&Status> {
        let known = self.session.as_ref().map(|s| &s.status);
        fmt::pane_status(self.reported.as_ref(), known, self.busy, self.exited)
    }

    pub fn needs_you(&self) -> bool {
        matches!(self.status(), Some(Status::NeedsYou { .. }))
    }

    /// Fraction of the context window in use, when known.
    pub fn context_fraction(&self) -> Option<f64> {
        crate::context::fraction(self.kind, self.session.as_ref()?)
    }

    /// `52%` in the colour of how full the context is, bold once the deck has warned about it.
    pub fn context(&self) -> Option<(String, Style)> {
        let used = self.context_fraction()?;
        let color = theme::fill(used);
        let warned = self.ctx_level.max(crate::context::level(0, used)) > 0;
        let style = if warned {
            theme::loud(theme::t().bad)
        } else {
            Style::new().fg(color)
        };
        Some((format!("{:.0}%", used * 100.0), style))
    }

    /// The mark of the state it is in, and its colour.
    pub fn mark(&self) -> (&'static str, Style) {
        match self.status() {
            // Before it is said to have exited: what it came to is what somebody is to find.
            _ if self.finished && self.failed => ("▲", theme::loud(theme::t().bad)),
            _ if self.finished => ("✓", theme::loud(theme::t().good)),
            _ if self.exited && self.exit_code.is_some_and(|code| code != 0) => ("×", Style::new().fg(theme::t().bad)),
            _ if self.exited => ("×", theme::muted()),
            Some(status) => theme::status_mark(status),
            None => ("•", theme::muted()),
        }
    }

    /// The state in a word or two, with times of day in `zone`.
    pub fn state(&self, now: DateTime<Utc>, zone: FixedOffset) -> String {
        match self.status() {
            _ if self.exited && !self.finished => match self.exit_code {
                Some(code) => format!("exited ({code})"),
                None => "exited".into(),
            },
            Some(Status::RateLimited { reset_at: Some(at), .. }) if *at > now => {
                format!("limited until {}", at.with_timezone(&zone).format("%H:%M"))
            }
            Some(status @ Status::Working { quiet_secs }) if status.is_quiet() => {
                format!("quiet for {}", fmt::age(*quiet_secs as i64))
            }
            _ if self.finished && !self.failed => "done".into(),
            _ if self.finished => "failed".into(),
            Some(Status::Idle) if self.failed => "failed".into(),
            Some(status) => status.label().into(),
            // A shell, or an agent that has written nothing to be read yet.
            None => "running".into(),
        }
    }
}

pub fn infos(deck: &Deck) -> Vec<Info> {
    let home = platform::home_dir(&platform::process_env);
    let states = deck.remote.panes.iter().map(|p| &p.state);
    states
        .enumerate()
        .map(|(i, p)| {
            let session = deck.remote.session(p.id);
            let report = deck.remote.report(p.id);
            Info {
                command: deck.remote.command(p.id).cloned(),
                ends: [Act::Restart, Act::Resume, Act::Close].map(|act| deck.keys.chords.label(act).map(String::from)),
                marked: deck.is_marked(p.id),
                reported: report.and_then(|r| r.status.clone()),
                failed: report.is_some_and(|r| r.failed),
                finished: report.is_some_and(|r| r.finished),
                number: i + 1,
                kind: p.kind,
                project: crate::model::project_name(&p.cwd),
                name: p.name.clone(),
                window_title: p.title.clone(),
                cwd: tilde(&p.cwd, home.as_deref()),
                focused: i == deck.focus,
                exited: p.exited,
                exit_code: p.exit_code,
                busy: p.busy,
                pid: p.pid,
                session: session.cloned(),
                ctx_level: session.map_or(0, |s| deck.remote.ctx_level(s)),
            }
        })
        .collect()
}

/// `path` with the home directory written as `~`.
pub(crate) fn tilde(path: &std::path::Path, home: Option<&std::path::Path>) -> String {
    match home.and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// Draws the deck at `now`, with times of day in the machine's local zone.
pub fn render(f: &mut Frame, deck: &mut Deck, now: DateTime<Utc>) {
    render_at(f, deck, now, Local::now().offset().fix());
}

/// Draws the deck at `now`, with times of day in `zone`, which is read once per frame.
pub fn render_at(f: &mut Frame, deck: &mut Deck, now: DateTime<Utc>, zone: FixedOffset) {
    let frames = layout(f.area(), deck);
    // The size each pane has here. Whether its program gets that size is for the daemon to say.
    let shown = frames.panes.iter().map(|(i, r)| {
        let inside = inside(*r);
        (deck.remote.panes[*i].state.id, inside.height, inside.width)
    });
    deck.shown = shown.collect();
    if let Some((first, _)) = frames.entries.first() {
        deck.list_first = *first;
    }
    // The first pane gets the size it will have here.
    let inside = inside(frames.panes.first().map_or(frames.body, |(_, r)| *r));
    deck.pane_size = (inside.height.max(2), inside.width.max(2));
    // What the dialog of the programs left running lists is what `y` ends: counted before it is drawn.
    if let Mode::Leftovers {
        left,
        listed,
        ending: Ending::Offered,
    } = &mut deck.mode
    {
        *listed = overlay::leftovers_listed(f.area(), left.len());
    }
    // And so are the commands of a layout, which `y` runs once all of them have been drawn.
    if let Mode::Confirm {
        commands,
        first,
        seen,
        read,
        ..
    } = &mut deck.mode
    {
        overlay::see_commands(f.area(), commands, first, seen, read);
    }
    // The footer of this frame asks about the clipboard: the next key can answer.
    if deck.lost.is_none() {
        deck.copy_question_shown();
    }
    // The question to close a pane is drawn by this frame: a `y` from now on answers it.
    if let Mode::Close { seen, .. } = &mut deck.mode {
        *seen = true;
    }
    let infos = infos(deck);

    draw_rules(f.buffer_mut(), &frames.rules);
    if frames.sidebar.is_some() {
        sidebar::render(f, &frames, &infos, deck, now, zone);
    }
    if deck.remote.panes.is_empty() {
        overlay::welcome(f, frames.body, deck);
    }
    let mut cursor = None;
    for (i, r) in &frames.panes {
        let place = pane::Place {
            tiled: frames.panes.len() > 1,
            beside_list: frames.sidebar.is_some(),
            panes: infos.len(),
            waiting: infos.iter().filter(|other| other.needs_you() && !other.focused).count(),
        };
        let cursor_of = match deck.mode {
            _ if *i != deck.focus => pane::CursorOf::None,
            Mode::Normal | Mode::Prefix => pane::CursorOf::Program,
            Mode::Copy { .. } => pane::CursorOf::Keys,
            _ => pane::CursorOf::None,
        };
        let pane = &deck.remote.panes[*i];
        if let Some(c) = pane::render(f, *r, pane, &infos[*i], place, cursor_of, now, zone) {
            cursor = Some(c);
        }
    }
    footer(f, frames.footer, deck);
    // The footer stays bright under a dialog: it lists the dialog's keys.
    overlay::render(f, f.area(), frames.footer, deck, &infos, now);
    if let Some(c) = cursor {
        f.set_cursor_position(c);
    }
}

/// How long what [`render`] drew at `now` stays as it is when nothing new comes. Nothing moves by itself, and
/// the times are in minutes: only the inspector counts seconds.
pub fn steady_for(deck: &Deck, now: DateTime<Utc>) -> Duration {
    let every: i64 = if deck.mode == Mode::Inspect { 1_000 } else { 60_000 };
    let next = Duration::from_millis((every - now.timestamp_millis().rem_euclid(every)) as u64);
    deck.flash_left().map_or(next, |left| next.min(left))
}

/// A footer hint: (key, what it does, priority). The lowest priority goes first when the row
/// is too narrow.
type Hint<'a> = (Cow<'a, str>, &'static str, u8);

/// A hint whose key is always the same: those of the dialogs, which the configuration does not change.
type Fixed = (&'static str, &'static str, u8);

fn fixed(row: &[Fixed]) -> Vec<Hint<'static>> {
    row.iter()
        .map(|&(key, what, priority)| (key.into(), what, priority))
        .collect()
}

/// The keys after the prefix that the footer names, in its order.
const PREFIX_ROW: &[(Act, &str, u8)] = &[
    (Act::New, "new", 9),
    (Act::Pane(1), "go", 7),
    (Act::Waiting, "waiting", 8),
    (Act::Next, "next", 5),
    (Act::Grid, "grid", 6),
    (Act::Zoom, "zoom", 4),
    (Act::Sidebar, "sidebar", 3),
    (Act::Layout, "layout", 3),
    (Act::Mark, "mark", 2),
    (Act::Marked, "marked", 2),
    (Act::Scroll, "scroll", 4),
    (Act::Search, "search", 4),
    (Act::Copy, "copy", 4),
    (Act::Close, "close", 5),
    (Act::Restart, "restart", 3),
    (Act::Rename, "rename", 2),
    (Act::Costs, "costs", 3),
    (Act::Save, "save", 2),
    (Act::Log, "log", 4),
    (Act::Inspect, "inspect", 2),
    (Act::Help, "help", 9),
    (Act::Detach, "detach", 7),
];
/// The chords, which need no prefix. A click on one does it. `Next` stands for the previous one as well.
const CHORD_ROW: &[(Act, &str, u8)] = &[
    (Act::New, "new", 8),
    (Act::Next, "switch", 6),
    (Act::Close, "close", 5),
    (Act::Grid, "grid", 4),
    (Act::Help, "help", 9),
    (Act::Detach, "quit", 7),
];
/// The same while the focused pane's program has ended: what can be done with it comes first.
const EXITED_ROW: &[(Act, &str, u8)] = &[
    (Act::Restart, "restart", 9),
    (Act::Resume, "resume", 8),
    (Act::Close, "close", 8),
    (Act::New, "new", 6),
    (Act::Next, "switch", 5),
    (Act::Help, "help", 7),
    (Act::Detach, "quit", 4),
];

/// The hints of the chords of `row`, with the keys they have; one that is switched off is left out.
fn chord_hints<'a>(keys: &'a Keymap, row: &[(Act, &'static str, u8)]) -> Vec<Hint<'a>> {
    let hint = |&(act, what, priority): &(Act, &'static str, u8)| {
        let key = match act {
            Act::Next => Cow::Owned(keys.switch_label()?),
            _ => Cow::Borrowed(keys.chords.label(act)?),
        };
        Some((key, what, priority))
    };
    row.iter().filter_map(hint).collect()
}

/// The hints of the keys after the prefix.
fn prefix_hints(keys: &Keymap) -> Vec<Hint<'_>> {
    let hint = |&(act, what, priority): &(Act, &'static str, u8)| {
        let key = match act {
            Act::Pane(_) => Cow::Owned(keys.places_label()?),
            _ => Cow::Borrowed(keys.commands.label(act)?),
        };
        Some((key, what, priority))
    };
    PREFIX_ROW.iter().filter_map(hint).collect()
}

const HINTS_SCROLL: &[Fixed] = &[
    ("↑↓", "line", 9),
    ("PgUp PgDn", "page", 7),
    ("g", "top", 5),
    ("G", "bottom", 5),
    ("/", "search", 8),
    ("v", "copy", 7),
    ("Esc", "back", 9),
];
const HINTS_COPY: &[Fixed] = &[
    ("v", "select", 9),
    ("V", "lines", 6),
    ("y", "copy", 9),
    ("w b", "word", 3),
    ("/", "search", 5),
    ("Esc", "back", 9),
];
const HINTS_SEARCH: &[Fixed] = &[("⏎", "find", 9), ("^U", "clear", 5), ("Esc", "cancel", 9)];
const HINTS_FOUND: &[Fixed] = &[
    ("n", "older", 9),
    ("N", "newer", 8),
    ("/", "search", 7),
    ("Esc", "back", 9),
];

const HINTS_NEW_KIND: &[Fixed] = &[("c g x a o s r", "start", 9), ("Esc", "cancel", 9)];
const HINTS_CONFIRM: &[Fixed] = &[("↑↓", "read", 8), ("y", "run them", 9), ("Esc", "do not", 9)];
const HINTS_NEW_DIR: &[Fixed] = &[
    ("⏎", "open", 9),
    ("tab", "complete", 8),
    ("↑↓", "recent", 7),
    ("^W", "drop a folder", 5),
    ("Esc", "cancel", 9),
];
const HINTS_TYPE_NAME: &[Fixed] = &[("⏎", "save", 9), ("^U", "clear", 5), ("Esc", "cancel", 9)];
const HINTS_TYPE_COMMAND: &[Fixed] = &[("⏎", "go on", 9), ("^U", "clear", 5), ("Esc", "cancel", 9)];
const HINTS_LOG: &[Fixed] = &[("↑↓", "move", 9), ("⏎", "go to pane", 8), ("Esc", "close", 9)];
/// The same without a daemon.
const HINTS_LOST: &[Fixed] = &[("r", "reconnect", 9), ("q", "quit", 9)];
const HINTS_ANY_KEY: &[Fixed] = &[("any key", "closes", 9)];
const HINTS_CLOSE: &[Fixed] = &[("y", "close it", 9), ("Esc", "keep it", 9)];
const HINTS_LEFTOVERS: &[Fixed] = &[("y", "end them", 9), ("Esc", "leave them", 9)];

/// While a dialog is open it takes every key, so the footer names the dialog and lists its
/// own keys, without the prefix. None outside a dialog.
fn dialog_footer(mode: &Mode) -> Option<(&'static str, &'static [Fixed])> {
    Some(match mode {
        Mode::Normal | Mode::Prefix | Mode::Scroll | Mode::Search { .. } | Mode::Found { .. } | Mode::Copy { .. } => {
            return None;
        }
        Mode::NewKind => ("New agent", HINTS_NEW_KIND),
        Mode::NewDir { .. } => ("New agent", HINTS_NEW_DIR),
        Mode::Rename { .. } => ("Rename", HINTS_TYPE_NAME),
        Mode::NewCommand { .. } => ("New command", HINTS_TYPE_COMMAND),
        Mode::Confirm { .. } => ("Layout", HINTS_CONFIRM),
        Mode::SaveLayout { .. } => ("Save", HINTS_TYPE_NAME),
        Mode::Log { .. } => ("Alerts", HINTS_LOG),
        Mode::Costs => ("Costs", HINTS_ANY_KEY),
        Mode::Inspect => ("Inspect", HINTS_ANY_KEY),
        Mode::Help => ("Help", HINTS_ANY_KEY),
        Mode::Close { .. } => ("Close", HINTS_CLOSE),
        Mode::Leftovers {
            ending: Ending::Offered,
            ..
        } => ("Left running", HINTS_LEFTOVERS),
        Mode::Leftovers { .. } => ("Left running", HINTS_ANY_KEY),
    })
}

/// The footer of `width` cells while a dialog is open: its name, and the keys of it that fit.
fn dialog_row(mode: &Mode, width: usize) -> Option<(Label, Vec<Hint<'static>>)> {
    let (title, hints) = dialog_footer(mode)?;
    let label = (title, theme::loud(theme::t().accent));
    let room = width.saturating_sub(INDENT + label_width(Some(label)));
    Some((label, fit_hints(fixed(hints), room)))
}

/// Blank cells between two hints.
const APART: usize = 3;

/// Cells a hint takes: the key, a space, what it does, and the blank before the next.
fn hint_width(h: &Hint) -> usize {
    cells(&h.0) + 1 + cells(h.1) + APART
}

/// The hints that fit in `width` cells: the lowest priority (the rightmost of them first)
/// goes until the rest fit. The order stays the original one.
fn fit_hints(h: Vec<Hint<'_>>, width: usize) -> Vec<Hint<'_>> {
    let mut keep = vec![true; h.len()];
    loop {
        let total: usize = h
            .iter()
            .zip(&keep)
            .filter(|(_, k)| **k)
            .map(|(h, _)| hint_width(h))
            .sum();
        if total <= width {
            break;
        }
        let drop = h
            .iter()
            .enumerate()
            .filter(|(i, _)| keep[*i])
            .min_by_key(|(i, h)| (h.2, std::cmp::Reverse(*i)))
            .map(|(i, _)| i);
        match drop {
            Some(i) => keep[i] = false,
            None => break,
        }
    }
    h.into_iter().zip(keep).filter(|(_, k)| *k).map(|(h, _)| h).collect()
}

fn hint_spans(h: &[Hint]) -> Vec<Span<'static>> {
    h.iter()
        .flat_map(|(k, what, _)| {
            [
                Span::raw(k.to_string()),
                Span::styled(format!(" {what}"), theme::muted()),
                Span::raw(" ".repeat(APART)),
            ]
        })
        .collect()
}

/// The column where the text of the footer starts.
const INDENT: usize = 1;

/// How many characters of what a program wants on the clipboard the question shows.
const PREVIEW: usize = 40;

fn footer(f: &mut Frame, area: Rect, deck: &Deck) {
    let t = theme::t();
    let width = usize::from(area.width).saturating_sub(INDENT);
    let mut spans = vec![Span::raw(" ".repeat(INDENT))];
    if let Some(why) = &deck.lost {
        let gone = "The daemon is gone";
        let keys = hint_spans(&fixed(HINTS_LOST));
        let why = clip(why, width.saturating_sub(cells(gone) + spans_width(&keys) + APART));
        spans.extend([Span::styled(gone, theme::loud(t.bad)), Span::raw(" ".repeat(APART))]);
        spans.extend(keys);
        spans.push(Span::styled(why, theme::muted()));
    } else if let Some(question) = copy_question(deck) {
        spans.push(Span::styled(question, theme::loud(t.warn)));
        spans.push(Span::raw(" ".repeat(APART)));
        spans.extend(hint_spans(&fixed(&[COPY])));
        // After the key, which a narrow terminal then still has.
        if let Some((_, text)) = deck.copy_question() {
            let text = crate::reported::shown(text, PREVIEW);
            spans.push(Span::styled(format!("“{text}”"), theme::muted()));
        }
    } else if let Some((text, chip)) = alert_bar(deck, area.width.into()) {
        spans = vec![Span::styled(text, theme::loud(t.warn))];
        if chip.is_some() {
            spans.extend(jump(deck).map(|jump| hint_spans(&[jump])).unwrap_or_default());
        }
    } else if let Some(row) = search_row(&deck.mode, width) {
        spans.extend(row);
    } else if let Some((label, hints)) = dialog_row(&deck.mode, area.width.into()) {
        spans.extend(label_spans(Some(label)));
        spans.extend(hint_spans(&hints));
    } else {
        let (label, hints) = chord_row(deck, area.width.into()).unwrap_or_else(|| {
            let (label, hints) = match deck.mode {
                Mode::Prefix => (("Prefix", theme::loud(t.accent)), prefix_hints(&deck.keys)),
                _ => (("Scroll", theme::loud(t.accent)), fixed(HINTS_SCROLL)),
            };
            let room = width.saturating_sub(label_width(Some(label)));
            (Some(label), fit_hints(hints, room))
        });
        spans.extend(label_spans(label));
        spans.extend(hint_spans(&hints));
        if let Some((at, text)) = alert_count(deck, area.width.into()) {
            spans.push(Span::raw(" ".repeat(at.saturating_sub(spans_width(&spans)))));
            spans.push(Span::styled(text, Style::new().fg(t.warn)));
        }
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The footer of `width` cells of a search and of copy mode: what is being typed, or which match the view is
/// at, and the keys.
fn search_row(mode: &Mode, width: usize) -> Option<Vec<Span<'static>>> {
    let (label, text, hints) = match mode {
        Mode::Search { input, .. } => ("Search".to_string(), format!("{input}▏"), HINTS_SEARCH),
        Mode::Found { pattern, found, .. } => {
            let label = match found {
                None => "Searching".to_string(),
                Some((_, 0)) => "No match".to_string(),
                Some((at, of)) => format!("Found {at}/{of}"),
            };
            (label, pattern.clone(), HINTS_FOUND)
        }
        Mode::Copy { selecting, found, .. } => {
            let label = match selecting {
                None => "Copy",
                Some(false) => "Select",
                Some(true) => "Lines",
            };
            let text = match found {
                None => String::new(),
                Some((_, 0)) => "no match".to_string(),
                Some((at, of)) => format!("match {at}/{of}"),
            };
            (label.to_string(), text, HINTS_COPY)
        }
        _ => return None,
    };
    let room = width.saturating_sub(cells(&label) + 2 * APART);
    let keys = fit_hints(fixed(hints), room.saturating_sub(cells(&text).min(room / 2)));
    let room = room.saturating_sub(keys.iter().map(hint_width).sum());
    // Of a text that is too long the end is kept: that is where it is typed.
    let cut = cells(&text) > room;
    let mut tail = text;
    while cells(&tail) > room.saturating_sub(usize::from(cut)) {
        tail.remove(0);
    }
    let text = if cut { format!("…{tail}") } else { tail };
    let mut spans = vec![
        Span::styled(label, theme::loud(theme::t().accent)),
        Span::raw(" ".repeat(APART)),
    ];
    if !text.is_empty() {
        spans.extend([Span::raw(text), Span::raw(" ".repeat(APART))]);
    }
    spans.extend(hint_spans(&keys));
    Some(spans)
}

/// How many alerts nobody has looked at, at the right end of a footer of `width` cells, and the column where that
/// starts. Only beside the chords: a click on it opens the log.
fn alert_count(deck: &Deck, width: usize) -> Option<(usize, String)> {
    let asked = deck.copy_question().is_some();
    let free = !asked && deck.lost.is_none() && deck.mode == Mode::Normal && deck.current_flash().is_none();
    if !free || deck.unread == 0 {
        return None;
    }
    let text = match deck.unread {
        1 => "1 alert".to_string(),
        n => format!("{n} alerts"),
    };
    let at = width.checked_sub(cells(&text) + INDENT)?;
    Some((at, text))
}

/// Whether column `x` of a footer `width` cells wide shows how many alerts there are.
pub fn is_alert_count(deck: &Deck, width: u16, x: u16) -> bool {
    let count = alert_count(deck, width.into());
    count.is_some_and(|(at, text)| (at..at + cells(&text)).contains(&usize::from(x)))
}

/// What the alert bar offers, unless its chord is switched off.
fn jump(deck: &Deck) -> Option<Hint<'_>> {
    Some((deck.keys.chords.label(Act::Waiting)?.into(), "jump", 9))
}

/// What answers a program's wish to set the clipboard.
const COPY: Fixed = ("Alt+Y", "copy", 9);

/// The question about the clipboard, as it stands before its hint.
fn copy_question(deck: &Deck) -> Option<String> {
    let (number, text) = deck.copy_question()?;
    let bytes = text.len();
    let bytes_word = if bytes == 1 { "byte" } else { "bytes" };
    Some(format!(
        "pane {number} wants to set the clipboard ({bytes} {bytes_word})"
    ))
}

/// The alert that has the footer of `width` cells, as it is written there, and the column where the hint to
/// jump starts: there is one while some pane waits and the chord is taken, which a dialog does not do. None
/// while no alert has the row: the keys of the prefix and scroll modes and of a search win over it.
fn alert_bar(deck: &Deck, width: usize) -> Option<(String, Option<usize>)> {
    let keys_first = matches!(
        deck.mode,
        Mode::Prefix | Mode::Scroll | Mode::Search { .. } | Mode::Found { .. } | Mode::Copy { .. }
    );
    if deck.lost.is_some() || keys_first {
        return None;
    }
    let text = deck.current_flash()?;
    let waits = deck.mode == Mode::Normal && !deck.remote.waiting().is_empty();
    let jump = jump(deck).filter(|_| waits);
    let jumps = jump.is_some();
    let hint = jump.map_or(0, |jump| hint_width(&jump));
    let blank = " ".repeat(APART);
    let text = format!(" {}{blank}", clip(text, width.saturating_sub(hint + INDENT + APART)));
    let chip = jumps.then(|| cells(&text));
    Some((text, chip))
}

/// What the footer says first about the mode, and in which colour.
type Label = (&'static str, Style);

/// Cells `label` and the blank after it take.
fn label_width(label: Option<Label>) -> usize {
    label.map_or(0, |(text, _)| cells(text) + APART)
}

fn label_spans(label: Option<Label>) -> Vec<Span<'static>> {
    let spans = label.map(|(text, style)| vec![Span::styled(text, style), Span::raw(" ".repeat(APART))]);
    spans.unwrap_or_default()
}

/// What can be done with a program that has ended: a shell or a command has no session to resume.
fn exited_row(resumes_nothing: bool) -> &'static [(Act, &'static str, u8)] {
    if resumes_nothing {
        const WITHOUT: [(Act, &str, u8); 6] = [
            EXITED_ROW[0],
            EXITED_ROW[2],
            EXITED_ROW[3],
            EXITED_ROW[4],
            EXITED_ROW[5],
            EXITED_ROW[6],
        ];
        &WITHOUT
    } else {
        EXITED_ROW
    }
}

/// The footer while no command, dialog, alert or lost daemon has the row: the label of what is special about
/// the focused pane, and the chords, as many as fit in `width` cells.
fn chord_row(deck: &Deck, width: usize) -> Option<(Option<Label>, Vec<Hint<'_>>)> {
    if deck.lost.is_some() || deck.mode != Mode::Normal || deck.current_flash().is_some() {
        return None;
    }
    let t = theme::t();
    let (label, row) = if deck.zoom && deck.grid {
        (Some(("Zoomed", theme::loud(t.accent))), CHORD_ROW)
    } else if let Some(pane) = deck.focused_pane().filter(|p| p.exited) {
        (
            Some(("Exited", theme::loud(t.bad))),
            exited_row(matches!(pane.kind, Kind::Shell | Kind::Command)),
        )
    } else if deck.filtering() {
        (Some(("Marked", theme::loud(t.accent))), CHORD_ROW)
    } else {
        (None, CHORD_ROW)
    };
    let hints = chord_hints(&deck.keys, row);
    let count = alert_count(deck, width).map_or(0, |(_, text)| cells(&text) + INDENT);
    let room = width.saturating_sub(INDENT + label_width(label) + count);
    Some((label, fit_hints(hints, room)))
}

/// The key that a left click at column `x` of a footer `width` cells wide stands for: a chord, or the `Esc` that
/// takes away the dialog asking for a kind.
pub fn footer_key(deck: &Deck, width: u16, x: u16) -> Option<KeyEvent> {
    let x = usize::from(x);
    if deck.lost.is_none()
        && let Some(question) = copy_question(deck)
    {
        let at = INDENT + cells(&question) + APART;
        let on_chip = (at..at + hint_width(&fixed(&[COPY])[0]) - APART).contains(&x);
        return on_chip.then(|| KeyEvent::new(KeyCode::Char('y'), KeyModifiers::ALT));
    }
    if let Some((_, chip)) = alert_bar(deck, width.into()) {
        let jump = jump(deck)?;
        let on_chip = chip.is_some_and(|at| (at..at + hint_width(&jump) - APART).contains(&x));
        return on_chip.then(|| clicked(&deck.keys, &jump.0, 0)).flatten();
    }
    if deck.mode == Mode::NewKind && deck.lost.is_none() {
        let (label, hints) = dialog_row(&deck.mode, width.into())?;
        let (hint, _) = hint_at(&hints, INDENT + label_width(Some(label)), x)?;
        return (hint.0 == "Esc").then(|| KeyCode::Esc.into());
    }
    let (label, hints) = chord_row(deck, width.into())?;
    let (hint, column) = hint_at(&hints, INDENT + label_width(label), x)?;
    clicked(&deck.keys, &hint.0, column)
}

/// The hint that column `x` shows, of `hints` written from column `at` on, and how far into it that is.
fn hint_at<'h, 'a>(hints: &'h [Hint<'a>], mut at: usize, x: usize) -> Option<(&'h Hint<'a>, usize)> {
    for hint in hints {
        // Without the blank before the next.
        if (at..at + hint_width(hint) - APART).contains(&x) {
            return Some((hint, x - at));
        }
        at += hint_width(hint);
    }
    None
}

/// The chord that `chip` names, clicked `column` cells into it. The previous and the next pane share a hint: a
/// click on the first of its keys goes back, anywhere else on it goes on.
fn clicked(keys: &Keymap, chip: &str, column: usize) -> Option<KeyEvent> {
    let act = if keys.switch_label().as_deref() == Some(chip) {
        let back = match keys.chords.label(Act::Previous) {
            // `Alt+↑↓` has one arrow of each.
            Some(_) if chip == "Alt+↑↓" => column == cells("Alt+"),
            Some(previous) => column < cells(previous),
            None => false,
        };
        let next = keys.chords.label(Act::Next).is_some();
        if back || !next { Act::Previous } else { Act::Next }
    } else {
        keys.chords.shown_as(chip)?
    };
    keys.chords.key(act).map(Key::event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Incoming;
    use crate::limits::{AgentLimits, LimitAgent, Shown, Source};
    use crate::model::Agent;
    use crate::proto::{DaemonMsg, PaneMeta, WireKind};
    use clap::ValueEnum;

    #[test]
    fn tiles_and_the_rules_between_them_cover_the_area_without_overlap() {
        let area = Rect::new(3, 1, 100, 40);
        for (n, preset) in (1..=9).flat_map(|n| Preset::value_variants().iter().map(move |&p| (n, p))) {
            let (panes, rules) = arrange(area, n, preset);
            assert_eq!(panes.len(), n);
            let all: Vec<Rect> = panes.iter().map(|(_, r)| *r).chain(rules).collect();
            let covered: u32 = all.iter().map(|r| r.area()).sum();
            assert_eq!(covered, 100 * 40, "n={n}");
            for (i, a) in all.iter().enumerate() {
                assert_eq!(a.intersection(area), *a, "n={n}");
                for b in &all[i + 1..] {
                    assert!(!a.intersects(*b), "n={n}: {a:?} overlaps {b:?}");
                }
            }
        }
        // However small it is.
        for (w, h) in [(0, 0), (1, 1), (3, 2)] {
            for &preset in Preset::value_variants() {
                arrange(Rect::new(0, 0, w, h), 9, preset);
            }
        }
    }

    #[test]
    fn a_pane_that_prints_counts_as_working_although_its_files_say_idle() {
        let idle = crate::model::Session::new(Agent::Codex, "s", "/p".as_ref(), Utc::now(), Status::Idle);
        let info = |session: Option<&Session>, busy: Option<bool>| Info {
            number: 1,
            kind: Kind::Codex,
            name: None,
            project: "p".into(),
            window_title: String::new(),
            cwd: "/p".into(),
            focused: false,
            exited: false,
            exit_code: None,
            pid: None,
            session: session.cloned(),
            ctx_level: 0,
            busy,
            command: None,
            ends: [None, None, None],
            marked: false,
            reported: None,
            failed: false,
            finished: false,
        };
        let working = Status::Working { quiet_secs: 0 };
        assert_eq!(info(Some(&idle), Some(true)).status(), Some(&working));
        assert_eq!(info(Some(&idle), Some(false)).status(), Some(&Status::Idle));
        let limited = Session {
            status: Status::RateLimited {
                kind: "5-hour".into(),
                reset_at: None,
            },
            ..idle.clone()
        };
        assert_eq!(info(Some(&limited), Some(true)).status(), Some(&limited.status));
        assert_eq!(info(None, Some(true)).status(), Some(&working));
        for kind in [Kind::Codex, Kind::Gemini, Kind::Agy, Kind::Opencode] {
            assert!(kind.working_while_printing(), "{kind:?}");
        }
        assert!(!Kind::Claude.working_while_printing() && !Kind::Shell.working_while_printing());
    }

    #[test]
    fn what_the_program_says_of_itself_is_what_the_pane_shows() {
        let info = |reported: Status, failed| Info {
            number: 1,
            kind: Kind::Shell,
            name: None,
            project: "p".into(),
            window_title: String::new(),
            cwd: "/p".into(),
            focused: false,
            exited: false,
            exit_code: None,
            pid: None,
            session: None,
            ctx_level: 0,
            busy: None,
            command: None,
            ends: [None, None, None],
            marked: false,
            reported: Some(reported),
            failed,
            finished: false,
        };
        let zone = FixedOffset::east_opt(0).unwrap();
        let asks = Status::NeedsYou {
            what: "input".into(),
            since: Utc::now(),
        };
        assert!(info(asks, false).needs_you());
        assert_eq!(info(Status::Idle, false).state(Utc::now(), zone), "idle");
        assert_eq!(info(Status::Idle, true).state(Utc::now(), zone), "failed");
    }

    #[test]
    fn a_pane_that_finished_unseen_is_marked_like_no_other() {
        let info = |finished, failed| Info {
            number: 1,
            kind: Kind::Claude,
            name: None,
            project: "p".into(),
            window_title: String::new(),
            cwd: "/p".into(),
            focused: false,
            exited: false,
            exit_code: None,
            pid: None,
            session: None,
            ctx_level: 0,
            busy: None,
            command: None,
            ends: [None, None, None],
            marked: false,
            reported: Some(Status::Idle),
            failed,
            finished,
        };
        let zone = FixedOffset::east_opt(0).unwrap();
        for (info, mark, state) in [
            (info(false, false), "○", "idle"),
            (info(true, false), "✓", "done"),
            (info(true, true), "▲", "failed"),
        ] {
            assert_eq!((info.mark().0, info.state(Utc::now(), zone).as_str()), (mark, state));
        }
        // And of one that ended as it finished, before it is said to have exited.
        for (failed, mark, state) in [(false, "✓", "done"), (true, "▲", "failed")] {
            let info = Info {
                exited: true,
                exit_code: Some(1),
                reported: None,
                ..info(true, failed)
            };
            assert_eq!((info.mark().0, info.state(Utc::now(), zone).as_str()), (mark, state));
        }
    }

    #[test]
    fn four_panes_make_a_two_by_two() {
        let (panes, rules) = arrange(Rect::new(0, 0, 81, 21), 4, Preset::Grid);
        assert_eq!(panes[0].1, Rect::new(0, 0, 40, 10));
        assert_eq!(panes[3].1, Rect::new(41, 11, 40, 10));
        assert_eq!(rules.len(), 3, "one across, and one between each two");
    }

    #[test]
    fn rules_are_joined_where_they_meet() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 7, 5));
        // A list on the left, two tiles above one, and the footer.
        let rules = [
            Rect::new(0, 4, 7, 1),
            Rect::new(2, 0, 1, 4),
            Rect::new(3, 2, 4, 1),
            Rect::new(4, 0, 1, 2),
        ];
        draw_rules(&mut buf, &rules);
        let rows: Vec<String> = (0..5).map(|y| (0..7).map(|x| buf[(x, y)].symbol()).collect()).collect();
        assert_eq!(rows, ["  │ │  ", "  │ │  ", "  ├─┴──", "  │    ", "──┴────"]);
    }

    fn list_of(height: u16, n: usize, focus: usize) -> (Vec<(usize, Rect)>, Option<Rect>) {
        entries(Rect::new(0, 2, 31, height), n, focus, 0, 0)
    }

    #[test]
    fn entries_get_closer_before_any_is_left_out() {
        let shape = |height, n| {
            let (entries, more) = list_of(height, n, 0);
            assert_eq!((entries.len(), more), (n, None), "{n} in {height}");
            (entries[0].1.height, entries[1].1.y - entries[0].1.y)
        };
        assert_eq!(shape(11, 4), (2, 3), "with a blank row between");
        assert_eq!(shape(10, 4), (2, 2), "without");
        assert_eq!(shape(8, 4), (2, 2));
        assert_eq!(shape(7, 4), (1, 1), "a row each");
        assert_eq!(shape(4, 4), (1, 1));
    }

    #[test]
    fn the_limits_do_not_go_and_come_back_as_agents_are_added() {
        let five_hour = Shown {
            used_pct: 62.0,
            resets_at: None,
            source: Source::StatusLine,
            observed_at: Utc::now(),
        };
        let claude = AgentLimits {
            agent: LimitAgent::Claude,
            five_hour: Some(five_hour),
            weekly: None,
            quota: None,
            daily: None,
        };
        for height in [24, 30] {
            let shown = |n| {
                let mut deck = Deck::new(crate::app::Prefix(']'), "/".into());
                deck.take(Incoming::Msg(DaemonMsg::Panes((1..=n).map(meta).collect())));
                deck.remote.limits.agents = vec![claude];
                let frames = layout(Rect::new(0, 0, 100, height), &deck);
                // A blank row and one for the limits.
                frames.dock.is_some_and(|dock| dock.height >= 2)
            };
            let shown: Vec<bool> = (1..30).map(shown).collect();
            let gone = shown.iter().position(|shown| !shown).expect("too many at last");
            assert!(gone >= 9, "{height}: {shown:?}");
            assert!(shown[gone..].iter().all(|shown| !shown), "{height}: {shown:?}");
        }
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
    fn a_list_that_is_too_long_follows_the_focus() {
        let seen = |focus| {
            let (entries, more) = list_of(4, 9, focus);
            assert_eq!(more, Some(Rect::new(0, 5, 31, 1)), "the last row counts the others");
            assert!(entries.iter().all(|(_, r)| r.bottom() <= 5));
            entries.iter().map(|(i, _)| *i).collect::<Vec<_>>()
        };
        assert_eq!(seen(0), [0, 1, 2]);
        assert_eq!(seen(2), [0, 1, 2]);
        assert_eq!(seen(3), [1, 2, 3]);
        assert_eq!(seen(8), [6, 7, 8]);
        assert_eq!(list_of(0, 9, 3), (vec![], None));
        assert_eq!(list_of(1, 9, 3).0, [], "only how many there are");
    }

    #[test]
    fn a_list_that_is_too_long_moves_only_for_a_focus_outside_it() {
        let seen = |first, focus| {
            let (entries, _) = entries(Rect::new(0, 2, 31, 4), 9, focus, first, 0);
            entries.iter().map(|(i, _)| *i).collect::<Vec<_>>()
        };
        assert_eq!(seen(4, 4), [4, 5, 6]);
        assert_eq!(seen(4, 6), [4, 5, 6]);
        assert_eq!(seen(4, 7), [5, 6, 7]);
        assert_eq!(seen(4, 2), [2, 3, 4]);
        // Panes that were closed leave no hole at its end.
        assert_eq!(seen(8, 8), [6, 7, 8]);
    }

    #[test]
    fn a_deck_at_rest_is_drawn_again_only_for_its_minutes() {
        let mut deck = Deck::new(crate::app::Prefix(']'), "/".into());
        let late = DateTime::from_timestamp_millis(1_000_019_750).unwrap();
        assert_eq!(steady_for(&deck, late).as_millis(), 250, "until the next minute");
        let early = DateTime::from_timestamp_millis(999_960_100).unwrap();
        assert_eq!(steady_for(&deck, early).as_millis(), 59_900);
        deck.mode = Mode::Inspect;
        assert_eq!(steady_for(&deck, early).as_millis(), 900, "it counts seconds");
        deck.mode = Mode::Normal;
        deck.flash("hello");
        assert!(
            steady_for(&deck, early) <= Duration::from_secs(8),
            "until the alert goes"
        );
    }

    #[test]
    fn home_is_shown_as_a_tilde() {
        let home = std::path::Path::new("/home/a");
        assert_eq!(tilde(std::path::Path::new("/home/a/web"), Some(home)), "~/web");
        assert_eq!(tilde(home, Some(home)), "~");
        assert_eq!(tilde(std::path::Path::new("/tmp"), Some(home)), "/tmp");
    }

    #[test]
    fn hints_fit_by_priority_and_keep_their_order() {
        let keys = Keymap::default();
        let row = prefix_hints(&keys);
        let fit = fit_hints(row.clone(), 80);
        assert!(fit.iter().map(|h| hint_width(h)).sum::<usize>() <= 80);
        assert!(fit.iter().any(|h| h.0 == "n") && fit.iter().any(|h| h.0 == "?"));
        assert!(fit.len() < row.len());
        assert_eq!(fit_hints(row.clone(), 240), row);
        let order: Vec<_> = row.iter().filter(|h| fit.contains(h)).cloned().collect();
        assert_eq!(order, fit, "the order is the original one");
    }

    fn footer_text(deck: &Deck, w: u16) -> String {
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, 1)).unwrap();
        t.draw(|f| footer(f, f.area(), deck)).unwrap();
        let buf = t.backend().buffer();
        (0..w).map(|x| buf[(x, 0)].symbol()).collect()
    }

    #[test]
    fn the_footer_lists_the_chords_and_the_least_needed_go_first() {
        let deck = Deck::new(crate::app::Prefix(']'), "/tmp".into());
        let wide = footer_text(&deck, 120);
        let words: Vec<_> = wide.split_whitespace().collect();
        assert_eq!(
            words.join(" "),
            "Alt+N new Alt+↑↓ switch Alt+W close Alt+Z grid Alt+H help Alt+Q quit"
        );
        let narrow = footer_text(&deck, 40);
        assert!(
            narrow.contains("Alt+N") && narrow.contains("Alt+H") && narrow.contains("Alt+Q"),
            "{narrow}"
        );
        assert!(!narrow.contains("grid") && !narrow.contains("close"), "{narrow}");
    }

    /// Where `needle` is drawn in the footer of `deck`.
    fn column(deck: &Deck, needle: &str) -> u16 {
        let text = footer_text(deck, 120);
        let at = text.find(needle).unwrap_or_else(|| panic!("`{needle}` not in {text}"));
        text[..at].chars().count() as u16
    }

    #[test]
    fn a_column_of_a_footer_hint_stands_for_its_chord() {
        let mut deck = Deck::new(crate::app::Prefix(']'), "/tmp".into());
        let key = |deck: &Deck, x| footer_key(deck, 120, x).map(|k| (k.code, k.modifiers));
        let alt = |c| Some((KeyCode::Char(c), KeyModifiers::ALT));
        for (needle, c) in [
            ("new", 'n'),
            ("Alt+W", 'w'),
            ("grid", 'z'),
            ("help", 'h'),
            ("Alt+Q", 'q'),
        ] {
            assert_eq!(key(&deck, column(&deck, needle)), alt(c), "{needle}");
        }
        let arrows = column(&deck, "↑↓");
        assert_eq!(key(&deck, arrows), Some((KeyCode::Up, KeyModifiers::ALT)));
        assert_eq!(key(&deck, arrows + 1), Some((KeyCode::Down, KeyModifiers::ALT)));
        assert_eq!(
            key(&deck, column(&deck, "switch")),
            Some((KeyCode::Down, KeyModifiers::ALT))
        );
        assert_eq!(key(&deck, column(&deck, "Alt+↑") - 2), None, "between two hints");
        assert_eq!(key(&deck, 119), None);
        deck.mode = Mode::Help;
        assert_eq!(key(&deck, 2), None, "a dialog's footer");
    }

    #[test]
    fn unread_alerts_are_counted_at_the_end_of_the_chords() {
        let mut deck = Deck::new(crate::app::Prefix(']'), "/tmp".into());
        assert!(!footer_text(&deck, 80).contains("alert"));
        deck.unread = 2;
        assert!(footer_text(&deck, 80).ends_with("quit     2 alerts "));
        let on: Vec<u16> = (0..80).filter(|&x| is_alert_count(&deck, 80, x)).collect();
        assert_eq!(on, (71..79).collect::<Vec<_>>());
        for width in 0..80 {
            // The chords make room for it.
            assert!(
                footer_text(&deck, width).ends_with("2 alerts ") || width < 10,
                "{width}"
            );
        }
        deck.mode = Mode::Help;
        assert!(!footer_text(&deck, 80).contains("alert") && !is_alert_count(&deck, 80, 72));
    }

    #[test]
    fn a_dialog_puts_its_own_keys_in_the_footer() {
        let mut deck = Deck::new(crate::app::Prefix(']'), "/tmp".into());
        assert!(footer_text(&deck, 80).contains("Alt+N"));
        deck.mode = Mode::Log { sel: 0 };
        let log = footer_text(&deck, 80);
        assert!(log.contains("Alerts") && log.contains("go to pane"), "{log}");
        assert!(!log.contains("Alt+") && !log.contains("then"), "no prefix keys: {log}");
        deck.mode = Mode::Rename { input: String::new() };
        assert!(footer_text(&deck, 80).contains("Rename"));
        for mode in [Mode::Normal, Mode::Prefix, Mode::Scroll] {
            assert!(dialog_footer(&mode).is_none(), "{mode:?}");
        }
    }
}
