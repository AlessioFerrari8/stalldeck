//! The left column: one card per pane with status, context, cost and activity, and a note at
//! the bottom when the stats source has no process data.

use super::limits::dock_lines;
use super::{Frames, Info, card_block, theme};
use crate::limits::LimitsView;
use crate::model::{self as fmt, Agent, EventKind, Status, clip};
use chrono::{DateTime, FixedOffset, Utc};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

/// Narrowest and widest context gauge, in cells.
const GAUGE_MIN: usize = 4;
const GAUGE_MAX: usize = 22;
/// Widest sparkline: twelve minutes.
const SPARK_MAX: usize = 12;
/// Room the sparkline must have before it gets its `tok/m` caption.
const SPARK_CAPTION_ROOM: usize = 18;
/// What the last row says when no pane can be tied to its session (spec §4.6.8).
pub const NO_PROCESS_DATA: &str = "no process data on this system";

/// The limits dock's three forms, from the most rows to the fewest (spec §6.5.9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockForm {
    /// A title row, then each agent's own rows: Claude 2, Codex 2, Gemini 1.
    Full,
    /// One row per agent, its most-used window.
    PerAgent,
    /// One row for every agent.
    OneLine,
}

impl DockForm {
    /// Rows the form takes with the agent kinds `kinds` present.
    pub fn rows(self, kinds: &[Agent]) -> u16 {
        let kinds = distinct(kinds);
        match self {
            DockForm::Full => 1 + kinds.iter().map(|&a| agent_rows(a)).sum::<u16>(),
            DockForm::PerAgent => kinds.len() as u16,
            DockForm::OneLine => 1,
        }
    }
}

/// Rows of an agent in the full form: its five-hour and weekly windows, or Gemini's one quota.
pub(super) fn agent_rows(agent: Agent) -> u16 {
    match agent {
        Agent::Claude | Agent::Codex => 2,
        Agent::Gemini => 1,
    }
}

fn distinct(kinds: &[Agent]) -> Vec<Agent> {
    let mut kinds = kinds.to_vec();
    kinds.sort();
    kinds.dedup();
    kinds
}

/// The largest form of the dock that fits in the `free_rows` under the cards, with the agent
/// kinds `kinds` present; none without a row or without an agent.
pub fn dock_form(free_rows: u16, kinds: &[Agent]) -> Option<DockForm> {
    if kinds.is_empty() {
        return None;
    }
    [DockForm::Full, DockForm::PerAgent, DockForm::OneLine]
        .into_iter()
        .find(|form| form.rows(kinds) <= free_rows)
}

/// The dock's rect in the `stack` of cards (the sidebar less its note row): the rows its form
/// takes, at the bottom. `free_rows` are those under the last card, 0 when the `+N more` line
/// is drawn, so the dock never takes a card's row or that line's.
pub(super) fn dock_rect(stack: Rect, free_rows: u16, kinds: &[Agent]) -> Option<Rect> {
    let rows = dock_form(free_rows, kinds)?.rows(kinds);
    Some(Rect {
        y: stack.y + stack.height - rows,
        height: rows,
        ..stack
    })
}

/// Draws the cards, the `+N more` line, the note and, in `frames.dock`, the limits dock, with
/// times of day in `zone`.
#[allow(clippy::too_many_arguments)]
pub fn render(
    f: &mut Frame,
    _area: Rect,
    frames: &Frames,
    infos: &[Info],
    limits: &LimitsView,
    now: DateTime<Utc>,
    zone: FixedOffset,
    tick: u64,
) {
    if let Some(d) = frames.dock {
        dock(f, d, limits, now, zone);
    }
    for (i, rect, compact) in &frames.cards {
        card(f, *rect, &infos[*i], *compact, now, tick);
    }
    if let Some(n) = frames.note {
        let text = format!(" {}", clip(NO_PROCESS_DATA, (n.width as usize).saturating_sub(1)));
        f.render_widget(Paragraph::new(Span::styled(text, theme::faint())), n);
    }
    if let Some(s) = frames.sidebar {
        let shown = frames.cards.len();
        if shown < infos.len() {
            // The row above the note, when there is one.
            let y = s.y + s.height.saturating_sub(1 + u16::from(frames.note.is_some()));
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

/// The dock in its rect, whose height is the rows of its form: the 30 columns inside the
/// sidebar's sides, the first of them a blank margin (spec §6.5.9).
fn dock(f: &mut Frame, rect: Rect, limits: &LimitsView, now: DateTime<Utc>, zone: FixedOffset) {
    let kinds: Vec<Agent> = limits.agents.iter().map(|a| a.agent).collect();
    let Some(form) = dock_form(rect.height, &kinds) else {
        return;
    };
    let inner = Rect {
        x: rect.x + 1,
        width: rect.width.saturating_sub(2),
        ..rect
    };
    let lines: Vec<Line> = dock_lines(limits, form, now, zone, inner.width, theme::t())
        .into_iter()
        .map(|line| {
            Line::from(
                line.into_iter()
                    .map(|(s, style)| Span::styled(s, style))
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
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

    if info.kind.agent().is_none() {
        let lines = shell_lines(info, w, compact, project_style, tick);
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
    // Line 1: the status. Waiting on a person or on a limit says for how long, or until when;
    // what exactly it waits for goes on line 3.
    let status = match (info.status(), info.exited) {
        (_, true) => ("exited".to_string(), text_style),
        (Some(st @ Status::NeedsYou { since, .. }), _) => (
            format!("{} · waiting {}", st.label(), fmt::wait((now - *since).num_seconds())),
            mark_style,
        ),
        (Some(st @ Status::RateLimited { .. }), _) => (fmt::status_detail(st, now), mark_style),
        (Some(st), _) => (fmt::status_detail(st, now), text_style),
        (None, _) => ("starting…".to_string(), text_style),
    };
    lines.push(Line::from(vec![
        Span::styled(format!("{mark} "), mark_style),
        Span::styled(fit_detail(&status.0, w.saturating_sub(2)), status.1),
    ]));
    // Line 2: the name or project.
    lines.push(Line::from(place_spans(info, w, project_style)));
    // Line 3: what it is doing now.
    lines.push(doing_line(info, w, now, accent));

    // Line 4: context gauge.
    match (info.context_fraction(), info.session.as_ref()) {
        (Some(frac), Some(s)) => {
            // Once the deck has warned about it, the percentage says so.
            let alarm = info.context_alarm() > 0;
            let pct = if alarm {
                format!(" ⚠ {:.0}%", frac * 100.0)
            } else {
                format!(" {:>3.0}%", frac * 100.0)
            };
            let tokens = format!(" {}", fmt::tokens(s.context_tokens));
            let label_w = pct.chars().count() + tokens.chars().count();
            let bar = w.saturating_sub(label_w + 4).clamp(GAUGE_MIN, GAUGE_MAX);
            let pct_style = if alarm || frac >= theme::MARKS[1] {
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

    // Line 5: cost and tokens, activity sparkline on the right.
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

/// What the agent is doing, in `w` cells: the request it waits on (amber), else its latest
/// tool call with a glyph for the kind of tool, else how long it has been quiet.
fn doing_line(info: &Info, w: usize, now: DateTime<Utc>, accent: Color) -> Line<'static> {
    let t = theme::t();
    let Some(s) = &info.session else {
        return Line::from(Span::styled(clip("  waiting for a session", w), theme::faint()));
    };
    if let (Status::NeedsYou { what, .. }, false) = (&s.status, info.exited) {
        return Line::from(vec![
            Span::raw("  "),
            Span::styled(fit_detail(what, w.saturating_sub(2)), Style::new().fg(t.warn)),
        ]);
    }
    let tool = s
        .recent_events
        .iter()
        .rev()
        .find(|e| e.kind == EventKind::Tool)
        .map(|e| e.text.as_str())
        .or(s.last_tool.as_deref());
    match tool {
        Some(text) => {
            let name = text.split_whitespace().next().unwrap_or("");
            vec![
                Span::styled(format!("{} ", theme::tool_glyph(name)), Style::new().fg(accent)),
                Span::styled(clip(text, w.saturating_sub(2)), theme::muted()),
            ]
            .into()
        }
        None if matches!(s.status, Status::Working { .. }) => Line::from(Span::styled("  thinking…", theme::faint())),
        None => {
            let quiet = fmt::age((now - s.last_activity).num_seconds());
            Line::from(Span::styled(clip(&format!("  idle since {quiet}"), w), theme::faint()))
        }
    }
}

/// A shell or an agent nothing is read of has no session: its card says whether it runs, or works, and where.
fn shell_lines(info: &Info, w: usize, compact: bool, project_style: Style, tick: u64) -> Vec<Line<'static>> {
    let t = theme::t();
    let (mark, state, style) = if info.exited {
        let code = info.exit_code.map(|c| format!(" (code {c})")).unwrap_or_default();
        let color = if info.exit_code.is_some_and(|c| c != 0) {
            t.bad
        } else {
            t.faint
        };
        ("○", format!("exited{code}"), Style::new().fg(color))
    } else if let Some(status) = info.status() {
        let (mark, style) = theme::status_mark(status, tick);
        (mark, status.label().to_string(), style)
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
pub(super) fn clip_start(s: &str, max: usize) -> String {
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
    use crate::model::{Agent, Event, Session, TokenUsage};
    use crate::pty::Kind;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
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
            pid: None,
            session: None,
            ctx_level: 0,
            busy: None,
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
        let text = draw(&info(Kind::Claude, true), 32, 7, false);
        assert!(text.contains("1 claude"), "{text}");
        assert!(text.contains("starting…"), "{text}");
        assert!(text.contains("demo"), "{text}");
        assert!(text.contains("no session data yet"), "{text}");
    }

    #[test]
    fn a_card_of_opencode_says_whether_it_is_working_and_where() {
        for (busy, state) in [(true, "working"), (false, "idle")] {
            let mut i = info(Kind::Opencode, false);
            i.busy = Some(busy);
            let text = draw(&i, 32, 4, false);
            assert!(text.contains("1 opencode") && text.contains(state), "{text}");
            assert!(text.contains("demo"), "{text}");
            assert!(!text.contains("starting"), "{text}");
        }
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
        let mut i = info(Kind::Claude, false);
        let status = Status::NeedsYou {
            what: "Bash(npm run build)".into(),
            since: now,
        };
        let mut s = Session::new(Agent::Claude, "abc", Path::new("/work/demo"), now, status);
        s.model = Some("claude-opus-5-5".into());
        i.session = Some(s);
        let text = draw(&i, 32, 7, false);
        assert!(text.contains("npm run build"), "{text}");
        assert!(text.contains("needs you · waiting"), "{text}");
        let top = text.lines().next().unwrap();
        assert!(top.contains("opus-5-5"), "the model sits in the top border: {text}");
    }

    #[test]
    fn a_named_card_shows_the_name_then_the_project() {
        let mut i = info(Kind::Claude, false);
        i.name = Some("review".into());
        let text = draw(&i, 32, 7, false);
        assert!(text.contains("review demo"), "{text}");
        assert!(draw(&i, 32, 3, true).contains("review"), "compact too");
        let mut shell = info(Kind::Shell, false);
        shell.name = Some("logs".into());
        assert!(draw(&shell, 32, 4, false).contains("logs demo"));
    }

    /// A Claude card whose session started five minutes ago, then went through `edit`.
    fn claude_info(status: Status, edit: impl FnOnce(&mut Session)) -> Info {
        let started = Utc::now() - chrono::Duration::minutes(5);
        let mut s = Session::new(Agent::Claude, "abc", Path::new("/work/demo"), started, status);
        edit(&mut s);
        let mut i = info(Kind::Claude, false);
        i.session = Some(s);
        i
    }

    #[test]
    fn doing_now_shows_the_latest_tool_or_how_long_it_is_quiet() {
        let now = Utc::now();
        let busy = claude_info(Status::Working { quiet_secs: 0 }, |s| {
            s.last_activity = now;
            s.recent_events = vec![
                Event {
                    at: now,
                    kind: EventKind::Tool,
                    text: "Bash cargo test".into(),
                },
                Event {
                    at: now,
                    kind: EventKind::Reply,
                    text: "All green.".into(),
                },
            ];
        });
        let text = draw(&busy, 32, 7, false);
        assert!(text.contains("$ Bash cargo test"), "{text}");

        let quiet = claude_info(Status::Idle, |s| s.last_activity = now - chrono::Duration::minutes(3));
        let text = draw(&quiet, 32, 7, false);
        assert!(text.contains("idle since 3m"), "{text}");
    }

    #[test]
    fn a_context_the_deck_warned_about_is_flagged() {
        // One unpriced message of 180k tokens, just now.
        let mut i = claude_info(Status::Idle, |s| {
            s.last_activity = Utc::now();
            s.tokens = TokenUsage {
                input: 180_000,
                ..Default::default()
            };
            s.cost_usd = None;
            s.context_tokens = 180_000;
            s.tokens_per_minute[59] = 180_000;
        });
        let text = draw(&i, 32, 7, false);
        assert!(text.contains("⚠ 90%"), "the fraction alone is enough: {text}");
        i.ctx_level = 1;
        i.session.as_mut().unwrap().context_tokens = 160_000;
        let text = draw(&i, 32, 7, false);
        assert!(text.contains("⚠ 80%"), "the deck's level holds above 75 %: {text}");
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
    fn dock_form_ladder() {
        let three = [Agent::Claude, Agent::Codex, Agent::Gemini];
        let ladder: Vec<_> = [6, 5, 3, 2, 1, 0].iter().map(|&rows| dock_form(rows, &three)).collect();
        assert_eq!(
            ladder,
            [
                Some(DockForm::Full),
                Some(DockForm::PerAgent),
                Some(DockForm::PerAgent),
                Some(DockForm::OneLine),
                Some(DockForm::OneLine),
                None,
            ]
        );
        assert_eq!(dock_form(28, &[]), None, "no agent pane, no dock");
        assert_eq!(dock_form(2, &[Agent::Gemini]), Some(DockForm::Full));
        assert_eq!(dock_form(1, &[Agent::Gemini]), Some(DockForm::PerAgent));
    }

    #[test]
    fn the_sparkline_has_a_fixed_width() {
        assert_eq!(spark_spans(&[1, 2, 3], 6, Color::Red).len(), 6);
        assert!(spark_spans(&[], 0, Color::Red).is_empty());
    }
}
