//! The left column: one card per pane with status, context, cost and activity.

use super::{Frames, Info, card_block, theme};
use crate::pty::Kind;
use chrono::{DateTime, Utc};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use stalltop::model::Status;
use stalltop::providers::clip;
use stalltop::ui::format as fmt;

/// Narrowest and widest context gauge, in cells.
const GAUGE_MIN: usize = 4;
const GAUGE_MAX: usize = 22;
/// Widest sparkline: twelve minutes.
const SPARK_MAX: usize = 12;
/// Room the sparkline must have before it gets its `tok/m` caption.
const SPARK_CAPTION_ROOM: usize = 18;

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
    let t = theme::t();
    let accent = theme::accent(info.kind);
    let pulse = theme::pulse_on(tick);
    let border = if info.needs_you() {
        if pulse { t.warn } else { t.surface_hi }
    } else if info.focused {
        accent
    } else {
        t.surface_hi
    };
    let name = format!(" {} {} ", info.number, info.kind.label());
    let title_style = if info.focused {
        theme::label(accent)
    } else if info.needs_you() {
        if pulse {
            theme::label(t.warn)
        } else {
            Style::new().fg(t.warn).add_modifier(Modifier::BOLD)
        }
    } else {
        theme::muted()
    };
    let mut block = card_block(border).title(Span::styled(name.clone(), title_style));
    if let Some(s) = &info.session {
        let model = fmt::model(s.model.as_deref());
        let age = fmt::age((now - s.started_at).num_seconds());
        let right = if model == "—" {
            age
        } else {
            format!("{model} · {age}")
        };
        // Leave the two corners and a cell between the two titles.
        let room = (rect.width as usize).saturating_sub(name.chars().count() + 3);
        if room >= 4 {
            let right = format!(" {} ", clip(&right, room - 2));
            block = block.title_top(Line::from(Span::styled(right, theme::faint())).right_aligned());
        }
    }
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    let w = inner.width as usize;
    let project_style = if info.focused {
        theme::bold()
    } else {
        Style::new().fg(t.ink)
    };

    if info.kind == Kind::Shell {
        let lines = shell_lines(info, w, compact, project_style);
        f.render_widget(Paragraph::new(lines), inner);
        return;
    }

    let (mark, mark_style) = match info.status() {
        Some(st) => theme::status_mark(st, tick),
        None if info.exited => ("○", theme::faint()),
        None => ("·", theme::faint()),
    };

    if compact {
        let pct = info
            .context_fraction()
            .map(|p| format!(" {:>3.0}%", p * 100.0))
            .unwrap_or_default();
        let room = w.saturating_sub(2 + pct.chars().count());
        let mut spans = vec![Span::styled(format!("{mark} "), mark_style)];
        spans.extend(place_spans(info, room, project_style));
        spans.push(Span::styled(
            pct,
            Style::new().fg(theme::fill(info.context_fraction().unwrap_or(0.0))),
        ));
        let line = Line::from(spans);
        f.render_widget(Paragraph::new(line), inner);
        return;
    }

    let text_style = mark_style.remove_modifier(Modifier::BOLD);
    let mut lines = Vec::new();
    // Lines 1 and 2: status and project. A status that waits on something (a permission, a
    // usage limit) brings a detail that needs a line of its own: the project then moves up,
    // next to the status.
    match (info.status(), info.exited) {
        (Some(st @ (Status::NeedsYou { .. } | Status::RateLimited { .. })), false) => {
            let head = format!("{} · ", st.label());
            let room = w.saturating_sub(2 + head.chars().count());
            let mut first = vec![
                Span::styled(format!("{mark} "), mark_style),
                Span::styled(head, mark_style),
            ];
            first.push(Span::styled(clip(info.display_name(), room), project_style));
            lines.push(Line::from(first));
            lines.push(Line::from(Span::styled(
                fit_detail(&fmt::status_detail(st, now), w.saturating_sub(2)),
                text_style,
            )));
            // The detail sits under the status words, not under the mark.
            lines[1].spans.insert(0, Span::raw("  "));
        }
        (st, exited) => {
            let text = match (st, exited) {
                (_, true) => "exited".to_string(),
                (Some(st), _) => fmt::status_detail(st, now),
                (None, _) => "starting…".to_string(),
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{mark} "), mark_style),
                Span::styled(clip(&text, w.saturating_sub(2)), text_style),
            ]));
            lines.push(Line::from(place_spans(info, w, project_style)));
        }
    }

    // Line 3: context gauge.
    match (info.context_fraction(), info.session.as_ref()) {
        (Some(frac), Some(s)) => {
            let pct = format!(" {:>3.0}%", frac * 100.0);
            let tokens = format!(" {}", fmt::tokens(s.context_tokens));
            let label_w = pct.chars().count() + tokens.chars().count();
            let bar = w.saturating_sub(label_w + 4).clamp(GAUGE_MIN, GAUGE_MAX);
            let pct_style = if frac >= theme::MARKS[1] {
                Style::new().fg(t.bad).add_modifier(Modifier::BOLD)
            } else {
                theme::muted()
            };
            let mut spans = vec![Span::styled("ctx ", theme::faint())];
            spans.extend(
                theme::gauge(frac, bar, &theme::MARKS)
                    .into_iter()
                    .map(|(s, c)| Span::styled(s, Style::new().fg(c))),
            );
            spans.push(Span::styled(pct, pct_style));
            spans.push(Span::styled(tokens, theme::muted()));
            lines.push(Line::from(spans));
        }
        _ => lines.push(Line::from(Span::styled("ctx —", theme::faint()))),
    }

    // Line 4: cost and tokens, activity sparkline on the right.
    match &info.session {
        Some(s) => {
            let text = format!("{} · {} tok", fmt::cost(s.cost_usd), fmt::tokens(s.tokens.total()));
            let room = w.saturating_sub(text.chars().count() + 1);
            let spark_w = room.min(SPARK_MAX);
            let caption = if room > SPARK_CAPTION_ROOM { "tok/m " } else { "" };
            let pad = w.saturating_sub(text.chars().count() + caption.chars().count() + spark_w);
            let mut spans = vec![
                Span::styled(text, theme::muted()),
                Span::raw(" ".repeat(pad)),
                Span::styled(caption, theme::faint()),
            ];
            spans.extend(spark_spans(&s.tokens_per_minute, spark_w, accent));
            lines.push(Line::from(spans));
        }
        None => lines.push(Line::from(Span::styled("no session data yet", theme::faint()))),
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// A shell has no session: its card says whether it runs and where.
fn shell_lines(info: &Info, w: usize, compact: bool, project_style: Style) -> Vec<Line<'static>> {
    let t = theme::t();
    let (mark, state, style) = if info.exited {
        let code = info.exit_code.map(|c| format!(" (code {c})")).unwrap_or_default();
        let color = if info.exit_code.is_some_and(|c| c != 0) {
            t.bad
        } else {
            t.faint
        };
        ("○", format!("exited{code}"), Style::new().fg(color))
    } else {
        ("●", "running".to_string(), Style::new().fg(t.good))
    };
    if compact {
        let mut spans = vec![Span::styled(format!("{mark} "), style)];
        spans.extend(place_spans(info, w.saturating_sub(2), project_style));
        return vec![Line::from(spans)];
    }
    let place = if info.window_title.is_empty() {
        &info.cwd
    } else {
        &info.window_title
    };
    let second = if info.project_aside().is_some() {
        place_spans(info, w, project_style)
    } else {
        let project = clip(&info.project, w);
        let room = w.saturating_sub(project.chars().count() + 1);
        let mut spans = vec![Span::styled(project, project_style)];
        if room >= 4 && place != &info.project {
            spans.push(Span::styled(format!(" {}", clip_start(place, room)), theme::faint()));
        }
        spans
    };
    vec![
        Line::from(vec![
            Span::styled(format!("{mark} "), style),
            Span::styled(clip(&state, w.saturating_sub(2)), style),
        ]),
        Line::from(second),
    ]
}

/// The pane's name (or its project) in `w` cells, followed by the project in faint when a
/// name stands in for it and there is room.
fn place_spans(info: &Info, w: usize, style: Style) -> Vec<Span<'static>> {
    let name = clip(info.display_name(), w);
    let room = w.saturating_sub(name.chars().count() + 1);
    let mut spans = vec![Span::styled(name, style)];
    if let Some(project) = info.project_aside()
        && room >= 4
    {
        spans.push(Span::styled(format!(" {}", clip(project, room)), theme::faint()));
    }
    spans
}

/// `s` in `max` cells, cut at the start: the end of a path says more than its beginning.
fn clip_start(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        return s.to_string();
    }
    let tail: String = s.chars().skip(n + 1 - max.max(1)).collect();
    format!("…{tail}")
}

/// A status detail like `permission: Bash(npm run build) · waiting 2m10s` in `max` cells.
/// Trailing `· …` parts go first, then a leading `kind: ` label, and only then is the text
/// cut, so what the agent waits on stays whole as long as it can.
fn fit_detail(detail: &str, max: usize) -> String {
    let fits = |s: &str| s.chars().count() <= max;
    let mut parts: Vec<&str> = detail.split(" · ").collect();
    while parts.len() > 1 && !fits(&parts.join(" · ")) {
        parts.pop();
    }
    let mut text = parts.join(" · ");
    if !fits(&text)
        && let Some((_, rest)) = text.split_once(": ")
    {
        text = rest.to_string();
    }
    clip(&text, max)
}

/// The sparkline in its colours: filler and idle minutes faint, older minutes in the accent,
/// dimmed, and the current minute in bold.
fn spark_spans(values: &[u64], width: usize, accent: Color) -> Vec<Span<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let (bars, filler) = theme::spark(values, width);
    let recent = &values[values.len().saturating_sub(width)..];
    bars.chars()
        .enumerate()
        .map(|(i, ch)| {
            let idle = i < filler || recent[i - filler] == 0;
            let style = if idle {
                theme::faint()
            } else if i + 1 == width {
                Style::new().fg(accent).add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(accent).add_modifier(Modifier::DIM)
            };
            Span::styled(ch.to_string(), style)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use stalltop::model::{Activity, Agent, into_session};
    use std::path::Path;

    fn info(kind: Kind, focused: bool) -> Info {
        Info {
            number: 1,
            kind,
            project: "demo".into(),
            name: None,
            window_title: String::new(),
            cwd: "~/demo".into(),
            focused,
            exited: false,
            exit_code: None,
            session: None,
        }
    }

    fn draw(info: &Info, w: u16, h: u16, compact: bool) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| card(f, Rect::new(0, 0, w, h), info, compact, Utc::now(), 0))
            .unwrap();
        t.backend().to_string()
    }

    #[test]
    fn card_without_session_says_so() {
        let text = draw(&info(Kind::Claude, true), 32, 6, false);
        assert!(text.contains("1 claude"), "{text}");
        assert!(text.contains("starting…"), "{text}");
        assert!(text.contains("demo"), "{text}");
        assert!(text.contains("no session data yet"), "{text}");
    }

    #[test]
    fn compact_card_fits_one_line() {
        assert!(draw(&info(Kind::Gemini, false), 32, 3, true).contains("demo"));
    }

    #[test]
    fn shell_card_shows_running_and_project() {
        let text = draw(&info(Kind::Shell, false), 32, 4, false);
        assert!(text.contains("running"), "{text}");
        assert!(text.contains("demo"), "{text}");
        assert!(text.contains("~/demo"), "{text}");
        assert!(!text.contains("ctx"), "{text}");
    }

    #[test]
    fn an_exited_shell_shows_its_code() {
        let mut i = info(Kind::Shell, false);
        i.exited = true;
        i.exit_code = Some(2);
        let text = draw(&i, 32, 4, false);
        assert!(text.contains("exited (code 2)"), "{text}");
    }

    #[test]
    fn needs_you_detail_is_not_clipped() {
        let now = Utc::now();
        let act = Activity {
            model: Some("claude-opus-5-5".into()),
            ..Default::default()
        };
        let mut i = info(Kind::Claude, false);
        i.session = Some(into_session(
            Agent::Claude,
            "abc",
            Some(1),
            Path::new("/work/demo"),
            now,
            Status::NeedsYou {
                what: "Bash(npm run build)".into(),
                since: now,
            },
            &act,
            now,
        ));
        let text = draw(&i, 32, 6, false);
        assert!(text.contains("npm run build"), "{text}");
        let top = text.lines().next().unwrap();
        assert!(top.contains("opus-5-5"), "the model sits in the top border: {text}");
    }

    #[test]
    fn a_named_card_shows_the_name_then_the_project() {
        let mut i = info(Kind::Claude, false);
        i.name = Some("review".into());
        let text = draw(&i, 32, 6, false);
        assert!(text.contains("review demo"), "{text}");
        assert!(draw(&i, 32, 3, true).contains("review"), "compact too");
        let mut shell = info(Kind::Shell, false);
        shell.name = Some("logs".into());
        assert!(draw(&shell, 32, 4, false).contains("logs demo"));
    }

    #[test]
    fn details_drop_their_tail_before_being_cut() {
        assert_eq!(fit_detail("Bash(ls) · waiting 0m02s", 10), "Bash(ls)");
        assert_eq!(fit_detail("Bash(ls) · waiting 0m02s", 40), "Bash(ls) · waiting 0m02s");
        assert_eq!(fit_detail("a very long command line", 8), "a very …");
        assert_eq!(
            fit_detail("permission: Bash(npm run build) · waiting 0m02s", 26),
            "Bash(npm run build)"
        );
    }

    #[test]
    fn long_places_keep_their_end() {
        assert_eq!(clip_start("/tmp/a/work", 20), "/tmp/a/work");
        assert_eq!(clip_start("/tmp/a/work", 6), "…/work");
    }

    #[test]
    fn the_sparkline_has_a_fixed_width() {
        assert_eq!(spark_spans(&[1, 2, 3], 6, Color::Red).len(), 6);
        assert!(spark_spans(&[], 0, Color::Red).is_empty());
    }
}
