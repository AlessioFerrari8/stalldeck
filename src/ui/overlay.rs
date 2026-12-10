//! Dialogs on top of the panes: new pane, quit, help, and the empty state.

use super::theme;
use crate::app::{Deck, Mode};
use crate::pty::Kind;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};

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

fn key(k: &str) -> Span<'static> {
    Span::styled(
        format!(" {k} "),
        Style::new().fg(theme::t().ink).bg(theme::t().surface_hi),
    )
}

pub fn render(f: &mut Frame, area: Rect, deck: &Deck) {
    match &deck.mode {
        Mode::NewKind => {
            let r = centered(area, 38, 10);
            f.render_widget(Clear, r);
            let mut lines = vec![Line::raw("")];
            for kind in Kind::ALL {
                let letter = match kind {
                    Kind::Claude => "c",
                    Kind::Gemini => "g",
                    Kind::Codex => "x",
                    Kind::Shell => "s",
                };
                lines.push(Line::from(vec![
                    Span::raw("  "),
                    key(letter),
                    Span::raw("  "),
                    Span::styled("●", Style::new().fg(theme::accent(kind))),
                    Span::styled(format!(" {}", kind.label()), Style::new().fg(theme::t().ink)),
                ]));
            }
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled("  any other key cancels", theme::faint())));
            f.render_widget(
                Paragraph::new(lines).block(super::rounded(theme::accent(Kind::Claude)).title(" new pane ")),
                r,
            );
        }
        Mode::NewDir { kind, input } => {
            let r = centered(area, 64.min(area.width.saturating_sub(4)).max(30), 6);
            f.render_widget(Clear, r);
            let width = r.width.saturating_sub(4) as usize;
            let shown: String = input
                .chars()
                .rev()
                .take(width.saturating_sub(1))
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let lines = vec![
                Line::raw(""),
                Line::from(vec![
                    Span::styled("  start in  ", theme::muted()),
                    Span::styled(shown, theme::bold()),
                    Span::styled("▏", theme::bold()),
                ]),
                Line::raw(""),
                Line::from(Span::styled("  Enter starts · Esc cancels", theme::faint())),
            ];
            f.render_widget(
                Paragraph::new(lines)
                    .block(super::rounded(theme::accent(*kind)).title(format!(" new {} ", kind.label()))),
                r,
            );
        }
        Mode::ConfirmQuit => {
            let running = deck.panes.iter().filter(|p| !p.exited()).count();
            let r = centered(area, 46, 5);
            f.render_widget(Clear, r);
            let lines = vec![
                Line::raw(""),
                Line::from(Span::styled(
                    format!("  {running} still running. Quit and stop them?"),
                    theme::bold(),
                )),
                Line::from(vec![
                    Span::raw("  "),
                    key("y"),
                    Span::styled(" quit   ", theme::muted()),
                    key("n"),
                    Span::styled(" stay", theme::muted()),
                ]),
            ];
            f.render_widget(
                Paragraph::new(lines).block(super::rounded(theme::t().warn).title(" quit ")),
                r,
            );
        }
        Mode::Help => help(f, area, deck),
        _ => {}
    }
}

fn help(f: &mut Frame, area: Rect, deck: &Deck) {
    let p = deck.prefix.label();
    let rows = [
        ("n", "new pane (claude, gemini, codex, shell)"),
        ("1-9", "go to pane"),
        ("Tab / ⇧Tab", "next / previous pane"),
        ("z", "tile all panes / show one"),
        ("s", "hide or show the sidebar"),
        ("[", "scroll the pane's history"),
        ("x", "close the pane"),
        ("q", "quit"),
        (&p, "(twice) send the prefix key itself"),
    ];
    let r = centered(area, 58, rows.len() as u16 + 6);
    f.render_widget(Clear, r);
    let mut lines = vec![
        Line::from(Span::styled(format!("  Press {p}, then:"), theme::muted())),
        Line::raw(""),
    ];
    for (k, what) in rows {
        lines.push(Line::from(vec![
            Span::raw("  "),
            key(k),
            Span::styled(format!("  {what}"), Style::new().fg(theme::t().ink)),
        ]));
    }
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "  Everything else goes to the focused pane.",
        theme::faint(),
    )));
    f.render_widget(
        Paragraph::new(lines).block(super::rounded(theme::accent(Kind::Claude)).title(" stalldeck ")),
        r,
    );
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
