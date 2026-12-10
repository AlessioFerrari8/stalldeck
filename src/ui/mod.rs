//! Drawing. `layout` is shared with mouse handling so clicks hit what was drawn.

pub mod overlay;
pub mod pane;
pub mod sidebar;
pub mod theme;

use crate::app::{Deck, Mode};
use crate::pty::Kind;
use chrono::{DateTime, Utc};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph};
use stalltop::model::{Session, Status};
use stalltop::ui::format as fmt;

pub const SIDEBAR_W: u16 = 32;
/// Below this width the sidebar would crowd the panes out.
const MIN_WIDTH_FOR_SIDEBAR: u16 = 84;
/// Rows of an agent's card: a border around status, project, context and cost.
const CARD_FULL: u16 = 6;
/// Rows of a shell's card: a border around its state and where it runs.
const CARD_SHELL: u16 = 4;
/// Rows of any card when they do not all fit: a border around one line.
const CARD_COMPACT: u16 = 3;

fn card_height(kind: Kind, compact: bool) -> u16 {
    match (compact, kind) {
        (true, _) => CARD_COMPACT,
        (false, Kind::Shell) => CARD_SHELL,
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
    /// Sidebar cards: (pane index, rect, compact).
    pub cards: Vec<(usize, Rect, bool)>,
    /// Visible panes: (pane index, rect including the border).
    pub panes: Vec<(usize, Rect)>,
    pub body: Rect,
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

    let n = deck.panes.len();
    let cards = match sidebar {
        Some(s) => cards(s, &deck.panes.iter().map(|p| p.kind).collect::<Vec<_>>()),
        None => Vec::new(),
    };

    let panes = if n == 0 {
        Vec::new()
    } else if deck.grid && n > 1 && !deck.zoom {
        tile(body, n)
    } else {
        vec![(deck.focus.min(n - 1), body)]
    };
    Frames {
        header,
        footer,
        sidebar,
        cards,
        panes,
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
    /// Window title the program set, if any.
    pub window_title: String,
    /// Where the program was started, with the home directory as `~`.
    pub cwd: String,
    pub focused: bool,
    pub exited: bool,
    /// Exit code, once the program is gone and has been reaped.
    pub exit_code: Option<u32>,
    pub session: Option<Session>,
}

impl Info {
    pub fn status(&self) -> Option<&Status> {
        self.session.as_ref().map(|s| &s.status)
    }

    pub fn needs_you(&self) -> bool {
        matches!(self.status(), Some(Status::NeedsYou { .. }))
    }

    /// Fraction of the context window in use, when known.
    pub fn context_fraction(&self) -> Option<f64> {
        let s = self.session.as_ref()?;
        let window = theme::context_window(self.kind, s.model.as_deref());
        (window > 0 && s.context_tokens > 0).then(|| s.context_tokens as f64 / window as f64)
    }
}

pub fn infos(deck: &mut Deck) -> Vec<Info> {
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let codes: Vec<Option<u32>> = deck
        .panes
        .iter_mut()
        .map(|p| if p.exited() { p.exit_code() } else { None })
        .collect();
    deck.panes
        .iter()
        .zip(codes)
        .enumerate()
        .map(|(i, (p, exit_code))| Info {
            number: i + 1,
            kind: p.kind,
            project: stalltop::model::project_name(&p.cwd),
            window_title: p.title(),
            cwd: tilde(&p.cwd, home.as_deref()),
            focused: i == deck.focus,
            exited: p.exited(),
            exit_code,
            session: deck.session(p).cloned(),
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

pub fn render(f: &mut Frame, deck: &mut Deck, now: DateTime<Utc>) {
    let frames = layout(f.area(), deck);
    // Panes follow their rect: the program inside sees the real size.
    for (i, r) in &frames.panes {
        let inner = inner(*r);
        deck.panes[*i].resize(inner.height, inner.width);
    }
    if let Some((_, r)) = frames.panes.first() {
        let inner = inner(*r);
        deck.pane_size = (inner.height.max(2), inner.width.max(2));
    }
    let tick = (now.timestamp_millis() / 100) as u64;
    let infos = infos(deck);

    header(f, frames.header, deck, &infos);
    if let Some(s) = frames.sidebar {
        sidebar::render(f, s, &frames, &infos, now, tick);
    }
    if deck.panes.is_empty() {
        overlay::welcome(f, frames.body, deck);
    }
    let mut cursor = None;
    for (i, r) in &frames.panes {
        let showing_cursor = matches!(deck.mode, Mode::Normal | Mode::Prefix) && *i == deck.focus;
        if let Some(c) = pane::render(f, *r, &mut deck.panes[*i], &infos[*i], showing_cursor, tick) {
            cursor = Some(c);
        }
    }
    footer(f, frames.footer, deck);
    overlay::render(f, f.area(), deck);
    if let Some(c) = cursor {
        f.set_cursor_position(c);
    }
}

fn header(f: &mut Frame, area: Rect, deck: &Deck, infos: &[Info]) {
    let (cost, tokens) = deck.totals();
    let n = infos.len();
    let needs = infos.iter().filter(|i| i.needs_you()).count();
    let working = infos
        .iter()
        .filter(|i| matches!(i.status(), Some(Status::Working { .. })))
        .count();
    let mut left = vec![
        Span::styled(" ◆ ", Style::new().fg(theme::t().brand)),
        Span::styled("stalldeck", theme::bold()),
        Span::styled(format!("   {n} pane{}", if n == 1 { "" } else { "s" }), theme::muted()),
    ];
    if working > 0 {
        left.push(Span::styled(
            format!(" · {working} working"),
            Style::new().fg(theme::t().good),
        ));
    }
    if needs > 0 {
        left.push(Span::styled(
            format!(" · ▲ {needs} needs you"),
            Style::new().fg(theme::t().warn).bold(),
        ));
    }
    let right = format!("{} · {} tok ", fmt::cost(Some(cost)), fmt::tokens(tokens));
    let pad = (area.width as usize)
        .saturating_sub(left.iter().map(|s| s.content.chars().count()).sum::<usize>() + right.chars().count());
    left.push(Span::raw(" ".repeat(pad)));
    left.push(Span::styled(right, theme::muted()));
    f.render_widget(Paragraph::new(Line::from(left)), area);
}

fn footer(f: &mut Frame, area: Rect, deck: &Deck) {
    let p = deck.prefix.label();
    let line = if let Some(text) = deck.current_flash() {
        Line::from(vec![
            Span::styled(" ▲ ", Style::new().fg(theme::t().warn)),
            Span::styled(text.to_string(), Style::new().fg(theme::t().ink)),
        ])
    } else {
        match &deck.mode {
            Mode::Prefix => Line::from(Span::styled(
                format!(
                    " {p} …  n new · 1-9 go · tab next · z grid · s sidebar · [ scroll · x close · ? help · q quit"
                ),
                Style::new().fg(theme::t().warn),
            )),
            Mode::Scroll => Line::from(Span::styled(
                " scroll  ↑↓ line · PgUp/PgDn page · g top · G bottom · Esc back",
                Style::new().fg(theme::t().warn),
            )),
            _ => Line::from(Span::styled(
                format!(" {p} then  n new · 1-9 go · z grid · s sidebar · ? help"),
                theme::faint(),
            )),
        }
    };
    f.render_widget(Paragraph::new(line), area);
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
        assert_eq!(c.iter().map(|(_, r, _)| r.height).collect::<Vec<_>>(), [6, 6, 4, 4]);
        assert!(c.iter().all(|(_, _, compact)| !compact));
        for pair in c.windows(2) {
            assert_eq!(pair[0].1.y + pair[0].1.height, pair[1].1.y, "cards are contiguous");
        }
    }

    #[test]
    fn cards_turn_compact_when_they_do_not_fit() {
        let c = cards(Rect::new(0, 0, SIDEBAR_W, 20), &[Kind::Claude; 4]);
        assert_eq!(c.len(), 4);
        assert!(c.iter().all(|(_, r, compact)| *compact && r.height == CARD_COMPACT));
    }

    #[test]
    fn home_is_shown_as_a_tilde() {
        let home = std::path::Path::new("/home/a");
        assert_eq!(tilde(std::path::Path::new("/home/a/web"), Some(home)), "~/web");
        assert_eq!(tilde(home, Some(home)), "~");
        assert_eq!(tilde(std::path::Path::new("/tmp"), Some(home)), "/tmp");
    }

    #[test]
    fn four_panes_make_a_two_by_two() {
        let t = tile(Rect::new(0, 0, 80, 20), 4);
        assert_eq!(t[0].1, Rect::new(0, 0, 40, 10));
        assert_eq!(t[3].1, Rect::new(40, 10, 40, 10));
    }
}
