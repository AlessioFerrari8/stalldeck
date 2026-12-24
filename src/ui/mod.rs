//! Drawing. `layout` is shared with mouse handling so clicks hit what was drawn.

pub mod limits;
pub mod overlay;
pub mod pane;
pub mod sidebar;
pub mod theme;

use crate::app::{Deck, Ending, Mode};
use crate::model::{self as fmt, Session, Status};
use crate::platform;
use crate::pty::Kind;
use chrono::{DateTime, FixedOffset, Local, Offset, Utc};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph};
use std::time::Duration;

pub const SIDEBAR_W: u16 = 32;
/// Below this width the sidebar would crowd the panes out.
const MIN_WIDTH_FOR_SIDEBAR: u16 = 84;
/// Rows of an agent's card: a border around status, project, what it is doing, context and
/// cost.
const CARD_FULL: u16 = 7;
/// Rows of the card of a pane without session data: a border around its state and where it runs.
const CARD_SHELL: u16 = 4;
/// Rows of any card when they do not all fit: a border around one line.
const CARD_COMPACT: u16 = 3;

fn card_height(kind: Kind, compact: bool) -> u16 {
    match (compact, kind) {
        (true, _) => CARD_COMPACT,
        (false, _) if kind.agent().is_none() => CARD_SHELL,
        (false, _) => CARD_FULL,
    }
}

/// The cards of the sidebar `s`, one per pane kind, stacked from the top: (pane index, rect,
/// compact). Full height while they all fit, compact otherwise. When even the compact ones
/// do not fit, the last row is kept for the "+N more" line.
fn cards(s: Rect, kinds: &[Kind]) -> Vec<(usize, Rect, bool)> {
    let total = |compact: bool| kinds.iter().map(|&k| card_height(k, compact) as u32).sum::<u32>();
    let compact = total(false) > s.height as u32;
    let rows = if total(compact) <= s.height as u32 {
        s.height
    } else {
        s.height.saturating_sub(1)
    };
    let mut out = Vec::new();
    let mut y = 0;
    for (i, &kind) in kinds.iter().enumerate() {
        let h = card_height(kind, compact);
        if y + h > rows {
            break;
        }
        out.push((
            i,
            Rect {
                x: s.x,
                y: s.y + y,
                width: s.width,
                height: h,
            },
            compact,
        ));
        y += h;
    }
    out
}

/// Where everything is on screen.
#[derive(Debug, Default, Clone)]
pub struct Frames {
    pub header: Rect,
    pub footer: Rect,
    pub sidebar: Option<Rect>,
    /// The last row of the sidebar, kept for `no process data on this system` when the stats
    /// source has none.
    pub note: Option<Rect>,
    /// Sidebar cards: (pane index, rect, compact).
    pub cards: Vec<(usize, Rect, bool)>,
    /// The limits dock: the rows its form takes at the bottom of the sidebar, above the note,
    /// out of those the cards leave free (spec §6.5.9). None when nothing fits, when the cards
    /// overflow, without a sidebar or without an agent pane.
    pub dock: Option<Rect>,
    /// Visible panes: (pane index, rect including the border).
    pub panes: Vec<(usize, Rect)>,
    /// Header tabs that are shown: (pane index, rect).
    pub tabs: Vec<(usize, Rect)>,
    pub body: Rect,
}

impl Frames {
    /// The pane a left click at `at` focuses: its tab, its card or the pane itself. The dock
    /// and the other rows take no click.
    pub fn focus_at(&self, at: Position) -> Option<usize> {
        let tab = self.tabs.iter().find(|(_, r)| r.contains(at)).map(|(i, _)| *i);
        let card = || self.cards.iter().find(|(_, r, _)| r.contains(at)).map(|(i, _, _)| *i);
        let pane = || self.panes.iter().find(|(_, r)| r.contains(at)).map(|(i, _)| *i);
        tab.or_else(card).or_else(pane)
    }
}

/// What a header tab needs to know about its pane.
#[derive(Debug, Clone)]
pub struct TabInfo {
    pub number: usize,
    /// One cell: the status mark, `●` while there is no session, `○` once the program ended.
    pub mark: String,
    /// The project, which `tab_labels` clips.
    pub name: String,
    pub focused: bool,
}

/// The left end of the header.
const BRAND: &str = " ◆ stalldeck ";
/// The longest project name a tab shows.
const TAB_NAME_MAX: usize = 12;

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

/// The tab labels that fit in `width` cells, one per tab ("" for a hidden one), and how many
/// are hidden. Tabs are separated by a space. When the full labels (` 1 ● api `) do not fit
/// the names go, then the marks (` 1 `); after that tabs are hidden from the end, leaving room
/// for a ` +K` that counts them. The focused tab is always shown.
pub fn tab_labels(tabs: &[TabInfo], width: usize) -> (Vec<String>, usize) {
    let fits =
        |labels: &[String]| labels.iter().map(|l| cells(l)).sum::<usize>() + labels.len().saturating_sub(1) <= width;
    let full: Vec<String> = tabs
        .iter()
        .map(|t| format!(" {} {} {} ", t.number, t.mark, clip(&t.name, TAB_NAME_MAX)))
        .collect();
    if fits(&full) {
        return (full, 0);
    }
    let marked: Vec<String> = tabs.iter().map(|t| format!(" {} {} ", t.number, t.mark)).collect();
    if fits(&marked) {
        return (marked, 0);
    }
    let bare: Vec<String> = tabs.iter().map(|t| format!(" {} ", t.number)).collect();
    if fits(&bare) {
        return (bare, 0);
    }
    // Every shown tab costs its label and the space after it; the space before `+K` is the
    // last of those, so the counter itself needs its own width only.
    let mut budget = width.saturating_sub(cells(&format!("+{}", tabs.len())));
    let mut shown = vec![false; tabs.len()];
    if let Some(f) = tabs.iter().position(|t| t.focused) {
        shown[f] = true;
        budget = budget.saturating_sub(cells(&bare[f]) + 1);
    }
    for (i, label) in bare.iter().enumerate() {
        if shown[i] {
            continue;
        }
        let cost = cells(label) + 1;
        if cost > budget {
            break;
        }
        shown[i] = true;
        budget -= cost;
    }
    let hidden = shown.iter().filter(|s| !**s).count();
    let labels = bare
        .into_iter()
        .zip(shown)
        .map(|(l, s)| if s { l } else { String::new() })
        .collect();
    (labels, hidden)
}

/// A piece of the header: where it goes and its text.
type Placed = (Rect, String);

/// Where the tabs go in the header row `area`, with `right` cells kept for the totals: the
/// shown tabs as (pane index, rect, label), and the `+K` counter of the hidden ones.
fn tab_strip(area: Rect, right: usize, tabs: &[TabInfo]) -> (Vec<(usize, Placed)>, Option<Placed>) {
    let start = area.x as usize + cells(BRAND);
    let room = (area.width as usize).saturating_sub(cells(BRAND) + right + 1);
    let (labels, hidden) = tab_labels(tabs, room);
    let mut x = start;
    let mut out = Vec::new();
    for (i, label) in labels.into_iter().enumerate() {
        if label.is_empty() {
            continue;
        }
        let w = cells(&label);
        out.push((i, (Rect::new(x as u16, area.y, w as u16, 1), label)));
        x += w + 1;
    }
    let more = (hidden > 0).then(|| {
        let text = format!("+{hidden}");
        (Rect::new(x as u16, area.y, cells(&text) as u16, 1), text)
    });
    (out, more)
}

/// The right end of the header: `! N` while some alerts are unread, `▲ N` while some agents
/// need you, then cost, tokens and the time.
fn header_right(deck: &Deck, clock: &str) -> Vec<Span<'static>> {
    let (cost, tokens) = deck.remote.totals();
    let needs = deck.remote.needs_you();
    let mut spans = Vec::new();
    if deck.unread > 0 {
        spans.push(Span::styled(
            format!("! {}  ", deck.unread),
            Style::new().fg(theme::t().warn).bold(),
        ));
    }
    if needs > 0 {
        spans.push(Span::styled(
            format!("▲ {needs}  "),
            Style::new().fg(theme::t().warn).bold(),
        ));
    }
    spans.push(Span::styled(
        format!("{} · {} tok · {clock} ", fmt::cost(Some(cost)), fmt::tokens(tokens)),
        theme::muted(),
    ));
    spans
}

fn spans_width(spans: &[Span]) -> usize {
    spans.iter().map(Span::width).sum()
}

/// Rect inside a bordered block.
pub fn inner(r: Rect) -> Rect {
    Rect {
        x: r.x + 1,
        y: r.y + 1,
        width: r.width.saturating_sub(2),
        height: r.height.saturating_sub(2),
    }
}

pub fn layout(area: Rect, deck: &Deck) -> Frames {
    let [header, middle, footer] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(3), Constraint::Length(1)]).areas(area);
    let show_sidebar = deck.sidebar && area.width >= MIN_WIDTH_FOR_SIDEBAR;
    let (sidebar, body) = if show_sidebar {
        let [s, b] = Layout::horizontal([Constraint::Length(SIDEBAR_W), Constraint::Min(20)]).areas(middle);
        (Some(s), b)
    } else {
        (None, middle)
    };

    let n = deck.remote.panes.len();
    let (stack, note) = match sidebar {
        Some(s) if !deck.remote.process_data && s.height > 1 => {
            let stack = Rect {
                height: s.height - 1,
                ..s
            };
            let note = Rect {
                y: s.y + s.height - 1,
                height: 1,
                ..s
            };
            (Some(stack), Some(note))
        }
        other => (other, None),
    };
    let cards = match stack {
        Some(s) => cards(s, &deck.remote.panes.iter().map(|p| p.state.kind).collect::<Vec<_>>()),
        None => Vec::new(),
    };
    // The cards are laid out first; the dock gets the rows under the last one, and none at all
    // when some cards did not fit and the `+N more` line is drawn.
    let dock = stack.and_then(|s| {
        let agents: Vec<_> = deck.remote.panes.iter().filter_map(|p| p.state.kind.agent()).collect();
        let end = cards.last().map_or(s.y, |(_, r, _)| r.y + r.height);
        let free = if cards.len() < n { 0 } else { s.y + s.height - end };
        sidebar::dock_rect(s, free, &agents)
    });

    let panes = if n == 0 {
        Vec::new()
    } else if deck.grid && n > 1 && !deck.zoom {
        tile(body, n)
    } else {
        vec![(deck.focus.min(n - 1), body)]
    };
    // Every mark is one cell, so placeholders give the same widths as the real ones.
    let states = deck.remote.panes.iter().map(|p| &p.state);
    let tab_infos: Vec<TabInfo> = states
        .enumerate()
        .map(|(i, p)| TabInfo {
            number: i + 1,
            mark: "●".into(),
            name: p.name.clone().unwrap_or_else(|| crate::model::project_name(&p.cwd)),
            focused: i == deck.focus,
        })
        .collect();
    let right = spans_width(&header_right(deck, "00:00"));
    let tabs = tab_strip(header, right, &tab_infos)
        .0
        .into_iter()
        .map(|(i, (r, _))| (i, r))
        .collect();
    Frames {
        header,
        footer,
        sidebar,
        note,
        cards,
        dock,
        panes,
        tabs,
        body,
    }
}

/// `n` panes tiled in rows and columns that fill `area`.
fn tile(area: Rect, n: usize) -> Vec<(usize, Rect)> {
    let cols = (n as f64).sqrt().ceil() as usize;
    let rows = n.div_ceil(cols);
    let mut out = Vec::new();
    let mut index = 0;
    for r in 0..rows {
        let in_row = if r == rows - 1 { n - cols * (rows - 1) } else { cols };
        let y0 = area.y + (area.height as usize * r / rows) as u16;
        let y1 = area.y + (area.height as usize * (r + 1) / rows) as u16;
        for c in 0..in_row {
            let x0 = area.x + (area.width as usize * c / in_row) as u16;
            let x1 = area.x + (area.width as usize * (c + 1) / in_row) as u16;
            out.push((
                index,
                Rect {
                    x: x0,
                    y: y0,
                    width: x1 - x0,
                    height: y1 - y0,
                },
            ));
            index += 1;
        }
    }
    out
}

/// What the sidebar and pane titles show about one pane.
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
}

impl Info {
    /// The pane's name, or its project when it has none.
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.project)
    }

    /// The project, when a name stands in for it and says something else.
    pub fn project_aside(&self) -> Option<&str> {
        self.name
            .as_deref()
            .is_some_and(|n| n != self.project)
            .then_some(self.project.as_str())
    }

    pub fn status(&self) -> Option<&Status> {
        const WORKING: Status = Status::Working { quiet_secs: 0 };
        let judged = self.busy.filter(|_| !self.exited);
        let judged = judged.map(|busy| if busy { &WORKING } else { &Status::Idle });
        self.session.as_ref().map(|s| &s.status).or(judged)
    }

    pub fn needs_you(&self) -> bool {
        matches!(self.status(), Some(Status::NeedsYou { .. }))
    }

    /// Fraction of the context window in use, when known.
    pub fn context_fraction(&self) -> Option<f64> {
        crate::context::fraction(self.kind, self.session.as_ref()?)
    }

    /// How loud the context is: the deck's level, or what the fraction alone says when the
    /// deck has not seen it yet.
    pub fn context_alarm(&self) -> u8 {
        let now = self.context_fraction().map_or(0, |f| crate::context::level(0, f));
        self.ctx_level.max(now)
    }
}

pub fn infos(deck: &Deck) -> Vec<Info> {
    let home = platform::home_dir(&platform::process_env);
    let states = deck.remote.panes.iter().map(|p| &p.state);
    states
        .enumerate()
        .map(|(i, p)| {
            let session = deck.remote.session(p.id);
            Info {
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
        let inner = inner(*r);
        (deck.remote.panes[*i].state.id, inner.height, inner.width)
    });
    deck.shown = shown.collect();
    if let Some((_, r)) = frames.panes.first() {
        let inner = inner(*r);
        deck.pane_size = (inner.height.max(2), inner.width.max(2));
    }
    // What the dialog of the programs left running lists is what `y` ends: counted before it is drawn.
    if let Mode::Leftovers {
        left,
        listed,
        ending: Ending::Offered,
    } = &mut deck.mode
    {
        *listed = overlay::leftovers_listed(f.area(), left.len());
    }
    // The question to close a pane is drawn by this frame: a `y` from now on answers it.
    if let Mode::Close { seen, .. } = &mut deck.mode {
        *seen = true;
    }
    let tick = (now.timestamp_millis() / 100) as u64;
    let infos = infos(deck);

    header(f, frames.header, deck, &infos, now, tick);
    if let Some(s) = frames.sidebar {
        sidebar::render(f, s, &frames, &infos, &deck.remote.limits_at(now), now, zone, tick);
    }
    if deck.remote.panes.is_empty() {
        overlay::welcome(f, frames.body, deck);
    }
    let mut cursor = None;
    for (i, r) in &frames.panes {
        let showing_cursor = matches!(deck.mode, Mode::Normal | Mode::Prefix) && *i == deck.focus;
        if let Some(c) = pane::render(f, *r, &deck.remote.panes[*i], &infos[*i], showing_cursor, tick) {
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

/// How long what [`render`] drew at `now` stays as it is when nothing new comes: a window sleeps that long,
/// where the terminal draws again and again.
pub fn steady_for(deck: &Deck, now: DateTime<Utc>) -> Duration {
    let mut every = Duration::from_secs(60);
    if deck.mode == Mode::Inspect {
        every = Duration::from_secs(1);
    }
    // Without a daemon nothing goes on.
    if deck.lost.is_none() {
        every = infos(deck)
            .iter()
            .map(|info| step(info, now))
            .fold(every, Duration::min);
    }
    let every = every.as_millis() as i64;
    let next = Duration::from_millis((every - now.timestamp_millis().rem_euclid(every)) as u64);
    deck.flash_left().map_or(next, |left| next.min(left))
}

/// How often what is drawn of a pane changes by itself: with each step of its spinner, twice a second when it
/// pulses, with each second while its times are shown in seconds, or else with each minute.
fn step(info: &Info, now: DateTime<Utc>) -> Duration {
    let young = |at: DateTime<Utc>| (now - at).num_seconds() < 60;
    match info.status() {
        Some(Status::NeedsYou { .. }) => Duration::from_millis(500),
        Some(status @ Status::Working { .. }) if !status.is_quiet() => Duration::from_millis(100),
        _ if info.session.as_ref().is_some_and(|s| young(s.last_activity)) => Duration::from_secs(1),
        _ => Duration::from_secs(60),
    }
}

fn header(f: &mut Frame, area: Rect, deck: &Deck, infos: &[Info], now: DateTime<Utc>, tick: u64) {
    let t = theme::t();
    f.render_widget(Block::new().style(Style::new().bg(t.surface)), area);
    let brand = Line::from(vec![
        Span::styled(" ◆ ", Style::new().fg(t.brand)),
        Span::styled("stalldeck ", theme::bold()),
    ]);
    f.render_widget(Paragraph::new(brand), area);

    let clock = now.with_timezone(&Local).format("%H:%M").to_string();
    let right = header_right(deck, &clock);
    let right_w = spans_width(&right);
    let x = area.right().saturating_sub(right_w as u16).max(area.x);
    f.render_widget(
        Paragraph::new(Line::from(right)),
        Rect::new(x, area.y, area.right() - x, 1),
    );

    let left = Rect::new(
        area.x + cells(BRAND) as u16,
        area.y,
        area.width.saturating_sub(cells(BRAND) as u16),
        1,
    )
    .intersection(area);
    if infos.is_empty() {
        f.render_widget(Paragraph::new(Span::styled(" 0 panes", theme::muted())), left);
        return;
    }
    let tabs: Vec<TabInfo> = infos
        .iter()
        .map(|i| TabInfo {
            number: i.number,
            mark: tab_mark(i, tick).0.into(),
            name: i.display_name().to_string(),
            focused: i.focused,
        })
        .collect();
    let (shown, more) = tab_strip(area, right_w, &tabs);
    for (i, (r, label)) in shown {
        f.render_widget(Paragraph::new(tab_line(&infos[i], &label, tick)), r);
    }
    if let Some((r, text)) = more {
        f.render_widget(Paragraph::new(Span::styled(text, theme::muted())), r);
    }
}

/// A tab's mark and its colour: the status, `○` once the program ended, `●` in the agent's
/// colour while there is no session.
fn tab_mark(info: &Info, tick: u64) -> (&'static str, Style) {
    if info.exited {
        return ("○", theme::faint());
    }
    match info.status() {
        Some(s) => theme::status_mark(s, tick),
        None => ("●", Style::new().fg(theme::accent(info.kind))),
    }
}

/// A tab as drawn: the focused one is a label in its agent's colour, one that needs you is
/// amber and bold, the rest are muted with a coloured mark.
fn tab_line(info: &Info, label: &str, tick: u64) -> Line<'static> {
    if info.focused {
        return Line::from(Span::styled(label.to_string(), theme::label(theme::accent(info.kind))));
    }
    if info.needs_you() {
        return Line::from(Span::styled(label.to_string(), Style::new().fg(theme::t().warn).bold()));
    }
    let (mark, style) = tab_mark(info, tick);
    let head = format!(" {} ", info.number);
    match label.strip_prefix(&head).and_then(|rest| rest.strip_prefix(mark)) {
        Some(rest) => Line::from(vec![
            Span::styled(head, theme::muted()),
            Span::styled(mark, style),
            Span::styled(rest.to_string(), theme::muted()),
        ]),
        None => Line::from(Span::styled(label.to_string(), theme::muted())),
    }
}

/// A footer hint: (key, what it does, priority). The lowest priority goes first when the row
/// is too narrow.
type Hint = (&'static str, &'static str, u8);

const HINTS_PREFIX: &[Hint] = &[
    ("n", "new", 9),
    ("1-9", "go", 7),
    ("␣", "waiting", 8),
    ("tab", "next", 5),
    ("z", "grid", 6),
    ("⏎", "zoom", 4),
    ("s", "sidebar", 3),
    ("[", "scroll", 4),
    ("x", "close", 5),
    ("r", "restart", 3),
    (",", "rename", 2),
    ("$", "costs", 3),
    ("w", "save", 2),
    ("!", "log", 4),
    ("i", "inspect", 2),
    ("?", "help", 9),
    ("q", "detach", 7),
];
/// The chords, which need no prefix. A click on one does it.
const HINTS_NORMAL: &[Hint] = &[
    ("Alt+N", "new", 8),
    ("Alt+↑↓", "switch", 6),
    ("Alt+W", "close", 5),
    ("Alt+Z", "zoom", 4),
    ("Alt+H", "help", 9),
    ("Alt+Q", "quit", 7),
];
/// The same while the focused pane's program has ended: what can be done with it comes first.
const HINTS_EXITED: &[Hint] = &[
    ("Alt+R", "restart", 9),
    ("Alt+⇧R", "resume", 8),
    ("Alt+W", "close", 8),
    ("Alt+N", "new", 6),
    ("Alt+↑↓", "switch", 5),
    ("Alt+H", "help", 7),
    ("Alt+Q", "quit", 4),
];
/// The same for a shell, which has no session to resume.
const HINTS_EXITED_SHELL: &[Hint] = &[
    ("Alt+R", "restart", 9),
    ("Alt+W", "close", 8),
    ("Alt+N", "new", 6),
    ("Alt+↑↓", "switch", 5),
    ("Alt+H", "help", 7),
    ("Alt+Q", "quit", 4),
];
const HINTS_SCROLL: &[Hint] = &[
    ("↑↓", "line", 9),
    ("PgUp PgDn", "page", 7),
    ("g", "top", 5),
    ("G", "bottom", 5),
    ("Esc", "back", 9),
];

const HINTS_NEW_KIND: &[Hint] = &[("c g x s", "start", 9), ("Esc", "cancel", 9)];
const HINTS_NEW_DIR: &[Hint] = &[
    ("⏎", "open", 9),
    ("tab", "complete", 8),
    ("↑↓", "recent", 7),
    ("^W", "drop a folder", 5),
    ("Esc", "cancel", 9),
];
const HINTS_TYPE_NAME: &[Hint] = &[("⏎", "save", 9), ("^U", "clear", 5), ("Esc", "cancel", 9)];
const HINTS_LOG: &[Hint] = &[("↑↓", "move", 9), ("⏎", "go to pane", 8), ("Esc", "close", 9)];
const HINTS_ANY_KEY: &[Hint] = &[("any key", "close", 9)];
const HINTS_CLOSE: &[Hint] = &[("y", "close it", 9), ("Esc", "keep it", 9)];
const HINTS_LEFTOVERS: &[Hint] = &[("y", "end them", 9), ("Esc", "leave them", 9)];

/// While a dialog is open it takes every key, so the footer names the dialog and lists its
/// own keys, without the prefix. None outside a dialog.
fn dialog_footer(mode: &Mode) -> Option<(&'static str, &'static [Hint])> {
    Some(match mode {
        Mode::Normal | Mode::Prefix | Mode::Scroll => return None,
        Mode::NewKind => (" NEW PANE ", HINTS_NEW_KIND),
        Mode::NewDir { .. } => (" NEW PANE ", HINTS_NEW_DIR),
        Mode::Rename { .. } => (" RENAME ", HINTS_TYPE_NAME),
        Mode::SaveLayout { .. } => (" SAVE ", HINTS_TYPE_NAME),
        Mode::Log { .. } => (" LOG ", HINTS_LOG),
        Mode::Costs => (" COSTS ", HINTS_ANY_KEY),
        Mode::Inspect => (" INSPECT ", HINTS_ANY_KEY),
        Mode::Help => (" HELP ", HINTS_ANY_KEY),
        Mode::Close { .. } => (" CLOSE ", HINTS_CLOSE),
        Mode::Leftovers {
            ending: Ending::Offered,
            ..
        } => (" LEFT RUNNING ", HINTS_LEFTOVERS),
        Mode::Leftovers { .. } => (" LEFT RUNNING ", HINTS_ANY_KEY),
    })
}

/// Cells a hint takes: the chip (the key with a space each side), a space, the action, and
/// three spaces before the next.
fn hint_width(h: &Hint) -> usize {
    cells(h.0) + 2 + 1 + cells(h.1) + 3
}

/// The hints that fit in `width` cells: the lowest priority (the rightmost of them first)
/// goes until the rest fit. The order stays the original one.
fn fit_hints(h: &[Hint], width: usize) -> Vec<&Hint> {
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
    h.iter().zip(keep).filter(|(_, k)| *k).map(|(h, _)| h).collect()
}

fn hint_spans(h: &[&Hint]) -> Vec<Span<'static>> {
    h.iter()
        .flat_map(|(k, what, _)| {
            [
                overlay::key(k),
                Span::styled(format!(" {what}"), theme::muted()),
                Span::raw("   "),
            ]
        })
        .collect()
}

fn footer(f: &mut Frame, area: Rect, deck: &Deck) {
    let t = theme::t();
    let width = area.width as usize;
    if let Some(why) = &deck.lost {
        let style = theme::label(t.bad);
        let gone = "daemon gone — r reconnect · q quit";
        let why = clip(why, width.saturating_sub(cells(gone) + 5));
        let line = Line::from(Span::styled(format!(" {gone}   {why}"), style));
        f.render_widget(Paragraph::new(line).style(style), area);
        return;
    }
    if let Some((text, chip)) = alert_bar(deck, width) {
        let style = theme::label(t.warn);
        let mut spans = vec![Span::styled(text, style)];
        if chip.is_some() {
            spans.push(overlay::key(JUMP));
            spans.push(Span::styled(JUMP_WORD, style));
        }
        f.render_widget(Paragraph::new(Line::from(spans)).style(style), area);
        return;
    }
    if let Some((label, hints)) = dialog_footer(&deck.mode) {
        let mut spans = vec![Span::styled(label, theme::label(t.brand)), Span::raw(" ")];
        let used = spans_width(&spans);
        spans.extend(hint_spans(&fit_hints(hints, width.saturating_sub(used))));
        f.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }
    let (label, hints) = chord_row(deck, width).unwrap_or_else(|| {
        let (label, hints) = match deck.mode {
            Mode::Prefix => ((" PREFIX ", theme::label(t.warn)), HINTS_PREFIX),
            _ => ((" SCROLL ", theme::label(t.good)), HINTS_SCROLL),
        };
        let room = width.saturating_sub(label_width(Some(label)));
        (Some(label), fit_hints(hints, room))
    });
    let mut spans = Vec::new();
    if let Some((label, style)) = label {
        spans.extend([Span::styled(label, style), Span::raw(" ")]);
    }
    spans.extend(hint_spans(&hints));
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The chip of the alert bar and the word after it.
const JUMP: &str = "Alt+J";
const JUMP_WORD: &str = " jump ";

/// Cells the chip and its word take: a chip has a space on either side.
fn jump_width() -> usize {
    cells(JUMP) + 2 + cells(JUMP_WORD)
}

/// The alert that has the footer of `width` cells, as it is written there, and the column where the chip to
/// jump starts: there is one while some pane waits and the chord is taken, which a dialog does not do. None
/// while no alert has the row: the keys of the prefix and scroll modes win over it.
fn alert_bar(deck: &Deck, width: usize) -> Option<(String, Option<usize>)> {
    if deck.lost.is_some() || matches!(deck.mode, Mode::Prefix | Mode::Scroll) {
        return None;
    }
    let text = deck.current_flash()?;
    let jumps = deck.mode == Mode::Normal && !deck.remote.waiting().is_empty();
    let chip_w = if jumps { jump_width() } else { 0 };
    let text = format!(" ▲ {} ", clip(text, width.saturating_sub(chip_w + 4)));
    let chip = jumps.then(|| cells(&text));
    Some((text, chip))
}

/// What the footer says first about the mode, and in which colour.
type Label = (&'static str, Style);

/// Cells `label` and the space after it take.
fn label_width(label: Option<Label>) -> usize {
    label.map_or(0, |(text, _)| cells(text) + 1)
}

/// The footer while no command, dialog, alert or lost daemon has the row: the label of what is special about
/// the focused pane, and the chords, as many as fit in `width` cells.
fn chord_row(deck: &Deck, width: usize) -> Option<(Option<Label>, Vec<&'static Hint>)> {
    if deck.lost.is_some() || deck.mode != Mode::Normal || deck.current_flash().is_some() {
        return None;
    }
    let t = theme::t();
    let (label, hints) = if deck.zoom && deck.grid {
        let accent = deck.focused_pane().map_or(t.brand, |p| theme::accent(p.kind));
        (Some((" ZOOM ", theme::label(accent))), HINTS_NORMAL)
    } else if let Some(pane) = deck.focused_pane().filter(|p| p.exited) {
        let hints = if pane.kind == Kind::Shell {
            HINTS_EXITED_SHELL
        } else {
            HINTS_EXITED
        };
        (Some((" EXITED ", theme::label(t.bad))), hints)
    } else {
        (None, HINTS_NORMAL)
    };
    Some((label, fit_hints(hints, width.saturating_sub(label_width(label)))))
}

/// The chord that a left click at column `x` of a footer `width` cells wide stands for.
pub fn footer_key(deck: &Deck, width: u16, x: u16) -> Option<KeyEvent> {
    let x = usize::from(x);
    if let Some((_, chip)) = alert_bar(deck, width.into()) {
        let on_chip = chip.is_some_and(|at| (at..at + jump_width()).contains(&x));
        return on_chip.then(|| clicked(JUMP, 0));
    }
    let (label, hints) = chord_row(deck, width.into())?;
    let mut at = label_width(label);
    for hint in hints {
        // Without the three spaces before the next.
        if (at..at + hint_width(hint) - 3).contains(&x) {
            return Some(clicked(hint.0, x - at));
        }
        at += hint_width(hint);
    }
    None
}

/// The chord that `chip` names, clicked `column` cells into it. The two arrows share a hint: a click on `↑`
/// goes back, anywhere else on it goes on.
fn clicked(chip: &str, column: usize) -> KeyEvent {
    let (code, shift) = match chip {
        // After the space the chip starts with and `Alt+`.
        "Alt+↑↓" if column == 5 => (KeyCode::Up, KeyModifiers::NONE),
        "Alt+↑↓" => (KeyCode::Down, KeyModifiers::NONE),
        "Alt+⇧R" => (KeyCode::Char('R'), KeyModifiers::SHIFT),
        _ => {
            let c = chip.chars().next_back().map_or(' ', |c| c.to_ascii_lowercase());
            (KeyCode::Char(c), KeyModifiers::NONE)
        }
    };
    KeyEvent::new(code, KeyModifiers::ALT | shift)
}

/// A sidebar card: rounded, with a column of space inside each side.
pub fn card_block(border: ratatui::style::Color) -> Block<'static> {
    rounded(border).padding(Padding::horizontal(1))
}

/// Block with rounded corners in `color`.
pub fn rounded(color: ratatui::style::Color) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(color))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiles_cover_the_area_without_overlap() {
        let area = Rect::new(0, 0, 100, 40);
        for n in 2..=9 {
            let t = tile(area, n);
            assert_eq!(t.len(), n);
            let covered: u32 = t.iter().map(|(_, r)| r.width as u32 * r.height as u32).sum();
            assert_eq!(covered, 100 * 40, "n={n}");
            for (i, (_, a)) in t.iter().enumerate() {
                for (_, b) in &t[i + 1..] {
                    assert!(!a.intersects(*b), "n={n}: {a:?} overlaps {b:?}");
                }
            }
        }
    }

    #[test]
    fn cards_take_the_height_of_their_kind() {
        let kinds = [Kind::Claude, Kind::Claude, Kind::Shell, Kind::Shell];
        // The sidebar of a 120x30 screen: 28 rows under the header.
        let c = cards(Rect::new(0, 1, SIDEBAR_W, 28), &kinds);
        assert_eq!(c.iter().map(|(_, r, _)| r.height).collect::<Vec<_>>(), [7, 7, 4, 4]);
        assert!(c.iter().all(|(_, _, compact)| !compact));
        for pair in c.windows(2) {
            assert_eq!(pair[0].1.y + pair[0].1.height, pair[1].1.y, "cards are contiguous");
        }
    }

    #[test]
    fn cards_turn_compact_when_they_do_not_fit() {
        // Four agent cards take 28 rows: they fit in 28 and turn compact in 27.
        assert!(
            cards(Rect::new(0, 0, SIDEBAR_W, 28), &[Kind::Claude; 4])
                .iter()
                .all(|c| !c.2)
        );
        let c = cards(Rect::new(0, 0, SIDEBAR_W, 27), &[Kind::Claude; 4]);
        assert_eq!(c.len(), 4);
        assert!(c.iter().all(|(_, r, compact)| *compact && r.height == CARD_COMPACT));
    }

    #[test]
    fn a_deck_is_drawn_again_only_as_often_as_something_moves() {
        let now = DateTime::from_timestamp(1_000_000, 0).unwrap();
        let session = |status, ago| {
            let mut s = Session::new(
                crate::model::Agent::Claude,
                "abc",
                std::path::Path::new("/w"),
                now,
                status,
            );
            s.last_activity = now - chrono::TimeDelta::seconds(ago);
            Info {
                number: 1,
                kind: Kind::Claude,
                project: "w".into(),
                name: None,
                window_title: String::new(),
                cwd: "/w".into(),
                focused: true,
                exited: false,
                exit_code: None,
                pid: None,
                session: Some(s),
                ctx_level: 0,
                busy: None,
            }
        };
        let every = |status, ago| step(&session(status, ago), now).as_millis();
        assert_eq!(every(Status::Working { quiet_secs: 0 }, 0), 100, "the spinner");
        let asks = Status::NeedsYou {
            what: "a question".into(),
            since: now,
        };
        assert_eq!(every(asks, 900), 500, "the pulse");
        assert_eq!(every(Status::Idle, 5), 1000, "its age is in seconds");
        assert_eq!(every(Status::Idle, 90), 60_000);

        let mut deck = Deck::new(crate::app::Prefix(']'), "/".into());
        let late = now + chrono::TimeDelta::milliseconds(59_750 - now.timestamp_millis() % 60_000);
        assert_eq!(
            steady_for(&deck, late).as_millis(),
            250,
            "until the clock's next minute"
        );
        deck.flash("hello");
        assert!(steady_for(&deck, now) <= Duration::from_secs(8), "until the alert goes");
    }

    #[test]
    fn home_is_shown_as_a_tilde() {
        let home = std::path::Path::new("/home/a");
        assert_eq!(tilde(std::path::Path::new("/home/a/web"), Some(home)), "~/web");
        assert_eq!(tilde(home, Some(home)), "~");
        assert_eq!(tilde(std::path::Path::new("/tmp"), Some(home)), "/tmp");
    }

    fn tabs(n: usize, focus: usize) -> Vec<TabInfo> {
        (0..n)
            .map(|i| TabInfo {
                number: i + 1,
                mark: "●".into(),
                name: format!("project-{i}"),
                focused: i == focus,
            })
            .collect()
    }

    fn strip_width(labels: &[String], hidden: usize) -> usize {
        let shown: Vec<_> = labels.iter().filter(|l| !l.is_empty()).collect();
        let tabs = shown.iter().map(|l| cells(l)).sum::<usize>() + shown.len().saturating_sub(1);
        if hidden > 0 {
            tabs + 1 + cells(&format!("+{hidden}"))
        } else {
            tabs
        }
    }

    #[test]
    fn tabs_drop_names_then_marks_then_hide() {
        let t = tabs(3, 0);
        let (full, hidden) = tab_labels(&t, 200);
        assert_eq!((full[0].as_str(), hidden), (" 1 ● project-0 ", 0));
        let (marked, _) = tab_labels(&t, 20);
        assert_eq!(marked, [" 1 ● ", " 2 ● ", " 3 ● "]);
        let (bare, _) = tab_labels(&t, 12);
        assert_eq!(bare, [" 1 ", " 2 ", " 3 "]);
        let long = TabInfo {
            name: "a-very-long-project-name".into(),
            ..t[0].clone()
        };
        assert_eq!(tab_labels(&[long], 200).0[0], " 1 ● a-very-long… ");
    }

    #[test]
    fn many_tabs_in_a_narrow_header_keep_the_focused_one() {
        let t = tabs(9, 8);
        // Nine bare tabs and their spaces take 35 cells, so 30 must hide some.
        assert_eq!(tab_labels(&t, 35).1, 0);
        let (labels, hidden) = tab_labels(&t, 30);
        assert!(hidden > 0);
        assert_eq!(labels[8], " 9 ", "the focused tab is shown");
        assert_eq!(labels.iter().filter(|l| l.is_empty()).count(), hidden);
        assert!(strip_width(&labels, hidden) <= 30);
    }

    #[test]
    fn hints_fit_by_priority_and_keep_their_order() {
        let fit = fit_hints(HINTS_PREFIX, 80);
        assert!(fit.iter().map(|h| hint_width(h)).sum::<usize>() <= 80);
        assert!(fit.iter().any(|h| h.0 == "n") && fit.iter().any(|h| h.0 == "?"));
        assert!(fit.len() < HINTS_PREFIX.len());
        let all = fit_hints(HINTS_PREFIX, 240);
        assert_eq!(all.into_iter().copied().collect::<Vec<_>>(), HINTS_PREFIX);
        let order: Vec<_> = HINTS_PREFIX.iter().filter(|h| fit.contains(h)).collect();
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
            "Alt+N new Alt+↑↓ switch Alt+W close Alt+Z zoom Alt+H help Alt+Q quit"
        );
        let narrow = footer_text(&deck, 50);
        assert!(
            narrow.contains("Alt+N") && narrow.contains("Alt+H") && narrow.contains("Alt+Q"),
            "{narrow}"
        );
        assert!(!narrow.contains("zoom") && !narrow.contains("close"), "{narrow}");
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
            ("zoom", 'z'),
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
        assert_eq!(key(&deck, column(&deck, "Alt+↑") - 3), None, "between two hints");
        assert_eq!(key(&deck, 119), None);
        deck.mode = Mode::Help;
        assert_eq!(key(&deck, 2), None, "a dialog's footer");
    }

    #[test]
    fn a_dialog_puts_its_own_keys_in_the_footer() {
        let mut deck = Deck::new(crate::app::Prefix(']'), "/tmp".into());
        assert!(footer_text(&deck, 80).contains("Alt+N"));
        deck.mode = Mode::Log { sel: 0 };
        let log = footer_text(&deck, 80);
        assert!(log.contains("LOG") && log.contains("go to pane"), "{log}");
        assert!(!log.contains("Alt+") && !log.contains("then"), "no prefix keys: {log}");
        deck.mode = Mode::Rename { input: String::new() };
        assert!(footer_text(&deck, 80).contains("RENAME"));
        for mode in [Mode::Normal, Mode::Prefix, Mode::Scroll] {
            assert!(dialog_footer(&mode).is_none(), "{mode:?}");
        }
    }

    #[test]
    fn four_panes_make_a_two_by_two() {
        let t = tile(Rect::new(0, 0, 80, 20), 4);
        assert_eq!(t[0].1, Rect::new(0, 0, 40, 10));
        assert_eq!(t[3].1, Rect::new(40, 10, 40, 10));
    }
}
