//! Dialogs on top of the panes: new pane, rename, costs, the alert log, the inspector, help, and the
//! empty state.

use super::sidebar::clip_start;
use super::{Info, clip, theme};
use crate::app::{self, Deck, Ending, Mode};
use crate::hub::LogLevel;
use crate::model::{self as fmt, EventKind, Session};
use crate::platform;
use crate::proto::{Leftover, PaneId, WireLeftoverEnd};
use crate::pty::Kind;
use chrono::{DateTime, Local, Utc};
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

/// The key that starts `kind` in the new pane dialog.
fn kind_key(kind: Kind) -> &'static str {
    match kind {
        Kind::Claude => "c",
        Kind::Gemini => "g",
        Kind::Codex => "x",
        Kind::Agy => "a",
        Kind::Opencode => "o",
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
            Span::styled(format!("● {:<8}", kind.label()), theme::faint()),
        ]);
    }
    Line::from(vec![
        key(kind_key(kind)),
        Span::raw("  "),
        Span::styled("●", Style::new().fg(theme::accent(kind))),
        Span::styled(format!(" {:<8}", kind.label()), Style::new().fg(t.ink)),
    ])
}

/// Fades everything under a dialog but `keep`, so the dialog is what the eye finds. Text
/// turns faint, and coloured labels (a focused tab, a pane title, `NEEDS YOU`) lose their
/// background to the background tone and their reverse video, so no bright block is left to
/// compete with the dialog.
fn dim_backdrop(buf: &mut Buffer, area: Rect, keep: Rect) {
    let t = theme::t();
    let area = area.intersection(buf.area);
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            if keep.contains(ratatui::layout::Position::new(x, y)) {
                continue;
            }
            let cell = &mut buf[(x, y)];
            cell.set_fg(t.faint);
            if cell.bg != Color::Reset {
                cell.set_bg(t.surface);
            }
            cell.modifier.remove(Modifier::REVERSED);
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

/// Draws the open dialog, if any, over `area`, fading what is under it except `keep` (the
/// footer, which lists the dialog's keys; a dialog that needs its row still covers it).
pub fn render(f: &mut Frame, area: Rect, keep: Rect, deck: &Deck, infos: &[Info], now: DateTime<Utc>) {
    if !matches!(deck.mode, Mode::Normal | Mode::Prefix | Mode::Scroll) {
        dim_backdrop(f.buffer_mut(), area, keep);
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
            let inner = dialog(f, area, 28, lines.len() as u16, t.surface_hi, "new pane");
            f.render_widget(Paragraph::new(lines), inner);
        }
        Mode::NewDir {
            kind,
            input,
            cands,
            sel,
            recent,
        } => {
            let w = 60.min(area.width.saturating_sub(8)).max(26);
            let mut lines = vec![input_line("start in  ", input, w, theme::accent(*kind))];
            let home = platform::home_dir(&platform::process_env);
            // What Tab or ↑↓ offered; before either, the recent directories ↑ would give.
            let (heading, shown, sel) = if cands.is_empty() {
                let recent: Vec<String> = deck
                    .recent_dirs()
                    .iter()
                    .map(|d| super::tilde(d, home.as_deref()))
                    .collect();
                ("recent", recent, None)
            } else if *recent {
                let shown = cands
                    .iter()
                    .map(|c| super::tilde(std::path::Path::new(c), home.as_deref()))
                    .collect();
                ("recent", shown, *sel)
            } else {
                ("matches", cands.clone(), *sel)
            };
            lines.extend(choice_lines(heading, &shown, sel, w as usize));
            lines.push(Line::raw(""));
            lines.push(Line::from(vec![
                key("Tab"),
                Span::styled(" complete  ", theme::muted()),
                key("↑↓"),
                Span::styled(" recent  ", theme::muted()),
                key("Enter"),
                Span::styled(" start  ", theme::muted()),
                key("Esc"),
                Span::styled(" cancel", theme::muted()),
            ]));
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
            let (accent, about, title) = match deck.renamed() {
                Some((i, pane)) => {
                    let project = crate::model::project_name(&pane.cwd);
                    let about = format!("empty shows the project, {project}");
                    (theme::accent(pane.kind), about, format!("rename {}", i + 1))
                }
                // Closed by another client while the name is typed, which must not go to a program instead.
                None => (t.surface_hi, "that pane is closed".into(), "rename".into()),
            };
            let w = 44.min(area.width.saturating_sub(8)).max(26);
            let lines = vec![
                input_line("name  ", input, w, accent),
                Line::from(Span::styled(about, theme::faint())),
                Line::raw(""),
                Line::from(vec![
                    key("Enter"),
                    Span::styled(" saves   ", theme::muted()),
                    key("Esc"),
                    Span::styled(" cancels", theme::muted()),
                ]),
            ];
            let inner = dialog(f, area, w, lines.len() as u16, accent, &title);
            f.render_widget(Paragraph::new(lines), inner);
        }
        Mode::SaveLayout { input } => {
            let w = 52.min(area.width.saturating_sub(8)).max(26);
            let home = platform::home_dir(&platform::process_env);
            let place = match &deck.remote.layouts_dir {
                // The end of a long path says more than its start.
                Some(d) => format!("in {}", clip_start(&super::tilde(d, home.as_deref()), w as usize - 3)),
                None => format!("nowhere: {}", platform::config_dir_missing()),
            };
            let name = if input.trim().is_empty() { "NAME" } else { input.trim() };
            let lines = vec![
                input_line("name  ", input, w, t.brand),
                Line::from(Span::styled(clip(&place, w as usize), theme::faint())),
                Line::from(Span::styled(
                    clip(&format!("open it again with stalldeck -l {name}"), w as usize),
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
            let inner = dialog(f, area, w, lines.len() as u16, t.brand, "save layout");
            f.render_widget(Paragraph::new(lines), inner);
        }
        Mode::Costs => costs(f, area, deck),
        Mode::Log { sel } => log(f, area, deck, *sel),
        Mode::Inspect => {
            if let Some(info) = infos.get(deck.focus) {
                inspect(f, area, info, now);
            }
        }
        Mode::Leftovers { left, listed, ending } => leftovers(f, area, left, *listed, ending),
        Mode::Help => help(f, area, deck),
        Mode::Close { pane, .. } => close(f, area, infos, deck, *pane),
        _ => {}
    }
}

/// Asks before `pane`'s program is ended.
fn close(f: &mut Frame, area: Rect, infos: &[Info], deck: &Deck, pane: PaneId) {
    let t = theme::t();
    let Some(info) = deck
        .remote
        .panes
        .iter()
        .position(|p| p.state.id == pane)
        .and_then(|i| infos.get(i))
    else {
        return;
    };
    let ask = format!("close {} {}?", info.number, info.kind.label());
    let lines = vec![
        Line::from(Span::styled(ask, theme::bold())),
        Line::from(Span::styled(
            "its program is still running and ends with it",
            theme::muted(),
        )),
        Line::raw(""),
        Line::from(vec![
            key("y"),
            Span::styled(" closes it   any other key keeps it", theme::muted()),
        ]),
    ];
    let width = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let inner = dialog(f, area, width, lines.len() as u16, t.warn, "close pane");
    f.render_widget(Paragraph::new(lines), inner);
}

/// How many choices the new pane dialog lists under its input.
const CHOICES: usize = 6;

/// The choices under an input: a heading with how many there are, then at most `CHOICES`,
/// faint, the selected one on `surface_hi` with a `›`. The window follows the selection, and
/// the rows are always there, empty or not, so the dialog keeps its size while it is used.
fn choice_lines(heading: &str, items: &[String], sel: Option<usize>, w: usize) -> Vec<Line<'static>> {
    let t = theme::t();
    let first = sel.map_or(0, |s| s.saturating_sub(CHOICES - 1));
    let count = match items.len() {
        0 => "none".to_string(),
        n if n > CHOICES => format!("{}–{} of {n}", first + 1, (first + CHOICES).min(n)),
        n => n.to_string(),
    };
    let mut lines = vec![Line::from(vec![
        Span::styled(heading.to_string(), theme::muted().add_modifier(Modifier::BOLD)),
        Span::styled(format!(" · {count}"), theme::faint()),
    ])];
    lines.extend(items.iter().enumerate().skip(first).take(CHOICES).map(|(i, item)| {
        let text = format!("  {}", clip_start(item, w.saturating_sub(3)));
        if Some(i) == sel {
            let pad = " ".repeat(w.saturating_sub(text.chars().count()));
            Line::from(vec![
                Span::styled("›", Style::new().fg(t.brand)),
                Span::styled(text[1..].to_string() + &pad, theme::bold()),
            ])
            .patch_style(Style::new().bg(t.surface_hi))
        } else {
            Line::from(Span::styled(text, theme::faint()))
        }
    }));
    lines.resize(CHOICES + 1, Line::raw(""));
    lines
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

/// How many of the `programs` left running the dialog lists on a screen of `area`: all of them, or as many as
/// fit with a line under them that counts the others.
pub(super) fn leftovers_listed(area: Rect, programs: usize) -> usize {
    // The borders, the heading, a blank above and below the list, and the line of the keys.
    let room = usize::from(area.height.saturating_sub(6));
    if programs <= room {
        programs
    } else {
        room.saturating_sub(1)
    }
}

/// The programs a daemon that is gone has left running, each with what became of it once that is known.
fn leftovers(f: &mut Frame, area: Rect, left: &[Leftover], listed: usize, ending: &Ending) {
    let t = theme::t();
    let ended: &[(u32, WireLeftoverEnd)] = match ending {
        Ending::Answered(ended) => ended,
        _ => &[],
    };
    let found = "A daemon that is gone left these running:";
    let (heading, keys) = match ending {
        // What is not listed is not ended.
        Ending::Offered if listed == 0 => (found, "make the window taller to end them"),
        Ending::Offered => (found, "y ends them · any other key leaves them"),
        Ending::Sent => (found, "ending them…"),
        Ending::Answered(_) => ("What became of them:", "any key closes"),
    };
    let digits = left.iter().map(|l| l.pid.to_string().len()).max().unwrap_or(1);
    let room = usize::from(area.width.saturating_sub(8)).clamp(1, 96);
    let mut lines = vec![Line::from(Span::styled(heading, theme::muted())), Line::raw("")];
    for program in left.iter().take(listed) {
        let outcome = ended.iter().find(|(pid, _)| *pid == program.pid);
        let text = match outcome {
            Some(&(_, end)) => format!("{} · {}", app::outcome(end), program.command),
            None => program.command.clone(),
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{:>digits$}  ", program.pid), theme::bold()),
            Span::styled(clip(&text, room.saturating_sub(digits + 2)), Style::new().fg(t.ink)),
        ]));
    }
    let more = left.len().saturating_sub(listed);
    if more > 0 {
        let text = format!("and {more} more that do not fit: ask again after these");
        lines.push(Line::from(Span::styled(text, theme::faint())));
    }
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(keys, theme::faint())));
    let width = lines.iter().map(Line::width).max().unwrap_or(0).min(room) as u16;
    let inner = dialog(f, area, width, lines.len() as u16, t.warn, "left running");
    f.render_widget(Paragraph::new(lines), inner);
}

/// The ledger as a table: one row per session seen since the deck started, closed panes
/// included, then the total.
fn costs(f: &mut Frame, area: Rect, deck: &Deck) {
    let t = theme::t();
    let entries = deck.remote.ledger_rows();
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
        let (cost, tokens) = deck.remote.totals();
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

/// The colour of a log level's dot.
fn level_color(level: LogLevel) -> Color {
    let t = theme::t();
    match level {
        LogLevel::Info => t.good,
        LogLevel::Warn => t.warn,
        LogLevel::Bad => t.bad,
    }
}

/// The alert log, newest first: `HH:MM:SS ● title  body`, the selected row highlighted, and
/// the keys under it.
fn log(f: &mut Frame, area: Rect, deck: &Deck, sel: usize) {
    let t = theme::t();
    // The box is at most 90×20; the dialog adds the border and the padding around the content.
    let w = 90.min(area.width.saturating_sub(4)).saturating_sub(4).max(20) as usize;
    let h = 20.min(area.height.saturating_sub(4)).saturating_sub(4).max(3) as usize;
    // The list grows with the log up to the room there is, under it a gap and the keys.
    let rows = (h - 2).min(deck.remote.log.len().max(1));
    let mut lines = Vec::new();
    if deck.remote.log.is_empty() {
        lines.push(Line::from(Span::styled("nothing yet", theme::muted())));
    }
    let first = sel.saturating_sub(rows - 1);
    for i in first..deck.remote.log.len().min(first + rows) {
        let Some(e) = deck.remote.log_entry(i) else { break };
        let head = format!("{} ", e.at.format("%H:%M:%S"));
        let room = w.saturating_sub(head.chars().count() + 2);
        let title = clip(&e.title, room);
        let body_room = room.saturating_sub(title.chars().count() + 2);
        let body = if body_room >= 4 {
            format!("  {}", clip(&e.body, body_room))
        } else {
            String::new()
        };
        let used = head.chars().count() + 2 + title.chars().count() + body.chars().count();
        let mut line = Line::from(vec![
            Span::styled(head, theme::faint()),
            Span::styled("● ", Style::new().fg(level_color(e.level))),
            Span::styled(title, theme::bold()),
            Span::styled(body, theme::muted()),
            Span::raw(" ".repeat(w.saturating_sub(used))),
        ]);
        if i == sel {
            line = line.patch_style(Style::new().bg(t.surface_hi));
        }
        lines.push(line);
    }
    while lines.len() < rows {
        lines.push(Line::raw(""));
    }
    lines.push(Line::raw(""));
    lines.push(Line::from(vec![
        key("↑↓"),
        Span::styled(" move   ", theme::muted()),
        key("⏎"),
        Span::styled(" go to the pane   ", theme::muted()),
        key("Esc"),
        Span::styled(" close", theme::muted()),
    ]));
    let title = format!("alerts · {}", deck.remote.log.len());
    let inner = dialog(f, area, w as u16, lines.len() as u16, t.warn, &title);
    f.render_widget(Paragraph::new(lines), inner);
}

/// A section heading of the inspector.
fn heading(s: &str) -> Line<'static> {
    Line::from(Span::styled(s.to_string(), theme::muted().add_modifier(Modifier::BOLD)))
}

/// `label` in a column of its own, then `value`.
fn field(label: &str, value: String) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!(" {label:<14}"), theme::faint()),
        Span::styled(value, Style::new().fg(theme::t().ink)),
    ])
}

/// Everything known about the focused pane: its session, tokens by kind, the tools it used,
/// the files it wrote, its latest events and an hour of activity. Two columns when there is
/// room; on a short screen the end of each column is cut.
fn inspect(f: &mut Frame, area: Rect, info: &Info, now: DateTime<Utc>) {
    let w = 100.min(area.width.saturating_sub(4)).saturating_sub(4).max(20) as usize;
    let h = 30.min(area.height.saturating_sub(4)).saturating_sub(4).max(3) as usize;
    let accent = theme::accent(info.kind);
    let two = w >= 70;
    let col = if two { (w - 3) / 2 } else { w };
    let pid = info.pid.map_or("—".to_string(), |p| p.to_string());
    let (left, right) = match &info.session {
        Some(s) => {
            let (mut left, mut right) = (session_lines(s, col, now), tool_lines(s, col, accent));
            left.push(Line::raw(""));
            left.extend(recent_lines(s, col, accent));
            right.push(Line::raw(""));
            right.extend(activity_lines(s, col, accent));
            (left, right)
        }
        None => {
            let mut lines = vec![field("pid", pid), field("cwd", clip(&info.cwd, col.saturating_sub(15)))];
            if info.kind.agent().is_none() {
                let state = match (info.exited, info.exit_code) {
                    (false, _) => info.status().map_or("running", |status| status.label()).to_string(),
                    (true, Some(c)) => format!("exited, code {c}"),
                    (true, None) => "exited".to_string(),
                };
                lines.push(field("state", state));
            } else {
                lines.push(Line::raw(""));
                lines.push(Line::from(Span::styled("no session data", theme::muted())));
            }
            (lines, Vec::new())
        }
    };
    let mut lines: Vec<Line> = if two {
        let n = left.len().max(right.len());
        (0..n)
            .map(|i| {
                let l = left.get(i).cloned().unwrap_or_default();
                let pad = col.saturating_sub(l.width()) + 3;
                let mut spans = l.spans;
                spans.push(Span::raw(" ".repeat(pad)));
                spans.extend(right.get(i).cloned().unwrap_or_default().spans);
                Line::from(spans)
            })
            .collect()
    } else {
        left.into_iter().chain(right).collect()
    };
    lines.truncate(h);
    let title = format!("{} {} · {}", info.number, info.kind.label(), info.display_name());
    let inner = dialog(f, area, w as u16, lines.len() as u16, accent, &title);
    f.render_widget(Paragraph::new(lines), inner);
}

/// Session and Tokens: who it is, and what it used, by kind of token.
fn session_lines(s: &Session, col: usize, now: DateTime<Utc>) -> Vec<Line<'static>> {
    let ago = |t: DateTime<Utc>| fmt::age((now - t).num_seconds());
    let started = format!(
        "{} · {} ago",
        s.started_at.with_timezone(&Local).format("%H:%M"),
        ago(s.started_at)
    );
    let room = col.saturating_sub(15);
    let tok = |n: u64| fmt::tokens(n);
    let t = &s.tokens;
    vec![
        heading("Session"),
        field("id", clip(&s.id, room)),
        field("model", clip(&fmt::model(s.model.as_deref()), room)),
        field("started", started),
        field("last activity", format!("{} ago", ago(s.last_activity))),
        Line::raw(""),
        heading("Tokens"),
        field("input", tok(t.input)),
        field("output", tok(t.output)),
        field("cache read", tok(t.cache_read)),
        field("cache write", tok(t.cache_write_5m + t.cache_write_1h)),
        field("cost", fmt::cost(s.cost_usd)),
    ]
}

/// Tools and Files: the eight most used tools with a bar each, and up to ten files written,
/// relative to the session's directory.
fn tool_lines(s: &Session, col: usize, accent: Color) -> Vec<Line<'static>> {
    let mut lines = vec![heading("Tools")];
    let mut tools: Vec<(&String, &u32)> = s.tool_counts.iter().collect();
    tools.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    tools.truncate(8);
    if tools.is_empty() {
        lines.push(Line::from(Span::styled(" none yet", theme::faint())));
    }
    let max = tools.first().map_or(0, |t| *t.1 as u64);
    let name_w = tools.iter().map(|t| t.0.chars().count()).max().unwrap_or(0).min(18);
    let count_w = max.to_string().len();
    let bar_w = col.saturating_sub(name_w + count_w + 4).max(1);
    for (name, n) in tools {
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {:<name_w$} ", clip(name, name_w)),
                Style::new().fg(theme::t().ink),
            ),
            Span::styled(
                format!("{:<bar_w$}", theme::hbar(*n as u64, max, bar_w)),
                Style::new().fg(accent),
            ),
            Span::styled(format!(" {n:>count_w$}"), theme::muted()),
        ]));
    }
    lines.push(Line::raw(""));
    lines.push(heading("Files"));
    if s.files_touched.is_empty() {
        lines.push(Line::from(Span::styled(" none written", theme::faint())));
    }
    for p in s.files_touched.iter().take(10) {
        let shown = p.strip_prefix(&s.cwd).unwrap_or(p).display().to_string();
        lines.push(Line::from(Span::styled(
            format!(" {}", clip_start(&shown, col.saturating_sub(1))),
            Style::new().fg(theme::t().ink),
        )));
    }
    if s.files_touched.len() > 10 {
        lines.push(Line::from(Span::styled(
            format!(" … {} more", s.files_touched.len() - 10),
            theme::faint(),
        )));
    }
    lines
}

/// Recent: the last eight events, `HH:MM kind text`.
fn recent_lines(s: &Session, col: usize, accent: Color) -> Vec<Line<'static>> {
    let t = theme::t();
    let mut lines = vec![heading("Recent")];
    if s.recent_events.is_empty() {
        lines.push(Line::from(Span::styled(" nothing yet", theme::faint())));
    }
    let start = s.recent_events.len().saturating_sub(8);
    for e in &s.recent_events[start..] {
        let (kind, color) = match e.kind {
            EventKind::Prompt => ("prompt", t.ink),
            EventKind::Tool => ("tool", accent),
            EventKind::Reply => ("reply", t.muted),
            EventKind::Error => ("error", t.bad),
        };
        let text = e.text.replace(['\n', '\r'], " ");
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {} ", e.at.with_timezone(&Local).format("%H:%M")),
                theme::faint(),
            ),
            Span::styled(format!("{kind:<7}"), Style::new().fg(color)),
            Span::styled(clip(&text, col.saturating_sub(14)), theme::muted()),
        ]));
    }
    lines
}

/// Activity: tokens per minute over the last hour, and the busiest minute.
fn activity_lines(s: &Session, col: usize, accent: Color) -> Vec<Line<'static>> {
    let width = col.saturating_sub(1).clamp(1, 60);
    let (bars, _) = theme::spark(&s.tokens_per_minute, width);
    let peak = s.tokens_per_minute.iter().copied().max().unwrap_or(0);
    vec![
        heading("Activity"),
        Line::from(vec![Span::raw(" "), Span::styled(bars, Style::new().fg(accent))]),
        Line::from(Span::styled(
            format!(" last 60 min · peak {}/m", fmt::tokens(peak)),
            theme::faint(),
        )),
    ]
}

/// A row of the help: the key, what it does, and whether it stays on a short screen.
type HelpRow<'a> = (&'a str, &'a str, bool);

fn help(f: &mut Frame, area: Rect, deck: &Deck) {
    let p = deck.prefix.label();
    // The chords come first, then what still needs the prefix. The scroll keys can go on a short screen, as
    // the footer shows them while scrolling. The help row can go too.
    let sections: [&[HelpRow]; 2] = [
        &[
            ("Alt+N", "new pane (c g x a o, s shell)", true),
            ("Alt+↑ / Alt+↓", "previous / next pane", true),
            ("Alt+1..9", "go to pane", true),
            ("Alt+J", "jump to whoever waits", true),
            ("Alt+R / Alt+⇧R", "restart an exited pane / resume its session", true),
            ("Alt+W", "close the pane (y if it still runs)", true),
            ("Alt+Z / Alt+S", "one pane or all / hide or show the sidebar", true),
            // Whoever reads this already knows the key.
            ("Alt+H", "this help", false),
            ("Alt+Q", "detach: every pane goes on running", true),
        ],
        &[
            ("⏎", "zoom the focused tile", true),
            (",", "rename the pane", true),
            ("[", "scroll the pane's history", true),
            ("↑↓ PgUp PgDn", "then move through it", false),
            ("g G", "top / bottom", false),
            ("Esc", "back to the live screen", false),
            ("w", "save the layout (stalldeck -l NAME)", true),
            ("$", "cost of every session so far", true),
            ("!", "alert log; Enter goes to the pane", true),
            ("i", "inspect the focused pane", true),
            ("K", "end programs left running", true),
            (&p, "then itself or a chord: the program gets it", true),
        ],
    ];
    // Every chip gets the width of the widest, so the descriptions form one column.
    let chip = sections
        .iter()
        .flat_map(|rows| rows.iter().map(|(k, _, _)| k.chars().count()))
        .max()
        .unwrap_or(1);
    let t = theme::t();
    let heading = theme::muted().add_modifier(Modifier::BOLD);
    let mut lines = Vec::new();
    // Rows that go, after the blank lines, when the screen is too short for them.
    let mut optional = Vec::new();
    let titles = [
        Line::from(Span::styled("One chord", heading)),
        Line::from(vec![
            key(&p),
            Span::styled(" still works: press it first, then the key:", theme::muted()),
        ]),
    ];
    for (i, (title, rows)) in titles.into_iter().zip(sections).enumerate() {
        if i > 0 {
            lines.push(Line::raw(""));
        }
        lines.push(title);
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
    optional.push(lines.len());
    lines.push(Line::from(Span::styled(
        "Mouse: click to focus or a footer key, wheel to scroll",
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
    let t = theme::t();
    let home = platform::home_dir(&platform::process_env);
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
        key("Alt+N"),
        Span::styled("  start the first pane", theme::muted()),
    ]));
    lines.push(Line::from(vec![
        key("Alt+H"),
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
        let t = theme::t();
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 3));
        // A coloured label on the first row, as a focused tab draws it.
        buf[(1, 0)].set_style(
            Style::new()
                .fg(t.on_accent)
                .bg(t.claude)
                .add_modifier(Modifier::REVERSED),
        );
        let footer = Rect::new(0, 2, 4, 1);
        dim_backdrop(&mut buf, Rect::new(0, 0, 4, 3), footer);
        for y in 0..2 {
            for x in 0..4 {
                assert!(buf[(x, y)].modifier.contains(Modifier::DIM));
                assert_eq!(buf[(x, y)].fg, t.faint);
            }
        }
        assert_eq!(buf[(0, 0)].bg, Color::Reset, "no background where there was none");
        assert_eq!(buf[(1, 0)].bg, t.surface, "a label loses its colour");
        assert!(!buf[(1, 0)].modifier.contains(Modifier::REVERSED));
        assert!(!buf[(0, 2)].modifier.contains(Modifier::DIM), "the footer stays bright");
    }

    /// Column of `needle` on the first row of `rows` that contains it.
    fn column(rows: &[String], needle: &str) -> usize {
        rows.iter()
            .find_map(|r| r.find(needle).map(|b| r[..b].chars().count()))
            .unwrap_or_else(|| panic!("`{needle}` not on screen:\n{}", rows.join("\n")))
    }

    fn deck() -> Deck {
        Deck::new(crate::app::Prefix(']'), "/tmp".into())
    }

    fn rows(deck: &Deck, w: u16, h: u16) -> Vec<String> {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| render(f, f.area(), Rect::default(), deck, &[], chrono::Utc::now()))
            .unwrap();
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
        assert_eq!(col, column(&rows, "previous / next pane"));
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
            "Alt+Q",
            "restart an exited pane",
            "rename the pane",
            "zoom the focused",
            "alert log",
            "inspect the focused pane",
            "scroll the pane's history",
            "cost of every session",
            "save the layout",
            "Everything else",
            // No comma after the prefix chip: `,` is a key of its own (rename).
            "first, then the key:",
        ] {
            assert!(text.contains(needle), "`{needle}` missing:\n{text}");
        }
    }

    #[test]
    fn agy_and_opencode_have_a_key_and_a_line_on_the_welcome_screen() {
        let mut deck = deck();
        deck.available = [true; 6];
        let mut t = Terminal::new(TestBackend::new(80, 24)).unwrap();
        t.draw(|f| welcome(f, f.area(), &deck)).unwrap();
        let welcomed = t.backend().to_string();
        deck.mode = Mode::NewKind;
        let dialog = rows(&deck, 80, 24).join("\n");
        for text in [welcomed, dialog] {
            assert!(
                text.contains(" a   ● agy") && text.contains(" o   ● opencode"),
                "{text}"
            );
        }
    }

    #[test]
    fn a_missing_agent_is_marked_not_found() {
        let mut deck = deck();
        deck.available = [true, true, false, true, true, true];
        deck.mode = Mode::NewKind;
        let rows = rows(&deck, 80, 24);
        let codex = rows.iter().find(|r| r.contains("codex")).expect("codex is listed");
        assert!(codex.contains("— not found"), "{codex}");
        let claude = rows.iter().find(|r| r.contains("claude")).expect("claude is listed");
        assert!(!claude.contains("not found"), "{claude}");
    }
}
