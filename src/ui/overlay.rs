//! Dialogs on top of the panes: new pane, rename, costs, quit, help, and the empty state.

use super::{clip, theme};
use crate::app::{Deck, Mode};
use crate::pty::Kind;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Padding, Paragraph};
use stalltop::ui::format as fmt;

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

/// A key drawn as a chip.
pub fn key(k: &str) -> Span<'static> {
    let t = theme::t();
    let style = if t.mono {
        Style::new().add_modifier(Modifier::REVERSED)
    } else {
        Style::new().fg(t.ink).bg(t.surface_hi)
    };
    Span::styled(format!(" {k} "), style)
}

/// The key that starts `kind` in the new pane dialog.
fn kind_key(kind: Kind) -> &'static str {
    match kind {
        Kind::Claude => "c",
        Kind::Gemini => "g",
        Kind::Codex => "x",
        Kind::Shell => "s",
    }
}

/// `[c]  ● claude`: the key and the name of a kind, all faint when it cannot be started.
fn kind_line(kind: Kind, available: bool) -> Line<'static> {
    let t = theme::t();
    if !available {
        return Line::from(vec![
            Span::styled(format!(" {} ", kind_key(kind)), theme::faint()),
            Span::raw("  "),
            Span::styled(format!("● {:<6}", kind.label()), theme::faint()),
        ]);
    }
    Line::from(vec![
        key(kind_key(kind)),
        Span::raw("  "),
        Span::styled("●", Style::new().fg(theme::accent(kind))),
        Span::styled(format!(" {:<6}", kind.label()), Style::new().fg(t.ink)),
    ])
}

/// Fades everything under a dialog, so the dialog is what the eye finds.
fn dim_backdrop(buf: &mut Buffer, area: Rect) {
    let faint = theme::t().faint;
    let area = area.intersection(buf.area);
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let cell = &mut buf[(x, y)];
            cell.set_fg(faint);
            cell.modifier.insert(Modifier::DIM);
        }
    }
}

/// Draws an empty dialog for `w`×`h` cells of content in the middle of `area`, with a one-cell
/// shadow, and returns where the content goes. The padding shrinks before the content does
/// when the screen is short.
fn dialog(f: &mut Frame, area: Rect, w: u16, h: u16, border: Color, title: &str) -> Rect {
    let t = theme::t();
    let pad_v = if h + 4 <= area.height { 1 } else { 0 };
    let r = centered(area, w + 4, h + 2 + 2 * pad_v);
    // The shadow: a half block right of the box and under it, in the background tone.
    // Without a background tone (16 colours, mono) there is nothing to draw it with.
    if t.surface != Color::Reset {
        let shadow = Style::new().fg(t.surface).remove_modifier(Modifier::DIM);
        let buf = f.buffer_mut();
        let inside = |x: u16, y: u16| x < area.right() && y < area.bottom();
        for y in r.y + 1..=r.bottom() {
            if inside(r.right(), y) {
                buf[(r.right(), y)].set_symbol("▐").set_style(shadow);
            }
        }
        for x in r.x + 1..r.right() {
            if inside(x, r.bottom()) {
                buf[(x, r.bottom())].set_symbol("▀").set_style(shadow);
            }
        }
    }
    f.render_widget(Clear, r);
    let block = super::rounded(border)
        .title(Span::styled(format!(" {title} "), theme::bold()))
        .padding(Padding::new(1, 1, pad_v, pad_v));
    let inner = block.inner(r);
    f.render_widget(block, r);
    inner
}

pub fn render(f: &mut Frame, area: Rect, deck: &Deck) {
    if matches!(
        deck.mode,
        Mode::NewKind | Mode::NewDir { .. } | Mode::Rename { .. } | Mode::Costs | Mode::ConfirmQuit | Mode::Help
    ) {
        dim_backdrop(f.buffer_mut(), area);
    }
    let t = theme::t();
    match &deck.mode {
        Mode::NewKind => {
            let mut lines = Vec::new();
            for kind in Kind::ALL {
                let mut line = kind_line(kind, deck.available(kind));
                if !deck.available(kind) {
                    line.push_span(Span::styled("  — not found", theme::faint()));
                }
                lines.push(line);
            }
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled("any other key cancels", theme::faint())));
            let inner = dialog(f, area, 26, lines.len() as u16, t.surface_hi, "new pane");
            f.render_widget(Paragraph::new(lines), inner);
        }
        Mode::NewDir { kind, input } => {
            let w = 60.min(area.width.saturating_sub(8)).max(26);
            let lines = vec![
                input_line("start in  ", input, w, theme::accent(*kind)),
                Line::raw(""),
                Line::from(vec![
                    key("Enter"),
                    Span::styled(" starts   ", theme::muted()),
                    key("Esc"),
                    Span::styled(" cancels", theme::muted()),
                ]),
            ];
            let inner = dialog(
                f,
                area,
                w,
                lines.len() as u16,
                theme::accent(*kind),
                &format!("new {}", kind.label()),
            );
            f.render_widget(Paragraph::new(lines), inner);
        }
        Mode::Rename { input } => {
            let Some(pane) = deck.panes.get(deck.focus) else { return };
            let accent = theme::accent(pane.kind);
            let project = stalltop::model::project_name(&pane.cwd);
            let w = 44.min(area.width.saturating_sub(8)).max(26);
            let lines = vec![
                input_line("name  ", input, w, accent),
                Line::from(Span::styled(
                    format!("empty shows the project, {project}"),
                    theme::faint(),
                )),
                Line::raw(""),
                Line::from(vec![
                    key("Enter"),
                    Span::styled(" saves   ", theme::muted()),
                    key("Esc"),
                    Span::styled(" cancels", theme::muted()),
                ]),
            ];
            let title = format!("rename {}", deck.focus + 1);
            let inner = dialog(f, area, w, lines.len() as u16, accent, &title);
            f.render_widget(Paragraph::new(lines), inner);
        }
        Mode::Costs => costs(f, area, deck),
        Mode::ConfirmQuit => {
            let running = deck.panes.iter().filter(|p| !p.exited()).count();
            let lines = vec![
                Line::from(Span::styled(
                    format!("{running} still running. Quit and stop them?"),
                    theme::bold(),
                )),
                Line::raw(""),
                Line::from(vec![
                    key("y"),
                    Span::styled(" quit   ", theme::muted()),
                    key("n"),
                    Span::styled(" stay", theme::muted()),
                ]),
            ];
            let inner = dialog(f, area, 42, lines.len() as u16, t.warn, "quit");
            f.render_widget(Paragraph::new(lines), inner);
        }
        Mode::Help => help(f, area, deck),
        _ => {}
    }
}

/// `label` then what is typed so far, with its end kept when it is too long, and a caret.
fn input_line(label: &'static str, input: &str, w: u16, caret: Color) -> Line<'static> {
    let room = (w as usize).saturating_sub(label.chars().count() + 1);
    let n = input.chars().count();
    let shown: String = input.chars().skip(n.saturating_sub(room)).collect();
    Line::from(vec![
        Span::styled(label, theme::muted()),
        Span::styled(shown, theme::bold()),
        Span::styled("▏", Style::new().fg(caret)),
    ])
}

/// The ledger as a table: one row per session seen since the deck started, closed panes
/// included, then the total.
fn costs(f: &mut Frame, area: Rect, deck: &Deck) {
    let t = theme::t();
    let entries = deck.ledger_rows();
    let mut lines = Vec::new();
    if entries.is_empty() {
        lines.push(Line::from(Span::styled("No agent session linked yet.", theme::muted())));
    } else {
        let model_w = entries
            .iter()
            .map(|e| fmt::model(e.model.as_deref()).chars().count())
            .max()
            .unwrap_or(0)
            .max(5);
        let (cost, tokens) = deck.totals();
        let tok = |n: u64| format!("{} tok", fmt::tokens(n));
        let tok_w = entries
            .iter()
            .map(|e| tok(e.tokens).chars().count())
            .chain([tok(tokens).chars().count()])
            .max()
            .unwrap_or(0);
        let cost_w = entries
            .iter()
            .map(|e| fmt::cost(e.cost).chars().count())
            .chain([fmt::cost(Some(cost)).chars().count()])
            .max()
            .unwrap_or(0);
        // The agent column is "● claude " (9), the numbers have two spaces before each.
        let fixed = 9 + 2 + model_w + 2 + tok_w + 2 + cost_w;
        let widest = entries.iter().map(|e| e.label().chars().count()).max().unwrap_or(0);
        let room = (area.width as usize).saturating_sub(fixed + 6).max(8);
        let label_w = widest.clamp(12, 32).min(room);
        let head = |s: &str, w: usize, right: bool| {
            let text = if right { format!("{s:>w$}") } else { format!("{s:<w$}") };
            Span::styled(text, theme::faint())
        };
        lines.push(Line::from(vec![
            head("agent", 9, false),
            head("session", label_w, false),
            Span::raw("  "),
            head("model", model_w, false),
            Span::raw("  "),
            head("tokens", tok_w, true),
            Span::raw("  "),
            head("cost", cost_w, true),
        ]));
        // Leave the borders, the padding, the header, the total, a gap, the notes and the
        // line that counts the rows left out.
        let max_rows = (area.height as usize).saturating_sub(11).max(1);
        let hidden = entries.len().saturating_sub(max_rows);
        for e in entries.iter().skip(hidden) {
            lines.push(Line::from(vec![
                Span::styled("● ", Style::new().fg(theme::accent(e.kind))),
                Span::styled(format!("{:<7}", e.kind.label()), Style::new().fg(t.ink)),
                Span::styled(
                    format!("{:<label_w$}", clip(&e.label(), label_w)),
                    Style::new().fg(t.ink),
                ),
                Span::styled(
                    format!("  {:<model_w$}", fmt::model(e.model.as_deref())),
                    theme::muted(),
                ),
                Span::styled(format!("  {:>tok_w$}", tok(e.tokens)), theme::muted()),
                Span::styled(format!("  {:>cost_w$}", fmt::cost(e.cost)), Style::new().fg(t.ink)),
            ]));
        }
        if hidden > 0 {
            lines.push(Line::from(Span::styled(
                format!("  … {hidden} earlier"),
                theme::faint(),
            )));
        }
        let sessions = if entries.len() == 1 { "session" } else { "sessions" };
        lines.push(Line::from(vec![
            Span::styled(format!("{:<9}", "total"), theme::bold()),
            Span::styled(
                format!("{:<label_w$}", format!("{} {sessions}", entries.len())),
                theme::muted(),
            ),
            Span::raw(format!("  {:<model_w$}", "")),
            Span::styled(format!("  {:>tok_w$}", tok(tokens)), theme::bold()),
            Span::styled(format!("  {:>cost_w$}", fmt::cost(Some(cost))), theme::bold()),
        ]));
    }
    lines.push(Line::raw(""));
    let max = (area.width as usize).saturating_sub(6);
    for note in [
        "API-equivalent cost per session;",
        "a resumed session includes what it cost before the deck.",
        "Any key closes.",
    ] {
        lines.push(Line::from(Span::styled(clip(note, max), theme::faint())));
    }
    let width = lines.iter().map(Line::width).max().unwrap_or(0).min(max);
    let inner = dialog(f, area, width as u16, lines.len() as u16, t.brand, "costs");
    f.render_widget(Paragraph::new(lines), inner);
}

/// A row of the help: the key, what it does, and whether it stays on a short screen.
type HelpRow<'a> = (&'a str, &'a str, bool);

fn help(f: &mut Frame, area: Rect, deck: &Deck) {
    let p = deck.prefix.label();
    // The scroll keys can go on a short screen: the footer shows them while scrolling.
    let sections: [(&str, &[HelpRow]); 4] = [
        (
            "Panes",
            &[
                ("n", "new pane (claude, gemini, codex, shell)", true),
                ("1-9", "go to pane", true),
                ("Tab / ⇧Tab", "next / previous pane", true),
                ("␣ / a", "jump to whoever waits", true),
                ("r / R", "restart an exited pane / resume its session", true),
                (",", "rename the pane", true),
                ("x", "close the pane", true),
            ],
        ),
        (
            "Layout",
            &[
                ("z", "tile all panes / show one", true),
                ("⏎", "zoom the focused pane (in grid)", true),
                ("s", "hide or show the sidebar", true),
            ],
        ),
        (
            "History",
            &[
                ("[", "scroll the pane's history", true),
                ("↑↓ PgUp PgDn", "then move through it", false),
                ("g G", "top / bottom", false),
                ("Esc", "back to the live screen", false),
            ],
        ),
        (
            "Deck",
            &[
                ("$", "cost of every session so far", true),
                ("?", "this help", true),
                ("q", "quit", true),
                (&p, "(twice) send the prefix key itself", true),
            ],
        ),
    ];
    // Every chip gets the width of the widest, so the descriptions form one column.
    let chip = sections
        .iter()
        .flat_map(|(_, rows)| rows.iter().map(|(k, _, _)| k.chars().count()))
        .max()
        .unwrap_or(1);
    let t = theme::t();
    let mut lines = vec![
        Line::from(vec![
            Span::styled("Press ", theme::muted()),
            key(&p),
            Span::styled(", then:", theme::muted()),
        ]),
        Line::raw(""),
    ];
    // Rows that go, after the blank lines, when the screen is too short for them.
    let mut optional = Vec::new();
    for (title, rows) in sections {
        lines.push(Line::from(Span::styled(
            title,
            theme::muted().add_modifier(Modifier::BOLD),
        )));
        for (k, what, keep) in rows {
            if !keep {
                optional.push(lines.len());
            }
            let padded = format!("{k}{}", " ".repeat(chip - k.chars().count()));
            lines.push(Line::from(vec![
                Span::raw(" "),
                key(&padded),
                Span::styled(format!("  {what}"), Style::new().fg(t.ink)),
            ]));
        }
    }
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "Mouse: click to focus, wheel to scroll",
        theme::muted(),
    )));
    lines.push(Line::from(Span::styled(
        "Everything else goes to the focused pane.",
        theme::faint(),
    )));
    // On a short screen the blank spacer lines go first, then the keys of the scroll mode,
    // so 80x24 still shows every command.
    if lines.len() as u16 + 2 > area.height {
        let blank = lines.iter().filter(|l| l.width() == 0).count();
        let drop_optional = lines.len() - blank + 2 > area.height as usize;
        lines = lines
            .into_iter()
            .enumerate()
            .filter(|(i, l)| l.width() > 0 && !(drop_optional && optional.contains(i)))
            .map(|(_, l)| l)
            .collect();
    }
    let width = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let inner = dialog(f, area, width, lines.len() as u16, t.brand, "stalldeck");
    f.render_widget(Paragraph::new(lines), inner);
}

/// Shown while no pane exists: what the deck is, which agents it found, and how to start.
pub fn welcome(f: &mut Frame, area: Rect, deck: &Deck) {
    let p = deck.prefix.label();
    let t = theme::t();
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
    let place = super::tilde(&deck.launch_cwd, home.as_deref());
    let mut lines = vec![
        Line::from(Span::styled("◆ stalldeck", Style::new().fg(t.brand).bold())),
        Line::raw(""),
        Line::from(Span::styled("Several agents, one terminal.", theme::bold())),
        Line::from(Span::styled("Context, cost and status of each, live.", theme::muted())),
        Line::raw(""),
    ];
    for kind in Kind::ALL {
        let found = deck.available(kind);
        let mut line = kind_line(kind, found);
        line.push_span(if found {
            Span::styled("  ✓", Style::new().fg(t.good))
        } else {
            Span::styled("  —", theme::faint())
        });
        lines.push(line);
    }
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(format!("started in {place}"), theme::faint())));
    lines.push(Line::raw(""));
    lines.push(Line::from(vec![
        key(&p),
        Span::styled(" then ", theme::muted()),
        key("n"),
        Span::styled("  start the first pane", theme::muted()),
    ]));
    lines.push(Line::from(vec![
        key(&p),
        Span::styled(" then ", theme::muted()),
        key("?"),
        Span::styled("  every key", theme::muted()),
    ]));
    let r = centered(area, 52, lines.len() as u16);
    f.render_widget(Paragraph::new(lines).centered(), r);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn the_backdrop_is_dimmed() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 2));
        dim_backdrop(&mut buf, Rect::new(0, 0, 4, 2));
        for y in 0..2 {
            for x in 0..4 {
                assert!(buf[(x, y)].modifier.contains(Modifier::DIM));
                assert_eq!(buf[(x, y)].fg, theme::t().faint);
            }
        }
    }

    /// Column of `needle` on the first row of `rows` that contains it.
    fn column(rows: &[String], needle: &str) -> usize {
        rows.iter()
            .find_map(|r| r.find(needle).map(|b| r[..b].chars().count()))
            .unwrap_or_else(|| panic!("`{needle}` not on screen:\n{}", rows.join("\n")))
    }

    fn deck() -> Deck {
        let dirty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stats = crate::stats::start(
            crate::stats::Options {
                home: Some("/nonexistent".into()),
                desktop: false,
                bell: false,
                interval: std::time::Duration::from_secs(3600),
            },
            dirty.clone(),
        );
        Deck::new(crate::app::Prefix(']'), stats, dirty, "/tmp".into())
    }

    fn rows(deck: &Deck, w: u16, h: u16) -> Vec<String> {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| render(f, f.area(), deck)).unwrap();
        let buf = t.backend().buffer();
        (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn help_descriptions_line_up() {
        let mut deck = deck();
        deck.mode = Mode::Help;
        let rows = rows(&deck, 100, 40);
        let col = column(&rows, "new pane (");
        assert_eq!(col, column(&rows, "next / previous pane"));
        assert_eq!(col, column(&rows, "back to the live screen"));
        assert!(rows.iter().any(|r| r.contains("Mouse: click to focus")));
    }

    #[test]
    fn help_fits_80x24() {
        let mut deck = deck();
        deck.mode = Mode::Help;
        let rows = rows(&deck, 80, 24);
        let text = rows.join("\n");
        for needle in [
            "new pane (",
            "jump to whoever waits",
            "restart an exited pane",
            "rename the pane",
            "zoom the focused",
            "scroll the pane's history",
            "cost of every session",
            "Everything else",
        ] {
            assert!(text.contains(needle), "`{needle}` missing:\n{text}");
        }
    }

    #[test]
    fn a_missing_agent_is_marked_not_found() {
        let mut deck = deck();
        deck.available = [true, true, false, true];
        deck.mode = Mode::NewKind;
        let rows = rows(&deck, 80, 24);
        let codex = rows.iter().find(|r| r.contains("codex")).expect("codex is listed");
        assert!(codex.contains("— not found"), "{codex}");
        let claude = rows.iter().find(|r| r.contains("claude")).expect("claude is listed");
        assert!(!claude.contains("not found"), "{claude}");
    }
}
