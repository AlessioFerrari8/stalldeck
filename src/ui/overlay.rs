//! Dialogs on top of the panes: new pane, quit, help, and the empty state.

use super::theme;
use crate::app::{Deck, Mode};
use crate::pty::Kind;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Padding, Paragraph};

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
        Mode::NewKind | Mode::NewDir { .. } | Mode::ConfirmQuit | Mode::Help
    ) {
        dim_backdrop(f.buffer_mut(), area);
    }
    let t = theme::t();
    match &deck.mode {
        Mode::NewKind => {
            let mut lines = Vec::new();
            for kind in Kind::ALL {
                let letter = match kind {
                    Kind::Claude => "c",
                    Kind::Gemini => "g",
                    Kind::Codex => "x",
                    Kind::Shell => "s",
                };
                lines.push(Line::from(vec![
                    key(letter),
                    Span::raw("  "),
                    Span::styled("●", Style::new().fg(theme::accent(kind))),
                    Span::styled(format!(" {}", kind.label()), Style::new().fg(t.ink)),
                ]));
            }
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled("any other key cancels", theme::faint())));
            let inner = dialog(f, area, 24, lines.len() as u16, t.surface_hi, "new pane");
            f.render_widget(Paragraph::new(lines), inner);
        }
        Mode::NewDir { kind, input } => {
            let w = 60.min(area.width.saturating_sub(8)).max(26);
            let label = "start in  ";
            let room = (w as usize).saturating_sub(label.chars().count() + 1);
            let shown: String = input
                .chars()
                .rev()
                .take(room)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let lines = vec![
                Line::from(vec![
                    Span::styled(label, theme::muted()),
                    Span::styled(shown, theme::bold()),
                    Span::styled("▏", Style::new().fg(theme::accent(*kind))),
                ]),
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

fn help(f: &mut Frame, area: Rect, deck: &Deck) {
    let p = deck.prefix.label();
    let sections: [(&str, &[(&str, &str)]); 4] = [
        (
            "Panes",
            &[
                ("n", "new pane (claude, gemini, codex, shell)"),
                ("1-9", "go to pane"),
                ("Tab / ⇧Tab", "next / previous pane"),
                ("x", "close the pane"),
            ],
        ),
        (
            "Layout",
            &[("z", "tile all panes / show one"), ("s", "hide or show the sidebar")],
        ),
        (
            "History",
            &[
                ("[", "scroll the pane's history"),
                ("↑↓ PgUp PgDn", "then move through it"),
                ("g G", "top / bottom"),
                ("Esc", "back to the live screen"),
            ],
        ),
        (
            "Deck",
            &[
                ("?", "this help"),
                ("q", "quit"),
                (&p, "(twice) send the prefix key itself"),
            ],
        ),
    ];
    // Every chip gets the width of the widest, so the descriptions form one column.
    let chip = sections
        .iter()
        .flat_map(|(_, rows)| rows.iter().map(|(k, _)| k.chars().count()))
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
    for (title, rows) in sections {
        lines.push(Line::from(Span::styled(
            title,
            theme::muted().add_modifier(Modifier::BOLD),
        )));
        for (k, what) in rows {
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
    let width = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let inner = dialog(f, area, width, lines.len() as u16, t.brand, "stalldeck");
    f.render_widget(Paragraph::new(lines), inner);
}

/// Shown while no pane exists.
pub fn welcome(f: &mut Frame, area: Rect, deck: &Deck) {
    let p = deck.prefix.label();
    let r = centered(area, 52, 9);
    let lines = vec![
        Line::from(Span::styled("◆ stalldeck", Style::new().fg(theme::t().brand).bold())),
        Line::raw(""),
        Line::from(Span::styled("Several agents, one terminal.", theme::bold())),
        Line::from(Span::styled("Context, cost and status of each, live.", theme::muted())),
        Line::raw(""),
        Line::from(vec![
            key(&p),
            Span::styled(" then ", theme::muted()),
            key("n"),
            Span::styled("  start the first pane", theme::muted()),
        ]),
        Line::from(vec![
            key(&p),
            Span::styled(" then ", theme::muted()),
            key("?"),
            Span::styled("  every key", theme::muted()),
        ]),
    ];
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

    #[test]
    fn help_descriptions_line_up() {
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
        let mut deck = Deck::new(crate::app::Prefix(']'), stats, dirty, "/tmp".into());
        deck.mode = Mode::Help;
        let mut t = Terminal::new(TestBackend::new(100, 40)).unwrap();
        t.draw(|f| render(f, f.area(), &deck)).unwrap();
        let buf = t.backend().buffer();
        let rows: Vec<String> = (0..buf.area.height)
            .map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        let col = column(&rows, "new pane (");
        assert_eq!(col, column(&rows, "next / previous pane"));
        assert_eq!(col, column(&rows, "back to the live screen"));
        assert!(rows.iter().any(|r| r.contains("Mouse: click to focus")));
    }
}
