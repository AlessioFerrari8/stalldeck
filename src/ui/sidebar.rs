//! The left column: one card per pane with status, context, cost and activity.

use super::{Frames, Info, rounded, theme};
use chrono::{DateTime, Utc};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use stalltop::model::Status;
use stalltop::providers::clip;
use stalltop::ui::format as fmt;

pub fn render(f: &mut Frame, _area: Rect, frames: &Frames, infos: &[Info], now: DateTime<Utc>, tick: u64) {
    for (i, rect, compact) in &frames.cards {
        card(f, *rect, &infos[*i], *compact, now, tick);
    }
    if let Some(s) = frames.sidebar {
        let shown = frames.cards.len();
        if shown < infos.len() {
            let y = s.y + s.height.saturating_sub(1);
            let more = format!(" +{} more", infos.len() - shown);
            f.render_widget(
                Paragraph::new(Span::styled(more, theme::muted())),
                Rect {
                    x: s.x,
                    y,
                    width: s.width,
                    height: 1,
                },
            );
        }
    }
}

fn card(f: &mut Frame, rect: Rect, info: &Info, compact: bool, now: DateTime<Utc>, tick: u64) {
    let accent = theme::accent(info.kind);
    let border = if info.needs_you() {
        theme::t().warn
    } else if info.focused {
        accent
    } else {
        theme::t().faint
    };
    let title_style = if info.focused {
        Style::new().fg(accent).add_modifier(Modifier::BOLD)
    } else {
        theme::muted()
    };
    let mut title = vec![Span::styled(
        format!(" {} {} ", info.number, info.kind.label()),
        title_style,
    )];
    if let Some(s) = &info.session {
        title.push(Span::styled(
            format!("· {} ", fmt::age((now - s.started_at).num_seconds())),
            theme::faint(),
        ));
    }
    let block = rounded(border).title(Line::from(title));
    let inner = super::inner(rect);
    f.render_widget(block, rect);
    let w = inner.width as usize;

    let (mark, mark_style) = match info.status() {
        Some(st) => theme::status_mark(st, tick),
        None if info.exited => ("○", theme::faint()),
        None => ("·", theme::faint()),
    };
    let status_text = match (info.status(), info.exited) {
        (_, true) => "exited".to_string(),
        (Some(st), _) => match st {
            Status::NeedsYou { .. } | Status::RateLimited { .. } => {
                format!("{} · {}", st.label(), fmt::status_detail(st, now))
            }
            _ => st.label().to_string(),
        },
        (None, _) if info.kind == crate::pty::Kind::Shell => "shell".to_string(),
        (None, _) => "starting…".to_string(),
    };

    if compact {
        let pct = info
            .context_fraction()
            .map(|p| format!(" {:>3.0}%", p * 100.0))
            .unwrap_or_default();
        let room = w.saturating_sub(2 + pct.chars().count());
        let line = Line::from(vec![
            Span::styled(format!("{mark} "), mark_style),
            Span::styled(
                clip(&info.project, room),
                if info.focused {
                    theme::bold()
                } else {
                    Style::new().fg(theme::t().ink)
                },
            ),
            Span::styled(
                pct,
                Style::new().fg(theme::fill(info.context_fraction().unwrap_or(0.0))),
            ),
        ]);
        f.render_widget(Paragraph::new(line), inner);
        return;
    }

    // Line 1: status, then the model on the right.
    let model = info
        .session
        .as_ref()
        .map(|s| fmt::model(s.model.as_deref()))
        .filter(|m| m != "—")
        .unwrap_or_default();
    let left = clip(&status_text, w.saturating_sub(model.chars().count() + 3));
    let pad = w.saturating_sub(2 + left.chars().count() + model.chars().count());
    let mut lines = vec![Line::from(vec![
        Span::styled(format!("{mark} "), mark_style),
        Span::styled(left, mark_style.remove_modifier(Modifier::BOLD)),
        Span::raw(" ".repeat(pad)),
        Span::styled(model, theme::faint()),
    ])];

    // Line 2: project.
    lines.push(Line::from(Span::styled(
        clip(&info.project, w),
        if info.focused {
            theme::bold()
        } else {
            Style::new().fg(theme::t().ink)
        },
    )));

    // Line 3: context gauge.
    match (info.context_fraction(), info.session.as_ref()) {
        (Some(frac), Some(s)) => {
            let label = format!(" {:>3.0}% {}", frac * 100.0, fmt::tokens(s.context_tokens));
            let bar = w.saturating_sub(label.chars().count() + 4).clamp(4, 24);
            let mut spans = vec![Span::styled("ctx ", theme::faint())];
            spans.extend(
                theme::gauge(frac, bar, &theme::MARKS)
                    .into_iter()
                    .map(|(s, c)| Span::styled(s, Style::new().fg(c))),
            );
            spans.push(Span::styled(label, theme::muted()));
            lines.push(Line::from(spans));
        }
        _ => lines.push(Line::from(Span::styled("ctx —", theme::faint()))),
    }

    // Line 4: cost and tokens, activity sparkline on the right.
    match &info.session {
        Some(s) => {
            let text = format!("{} · {} tok", fmt::cost(s.cost_usd), fmt::tokens(s.tokens.total()));
            let spark_w = w.saturating_sub(text.chars().count() + 1).min(12);
            let (spark, _) = theme::spark(&s.tokens_per_minute, spark_w);
            let pad = w.saturating_sub(text.chars().count() + spark_w);
            lines.push(Line::from(vec![
                Span::styled(text, theme::muted()),
                Span::raw(" ".repeat(pad)),
                Span::styled(spark, Style::new().fg(theme::accent(info.kind))),
            ]));
        }
        None => lines.push(Line::from(Span::styled("no session data yet", theme::faint()))),
    }
    f.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pty::Kind;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn info(kind: Kind, focused: bool) -> Info {
        Info {
            number: 1,
            kind,
            project: "demo".into(),
            window_title: String::new(),
            focused,
            exited: false,
            session: None,
        }
    }

    #[test]
    fn card_without_session_says_so() {
        let mut t = Terminal::new(TestBackend::new(32, 6)).unwrap();
        t.draw(|f| {
            card(
                f,
                Rect::new(0, 0, 32, 6),
                &info(Kind::Claude, true),
                false,
                Utc::now(),
                0,
            )
        })
        .unwrap();
        let text = t.backend().to_string();
        assert!(text.contains("1 claude"), "{text}");
        assert!(text.contains("starting…"), "{text}");
        assert!(text.contains("demo"), "{text}");
        assert!(text.contains("no session data yet"), "{text}");
    }

    #[test]
    fn compact_card_fits_one_line() {
        let mut t = Terminal::new(TestBackend::new(32, 3)).unwrap();
        t.draw(|f| {
            card(
                f,
                Rect::new(0, 0, 32, 3),
                &info(Kind::Gemini, false),
                true,
                Utc::now(),
                0,
            )
        })
        .unwrap();
        assert!(t.backend().to_string().contains("demo"));
    }
}
