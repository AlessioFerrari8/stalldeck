//! The left column: the panes with what each is doing, the way to a new one, and the limits under them.

use super::limits::dock_lines;
use super::{Frames, Info, cells, clip, theme};
use crate::app::Deck;
use crate::model::{self as fmt, EventKind, Status};
use chrono::{DateTime, FixedOffset, Utc};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

/// What the last row says when no pane can be tied to its session (spec §4.6.8).
pub const NO_PROCESS_DATA: &str = "no process data on this system";
/// The column of the marks. The one before it has the bar of the focused entry.
const INDENT: usize = 1;

/// Draws the list in the places that `frames` gives, with times of day in `zone`.
pub fn render(f: &mut Frame, frames: &Frames, infos: &[Info], deck: &Deck, now: DateTime<Utc>, zone: FixedOffset) {
    let Some(list) = frames.sidebar else { return };
    let head = Rect {
        height: list.height.min(1),
        ..list
    };
    f.render_widget(head_line(deck, list.width.into()), head);
    for (i, rect) in &frames.entries {
        let lines = entry_lines(&infos[*i], usize::from(rect.width), rect.height < 2, now, zone);
        f.render_widget(Paragraph::new(lines), *rect);
    }
    if let Some(row) = frames.more {
        let seen = |i: usize| frames.entries.iter().any(|(shown, _)| *shown == i);
        let hidden = infos.iter().enumerate().filter(|(i, _)| !seen(*i));
        let waiting = hidden.clone().filter(|(_, info)| info.needs_you()).count();
        let mut line = Line::from(Span::styled(format!("   {} more", hidden.count()), theme::muted()));
        if waiting > 0 {
            line.push_span(Span::styled(
                format!("  {}", waits(waiting)),
                theme::loud(theme::t().warn),
            ));
        }
        f.render_widget(line, row);
    }
    if let Some(row) = frames.new {
        let new = [
            Span::styled(" + ", Style::new().fg(theme::t().accent)),
            Span::raw("New agent"),
        ];
        f.render_widget(Line::from(new.to_vec()), row);
    }
    if let Some(dock) = frames.dock {
        limits(f, dock, deck, now, zone);
    }
    if let Some(row) = frames.note {
        let note = clip(NO_PROCESS_DATA, usize::from(row.width).saturating_sub(INDENT));
        f.render_widget(Line::from(Span::styled(format!(" {note}"), theme::muted())), row);
    }
}

/// `! 2 need you`, of panes that are not to be seen.
pub(super) fn waits(panes: usize) -> String {
    let verb = if panes == 1 { "needs" } else { "need" };
    format!("! {panes} {verb} you")
}

/// `StallDeck` and what all sessions so far have cost, once there was one.
fn head_line(deck: &Deck, width: usize) -> Line<'static> {
    let cost = (!deck.remote.ledger.is_empty()).then(|| fmt::cost(Some(deck.remote.totals().0)));
    let right = Span::styled(cost.unwrap_or_default(), theme::muted());
    between(
        vec![Span::raw(" "), Span::styled("StallDeck", theme::bold())],
        right,
        width,
    )
}

/// `left`, and `right` at the end of a row of `width` cells whose last one stays blank.
fn between(mut left: Vec<Span<'static>>, right: Span<'static>, width: usize) -> Line<'static> {
    let used = left.iter().map(Span::width).sum::<usize>() + right.width() + 1;
    left.push(Span::raw(" ".repeat(width.saturating_sub(used))));
    left.push(right);
    Line::from(left)
}

/// The entry of a pane in `width` cells: its mark and name with its kind, then what it is doing with how full its
/// context is. With one row for it (`short`), its mark and name with the context.
fn entry_lines(info: &Info, width: usize, short: bool, now: DateTime<Utc>, zone: FixedOffset) -> Vec<Line<'static>> {
    let bar = || {
        let bar = if info.focused { "▌" } else { " " };
        Span::styled(bar, Style::new().fg(theme::t().accent))
    };
    let (mark, style) = info.mark();
    let (context, how_full) = info.context().unwrap_or_default();
    let context = Span::styled(context, how_full);
    let kind = Span::styled(info.label(), theme::muted());
    // The bar, the mark and the blank after it; the blank before what is on the right, and the one after it.
    let room = |right: &Span| width.saturating_sub(INDENT + 2 + right.width() + 2);
    let name_style = if info.focused { theme::bold() } else { Style::new() };
    let first = |right: Span<'static>| {
        let digit = info.digit();
        let name = clip(info.display_name(), room(&right).saturating_sub(cells(&digit)));
        let left = vec![
            bar(),
            Span::styled(mark, style),
            Span::raw(" "),
            Span::styled(digit, theme::muted()),
            Span::styled(name, name_style),
        ];
        between(left, right, width)
    };
    if short {
        return vec![first(context)];
    }
    let mut second = vec![bar(), Span::raw("  ")];
    second.extend(doing(info, room(&context), now, zone));
    vec![first(kind), between(second, context, width)]
}

/// What the program is doing, in `width` cells: the request it waits with, the tool it uses, or its state. Of one
/// that runs and of which no more than that is known, the window title it has set, if it has.
fn doing(info: &Info, width: usize, now: DateTime<Utc>, zone: FixedOffset) -> Vec<Span<'static>> {
    /// Fewer cells of a request say nothing.
    const REQUEST_MIN: usize = 5;
    let state = clip(&info.state(now, zone), width);
    let left = width.saturating_sub(cells(&state) + 2);
    match info.status().filter(|_| !info.exited) {
        Some(Status::NeedsYou { what, .. }) => {
            let mut spans = vec![Span::styled(state, theme::loud(theme::t().warn))];
            if left >= REQUEST_MIN {
                let what = clip(request(what), left);
                spans.push(Span::styled(format!("  {what}"), theme::muted()));
            }
            spans
        }
        Some(status @ Status::Working { .. }) if !status.is_quiet() => {
            vec![Span::styled(clip(tool(info).unwrap_or(&state), width), theme::muted())]
        }
        None if !info.exited && !info.window_title.is_empty() => {
            vec![Span::styled(clip(&info.window_title, width), theme::muted())]
        }
        _ => vec![Span::styled(state, state_style(info))],
    }
}

/// The colour of a state in words: only what somebody has to deal with has one.
pub(super) fn state_style(info: &Info) -> Style {
    let rests = matches!(info.status(), Some(Status::Idle | Status::Dead { .. }) | None);
    let quiet = !info.exited && !info.finished && rests;
    let working = !info.exited
        && info
            .status()
            .is_some_and(|s| matches!(s, Status::Working { .. }) && !s.is_quiet());
    if quiet || working {
        theme::muted()
    } else {
        info.mark().1
    }
}

/// What a request is about: `Bash(npm test)` of `permission: Bash(npm test)`.
fn request(what: &str) -> &str {
    what.strip_prefix("permission: ").unwrap_or(what)
}

/// The latest tool call of the session.
fn tool(info: &Info) -> Option<&str> {
    let session = info.session.as_ref()?;
    let mut events = session.recent_events.iter().rev();
    let latest = events.find(|e| e.kind == EventKind::Tool).map(|e| e.text.as_str());
    latest.or(session.last_tool.as_deref())
}

/// The limits on the last rows of `room`, with a blank one above them.
fn limits(f: &mut Frame, room: Rect, deck: &Deck, now: DateTime<Utc>, zone: FixedOffset) {
    let rows = room.height.saturating_sub(1);
    // Within the margins of the entries.
    let width = room.width.saturating_sub(2);
    let lines = dock_lines(
        &deck.remote.limits_at(now),
        rows.into(),
        now,
        zone,
        width.into(),
        theme::t(),
    );
    let height = lines.len() as u16;
    let place = Rect {
        x: room.x + 1,
        y: room.bottom() - height,
        width,
        height,
    };
    f.render_widget(Paragraph::new(lines), place);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Agent, Event, Session};
    use crate::pty::Kind;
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
            command: None,
            ends: [None, None, None],
            marked: false,
            reported: None,
            failed: false,
            finished: false,
        }
    }

    fn claude(status: Status, edit: impl FnOnce(&mut Session)) -> Info {
        let mut s = Session::new(Agent::Claude, "abc", Path::new("/work/demo"), Utc::now(), status);
        s.model = Some("claude-opus-4-6".into());
        edit(&mut s);
        Info {
            session: Some(s),
            ..info(Kind::Claude, false)
        }
    }

    fn rows(info: &Info, width: usize, short: bool) -> Vec<String> {
        let lines = entry_lines(info, width, short, Utc::now(), FixedOffset::east_opt(0).unwrap());
        lines.iter().map(Line::to_string).collect()
    }

    #[test]
    fn an_entry_has_its_name_and_kind_and_then_what_it_does_and_its_context() {
        let mut busy = claude(Status::Working { quiet_secs: 0 }, |s| {
            s.context_tokens = 44_000;
            let event = |kind, text: &str| Event {
                at: Utc::now(),
                kind,
                text: text.into(),
            };
            s.recent_events = vec![
                event(EventKind::Tool, "Read server.rs"),
                event(EventKind::Reply, "I see."),
            ];
        });
        busy.focused = true;
        assert_eq!(
            rows(&busy, 25, false),
            ["▌● 1 demo         claude", "▌  Read server.rs    22%"]
        );
        assert_eq!(rows(&busy, 25, true), ["▌● 1 demo            22%"]);
        busy.focused = false;
        assert!(rows(&busy, 25, false).iter().all(|row| row.starts_with(' ')));
        busy.session.as_mut().unwrap().recent_events.clear();
        assert_eq!(rows(&busy, 25, false)[1], "   working           22%");
    }

    #[test]
    fn every_state_has_a_word_and_a_mark() {
        let exited = |code| Info {
            exited: true,
            exit_code: code,
            ..info(Kind::Shell, false)
        };
        let printing = |busy| Info {
            busy: Some(busy),
            ..info(Kind::Opencode, false)
        };
        let waits = Status::NeedsYou {
            what: "permission: Bash(npm test)".into(),
            since: Utc::now(),
        };
        for (info, mark, word) in [
            (info(Kind::Shell, false), "•", "running"),
            (exited(Some(1)), "×", "exited (1)"),
            (exited(None), "×", "exited"),
            (printing(true), "●", "working"),
            (printing(false), "○", "idle"),
            (claude(Status::Idle, |_| {}), "○", "idle"),
            (claude(Status::Working { quiet_secs: 420 }, |_| {}), "◐", "quiet for 7m"),
            (claude(waits, |_| {}), "!", "needs you  Bash(npm…"),
        ] {
            let rows = rows(&info, 25, false);
            assert!(rows[0].starts_with(&format!(" {mark} 1 demo ")), "{rows:?}");
            assert_eq!(rows[1].trim(), word, "{rows:?}");
        }
    }

    #[test]
    fn a_limit_says_until_when() {
        let limited = |reset_at| {
            let kind = "session".into();
            let info = claude(Status::RateLimited { kind, reset_at }, |_| {});
            let now = "2026-12-15T08:00:00Z".parse().unwrap();
            info.state(now, FixedOffset::east_opt(3600).unwrap())
        };
        assert_eq!(limited("2026-12-15T12:30:00Z".parse().ok()), "limited until 13:30");
        assert_eq!(limited("2026-12-15T07:30:00Z".parse().ok()), "limited");
        assert_eq!(limited(None), "limited");
    }

    #[test]
    fn an_entry_has_the_number_that_goes_to_its_pane() {
        let at = |number, short| {
            let shell = Info {
                number,
                ..info(Kind::Shell, false)
            };
            rows(&shell, 25, short)[0].clone()
        };
        assert!(at(9, false).starts_with(" • 9 demo "), "{}", at(9, false));
        assert!(at(9, true).starts_with(" • 9 demo "), "{}", at(9, true));
        assert!(
            at(10, false).starts_with(" • demo "),
            "no key goes there: {}",
            at(10, false)
        );
    }

    #[test]
    fn the_window_title_tells_apart_programs_of_which_nothing_else_is_known() {
        let titled = |title: &str, exited| Info {
            window_title: title.into(),
            exited,
            ..info(Kind::Shell, false)
        };
        assert_eq!(rows(&titled("npm run dev", false), 25, false)[1].trim(), "npm run dev");
        let long = &rows(&titled(&"x".repeat(60), false), 25, false)[1];
        assert!(long.chars().count() <= 25 && long.contains('…'), "{long}");
        assert_eq!(rows(&titled("npm run dev", true), 25, false)[1].trim(), "exited");
        let mut busy = claude(Status::Idle, |_| {});
        busy.window_title = "Claude Code".into();
        assert_eq!(rows(&busy, 25, false)[1].trim_start().split(' ').next(), Some("idle"));
    }

    #[test]
    fn what_does_not_fit_is_cut_and_the_right_stays() {
        let mut long = info(Kind::Opencode, false);
        long.name = Some("a-very-long-project-name".into());
        assert_eq!(rows(&long, 25, false)[0], " • 1 a-very-lo… opencode");
        for width in 0..12 {
            // Nothing panics, however narrow it is.
            rows(&long, width, false);
            rows(&long, width, true);
        }
    }

    #[test]
    fn a_context_the_deck_warned_about_is_red() {
        let mut i = claude(Status::Idle, |s| s.context_tokens = 160_000);
        let red = theme::loud(theme::t().bad);
        assert_eq!(i.context(), Some(("80%".into(), Style::new().fg(theme::t().warn))));
        i.ctx_level = 1;
        assert_eq!(
            i.context(),
            Some(("80%".into(), red)),
            "the deck's level holds above 75 %"
        );
        let full = claude(Status::Idle, |s| s.context_tokens = 180_000);
        assert_eq!(
            full.context(),
            Some(("90%".into(), red)),
            "the fraction alone is enough"
        );
    }

    #[test]
    fn long_places_keep_their_end() {
        assert_eq!(clip_start("/tmp/a/work", 20), "/tmp/a/work");
        assert_eq!(clip_start("/tmp/a/work", 6), "…/work");
    }
}
