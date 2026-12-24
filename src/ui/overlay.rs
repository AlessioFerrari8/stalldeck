//! Dialogs on top of the panes: new pane, rename, costs, the alert log, the inspector, help, and the
//! empty state.

use super::sidebar::clip_start;
use super::{Info, clip, theme};
use crate::app::{self, Deck, Ending, Mode};
use crate::command::{self, CommandLine};
use crate::hub::LogLevel;
use crate::keymap::Act;
use crate::model::{self as fmt, EventKind, Session};
use crate::platform;
use crate::proto::{LayoutCommandView, Leftover, PaneId, WireLeftoverEnd};
use crate::pty::Kind;
use chrono::{DateTime, Local, Utc};
use crossterm::event::KeyCode;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Margin, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};
use unicode_width::UnicodeWidthChar;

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

/// A key among what it does.
pub fn key(k: &str) -> Span<'static> {
    Span::styled(k.to_string(), theme::bold())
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
        Kind::Command => "r",
    }
}

/// `c  claude`: the key and the name of a kind, both faint when it cannot be started.
fn kind_line(kind: Kind, available: bool) -> Line<'static> {
    let (key, name) = if available {
        (theme::loud(theme::t().accent), Style::new())
    } else {
        (theme::faint(), theme::faint())
    };
    Line::from(vec![
        Span::styled(kind_key(kind), key),
        Span::styled(format!("   {:<8}", kind.label()), name),
    ])
}

/// Fades everything under a dialog but `keep`, so the dialog is what the eye finds. Text turns faint, and what
/// has a background or is in reverse video loses it, so no bright block is left to compete with the dialog.
fn dim_backdrop(buf: &mut Buffer, area: Rect, keep: Rect) {
    let t = theme::t();
    let area = area.intersection(buf.area);
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            if keep.contains(Position::new(x, y)) {
                continue;
            }
            let cell = &mut buf[(x, y)];
            cell.set_fg(t.faint);
            cell.set_bg(Color::Reset);
            cell.modifier.remove(Modifier::REVERSED | Modifier::BOLD);
        }
    }
}

/// Draws an empty dialog for `w`×`h` cells of content in the middle of `area`, and returns where the content
/// goes. The padding shrinks before the content does when the screen is short.
fn dialog(f: &mut Frame, area: Rect, w: u16, h: u16, title: &str) -> Rect {
    let (r, inner) = dialog_place(area, w, h);
    f.render_widget(Clear, r);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(theme::muted())
        // Without a colour of its own it would have the border's.
        .title(Span::styled(format!(" {title} "), theme::loud(Color::Reset)));
    f.render_widget(block, r);
    inner
}

/// Where a dialog with `w`×`h` cells of content is, and where that is in it.
fn dialog_place(area: Rect, w: u16, h: u16) -> (Rect, Rect) {
    let pad_v = u16::from(h + 4 <= area.height);
    let r = centered(area, w + 2 * (1 + PAD), h + 2 * (1 + pad_v));
    (r, r.inner(Margin::new(1 + PAD, 1 + pad_v)))
}

/// Blank columns between a dialog's border and what it says.
const PAD: u16 = 2;

/// What the new pane dialog says, a row for each kind first.
fn kind_lines(deck: &Deck) -> Vec<Line<'static>> {
    let kinds = Kind::ALL.into_iter().map(|kind| {
        let mut line = kind_line(kind, deck.available(kind));
        if !deck.available(kind) {
            line.push_span(Span::styled("  not found", theme::faint()));
        }
        line
    });
    let cancel = Line::from(Span::styled("Press a key or click. Esc cancels.", theme::muted()));
    let own = deck.agents().iter().zip(1..).map(|((agent, found), digit)| {
        let (key, name) = if *found {
            (theme::loud(theme::t().accent), Style::new())
        } else {
            (theme::faint(), theme::faint())
        };
        let mut line = Line::from(vec![
            Span::styled(digit.to_string(), key),
            Span::styled(format!("   {:<8}", clip(&agent.label(), AGENT_NAME)), name),
        ]);
        if !found {
            line.push_span(Span::styled("  not found", theme::faint()));
        }
        line
    });
    let after = [Line::raw(""), cancel];
    kinds
        .chain([kind_line(Kind::Command, true)])
        .chain(own)
        .chain(after)
        .collect()
}

const KINDS_WIDTH: u16 = 34;
/// The cells of the name of an agent of one's own there, which leave room to say that it was not found.
const AGENT_NAME: usize = 18;

/// Where the new pane dialog is on a screen of `area`, and in it the row of each kind with its key.
pub fn new_agent_places(area: Rect, deck: &Deck) -> (Rect, Vec<(KeyCode, Rect)>) {
    let (dialog, inner) = dialog_place(area, KINDS_WIDTH, kind_lines(deck).len() as u16);
    let kinds = Kind::ALL.into_iter().chain([Kind::Command]);
    let keys = kinds.flat_map(|kind| kind_key(kind).chars());
    let own = ('1'..='9').take(deck.agents().len());
    (dialog, keys.chain(own).map(KeyCode::Char).zip(inner.rows()).collect())
}

/// Draws the open dialog, if any, over `area`, fading what is under it except `keep` (the
/// footer, which lists the dialog's keys; a dialog that needs its row still covers it).
pub fn render(f: &mut Frame, area: Rect, keep: Rect, deck: &Deck, infos: &[Info], now: DateTime<Utc>) {
    let under_nothing = matches!(
        deck.mode,
        Mode::Normal | Mode::Prefix | Mode::Scroll | Mode::Search { .. } | Mode::Found { .. } | Mode::Copy { .. }
    );
    if !under_nothing {
        dim_backdrop(f.buffer_mut(), area, keep);
    }
    match &deck.mode {
        Mode::NewKind => {
            let lines = kind_lines(deck);
            let inner = dialog(f, area, KINDS_WIDTH, lines.len() as u16, "New agent");
            f.render_widget(Paragraph::new(lines), inner);
        }
        Mode::NewDir {
            kind,
            runs,
            input,
            cands,
            sel,
            recent,
        } => {
            let w = 60.min(area.width.saturating_sub(8)).max(26);
            let mut lines = vec![input_line("start in  ", input, w)];
            if let Some(runs) = runs {
                lines.push(Line::from(Span::styled(
                    clip(&runs.shown(), w as usize),
                    theme::muted(),
                )));
            }
            let home = platform::home_dir(&platform::process_env);
            // What Tab or ↑↓ offered; before either, the recent directories ↑↓ would give.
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
            let what = runs.as_ref().map_or(kind.label().into(), CommandLine::label);
            let inner = dialog(f, area, w, lines.len() as u16, &format!("New {what}"));
            f.render_widget(Paragraph::new(lines), inner);
        }
        Mode::Rename { input } => {
            let (about, title) = match deck.renamed() {
                Some((_, pane)) => {
                    let project = crate::model::project_name(&pane.cwd);
                    let name = pane.name.as_ref().unwrap_or(&project);
                    let title = format!("Rename {}", clip(name, 24));
                    (format!("empty shows the project, {project}"), title)
                }
                // Closed by another client while the name is typed, which must not go to a program instead.
                None => ("that pane is closed".into(), "Rename".into()),
            };
            let w = 44.min(area.width.saturating_sub(8)).max(26);
            let lines = vec![
                input_line("name  ", input, w),
                Line::from(Span::styled(about, theme::muted())),
                Line::raw(""),
                Line::from(vec![
                    key("Enter"),
                    Span::styled(" saves   ", theme::muted()),
                    key("Esc"),
                    Span::styled(" cancels", theme::muted()),
                ]),
            ];
            let inner = dialog(f, area, w, lines.len() as u16, &title);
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
                input_line("name  ", input, w),
                Line::from(Span::styled(clip(&place, w as usize), theme::muted())),
                Line::from(Span::styled(
                    clip(&format!("open it again with stalldeck -l {name}"), w as usize),
                    theme::muted(),
                )),
                Line::raw(""),
                Line::from(vec![
                    key("Enter"),
                    Span::styled(" saves   ", theme::muted()),
                    key("Esc"),
                    Span::styled(" cancels", theme::muted()),
                ]),
            ];
            let inner = dialog(f, area, w, lines.len() as u16, "Save layout");
            f.render_widget(Paragraph::new(lines), inner);
        }
        Mode::NewCommand { input } => new_command(f, area, input),
        Mode::Confirm { name, commands, .. } => confirm(f, area, name, commands, deck),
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

/// The command of a new pane as it is typed.
fn new_command(f: &mut Frame, area: Rect, input: &str) {
    let w = 60.min(area.width.saturating_sub(8)).max(26);
    let about = |text| Line::from(Span::styled(clip(text, w as usize), theme::muted()));
    let lines = vec![
        input_line("run  ", input, w),
        about("A program and its arguments, quoted as for a shell."),
        about("Nothing is expanded: for pipes, sh -c '…'."),
        Line::raw(""),
        Line::from(vec![
            key("Enter"),
            Span::styled(" goes on   ", theme::muted()),
            key("Esc"),
            Span::styled(" cancels", theme::muted()),
        ]),
    ];
    let inner = dialog(f, area, w, lines.len() as u16, "New command");
    f.render_widget(Paragraph::new(lines), inner);
}

/// What a layout would run, as it is listed: of each command where it runs and every character of it, on as many
/// lines of `width` cells as that takes, so that none of it is out of sight.
fn command_lines(commands: &[LayoutCommandView], width: usize) -> Vec<Line<'static>> {
    let home = platform::home_dir(&platform::process_env);
    let mut lines = Vec::new();
    for c in commands {
        let folder = super::tilde(std::path::Path::new(&c.cwd), home.as_deref());
        let mut about = format!("in {}", command::printable(&folder));
        for (what, said) in [("agent", &c.agent), ("pane", &c.name)] {
            if let Some(said) = said {
                about += &format!(" · {what} {}", command::printable(said));
            }
        }
        lines.extend(wrapped(&about, width).map(|row| Line::from(Span::styled(row, theme::muted()))));
        let run = command::shown(&c.argv);
        let rows = wrapped(&run, width.saturating_sub(2));
        lines.extend(rows.map(|row| Line::from(vec![Span::raw("  "), Span::styled(row, theme::bold())])));
    }
    lines
}

/// `text` in rows of at most `width` cells, cut wherever one is full.
fn wrapped(text: &str, width: usize) -> impl Iterator<Item = String> {
    let mut rows = vec![String::new()];
    let mut taken = 0;
    for c in text.chars() {
        let cells = c.width().unwrap_or(0);
        if taken + cells > width && taken > 0 {
            rows.push(String::new());
            taken = 0;
        }
        rows.last_mut().into_iter().for_each(|row| row.push(c));
        taken += cells;
    }
    rows.into_iter()
}

/// The rows of the question about the commands of a layout that are not the list: the heading, a blank line on
/// either side of the list, the keys and the borders.
const AROUND_COMMANDS: u16 = 6;
/// The narrowest list of commands that is read.
const COMMANDS_MIN: u16 = 16;

/// The list of `commands` for a screen of `area`: all its lines, their width, and how many of them are on the
/// screen at once, which is none when it is too small for the question.
fn command_list(area: Rect, commands: &[LayoutCommandView]) -> (Vec<Line<'static>>, u16, usize) {
    let width = area.width.saturating_sub(2 * (1 + PAD)).min(76);
    let lines = command_lines(commands, width.into());
    let room = usize::from(area.height.saturating_sub(AROUND_COMMANDS));
    let shown = if width < COMMANDS_MIN { 0 } else { room.min(lines.len()) };
    (lines, width, shown)
}

/// Keeps the view of the list of `commands` within it, and notes in `seen` how far down it has been on the screen
/// of `area`, as a width and a number of lines. Until all of it has been, the view goes no further than that, so
/// that no line is skipped; from then on the question can be answered with yes.
pub(super) fn see_commands(
    area: Rect,
    commands: &[LayoutCommandView],
    first: &mut usize,
    seen: &mut (u16, usize),
    read: &mut bool,
) {
    let (lines, width, shown) = command_list(area, commands);
    // Lines that are wrapped anew are other lines.
    if seen.0 != width {
        *seen = (width, 0);
    }
    let end = lines.len().saturating_sub(shown);
    *first = (*first).min(if *read { end } else { end.min(seen.1) });
    if shown > 0 {
        seen.1 = seen.1.max(*first + shown);
        *read |= seen.1 >= lines.len();
    }
}

/// Asks before the layout `name` runs `commands`.
fn confirm(f: &mut Frame, area: Rect, name: &str, commands: &[LayoutCommandView], deck: &Deck) {
    let Mode::Confirm { first, read, .. } = deck.mode else {
        return;
    };
    let (lines, width, shown) = command_list(area, commands);
    let below = lines.len().saturating_sub(first + shown);
    let heading = format!("Layout {} runs commands of its own:", command::printable(name));
    let mut all = vec![
        Line::from(Span::styled(clip(&heading, width.into()), theme::loud(theme::t().warn))),
        Line::raw(""),
    ];
    all.extend(lines.into_iter().skip(first).take(shown));
    all.push(Line::from(match below {
        0 => Span::raw(""),
        n => Span::styled(format!("↓ {n} more lines"), theme::muted()),
    }));
    let yes = if read { "y" } else { "↓" };
    let does = if read {
        " runs them   any other key does not"
    } else {
        " read to the end first   Esc does not run them"
    };
    all.push(Line::from(vec![key(yes), Span::styled(does, theme::muted())]));
    let inner = dialog(f, area, width, all.len() as u16, "Run commands");
    f.render_widget(Paragraph::new(all), inner);
}

/// Asks before `pane`'s program is ended.
fn close(f: &mut Frame, area: Rect, infos: &[Info], deck: &Deck, pane: PaneId) {
    let Some(info) = deck
        .remote
        .panes
        .iter()
        .position(|p| p.state.id == pane)
        .and_then(|i| infos.get(i))
    else {
        return;
    };
    let ask = format!("Close {}?", clip(info.display_name(), 40));
    let lines = vec![
        Line::from(Span::styled(ask, theme::bold())),
        Line::from(Span::styled(
            format!("Its program, {}, is still running and ends with it.", info.kind.label()),
            theme::muted(),
        )),
        Line::raw(""),
        Line::from(vec![
            key("y"),
            Span::styled(" closes it   any other key keeps it", theme::muted()),
        ]),
    ];
    let width = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let inner = dialog(f, area, width, lines.len() as u16, "Close");
    f.render_widget(Paragraph::new(lines), inner);
}

/// How many choices the new pane dialog lists under its input.
const CHOICES: usize = 6;

/// The choices under an input: a heading with how many there are, then at most `CHOICES`,
/// the selected one bold with a `›`. The window follows the selection, and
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
        Span::styled(heading.to_string(), theme::loud(theme::t().accent)),
        Span::styled(format!(" · {count}"), theme::muted()),
    ])];
    lines.extend(items.iter().enumerate().skip(first).take(CHOICES).map(|(i, item)| {
        let text = format!("  {}", clip_start(item, w.saturating_sub(3)));
        if Some(i) == sel {
            Line::from(vec![
                Span::styled("›", Style::new().fg(t.accent)),
                Span::styled(text[1..].to_string(), theme::bold()),
            ])
        } else {
            Line::from(Span::styled(text, theme::muted()))
        }
    }));
    lines.resize(CHOICES + 1, Line::raw(""));
    lines
}

/// `label` then what is typed so far, with its end kept when it is too long, and a caret.
fn input_line(label: &'static str, input: &str, w: u16) -> Line<'static> {
    let room = (w as usize).saturating_sub(label.chars().count() + 1);
    let n = input.chars().count();
    let shown: String = input.chars().skip(n.saturating_sub(room)).collect();
    Line::from(vec![
        Span::styled(label, theme::muted()),
        Span::styled(shown, theme::bold()),
        Span::styled("▏", Style::new().fg(theme::t().accent)),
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
            Span::raw(clip(&text, room.saturating_sub(digits + 2))),
        ]));
    }
    let more = left.len().saturating_sub(listed);
    if more > 0 {
        let text = format!("and {more} more that do not fit: ask again after these");
        lines.push(Line::from(Span::styled(text, theme::muted())));
    }
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(keys, theme::muted())));
    let width = lines.iter().map(Line::width).max().unwrap_or(0).min(room) as u16;
    let inner = dialog(f, area, width, lines.len() as u16, "Left running");
    f.render_widget(Paragraph::new(lines), inner);
}

/// The ledger as a table: one row per session seen since the deck started, closed panes
/// included, then the total.
fn costs(f: &mut Frame, area: Rect, deck: &Deck) {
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
        // The agent column has nine cells, the numbers have two spaces before each.
        let fixed = 9 + 2 + model_w + 2 + tok_w + 2 + cost_w;
        let widest = entries.iter().map(|e| e.label().chars().count()).max().unwrap_or(0);
        let room = (area.width as usize).saturating_sub(fixed + 6).max(8);
        let label_w = widest.clamp(12, 32).min(room);
        let head = |s: &str, w: usize, right: bool| {
            let text = if right { format!("{s:>w$}") } else { format!("{s:<w$}") };
            Span::styled(text, theme::muted())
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
                Span::styled(format!("{:<9}", e.kind.label()), theme::muted()),
                Span::raw(format!("{:<label_w$}", clip(&e.label(), label_w))),
                Span::styled(
                    format!("  {:<model_w$}", fmt::model(e.model.as_deref())),
                    theme::muted(),
                ),
                Span::styled(format!("  {:>tok_w$}", tok(e.tokens)), theme::muted()),
                Span::raw(format!("  {:>cost_w$}", fmt::cost(e.cost))),
            ]));
        }
        if hidden > 0 {
            lines.push(Line::from(Span::styled(
                format!("  … {hidden} earlier"),
                theme::muted(),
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
        lines.push(Line::from(Span::styled(clip(note, max), theme::muted())));
    }
    let width = lines.iter().map(Line::width).max().unwrap_or(0).min(max);
    let inner = dialog(f, area, width as u16, lines.len() as u16, "Costs");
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
        let room = w.saturating_sub(head.chars().count() + 4);
        let title = clip(&e.title, room);
        let body_room = room.saturating_sub(title.chars().count() + 2);
        let body = if body_room >= 4 {
            format!("  {}", clip(&e.body, body_room))
        } else {
            String::new()
        };
        let chosen = Span::styled(if i == sel { "› " } else { "  " }, Style::new().fg(t.accent));
        lines.push(Line::from(vec![
            chosen,
            Span::styled(head, theme::muted()),
            Span::styled("● ", Style::new().fg(level_color(e.level))),
            Span::styled(title, if i == sel { theme::bold() } else { Style::new() }),
            Span::styled(body, theme::muted()),
        ]));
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
    let title = format!("Alerts · {}", deck.remote.log.len());
    let inner = dialog(f, area, w as u16, lines.len() as u16, &title);
    f.render_widget(Paragraph::new(lines), inner);
}

/// A section heading of the inspector.
fn heading(s: &str) -> Line<'static> {
    Line::from(Span::styled(s.to_string(), theme::loud(theme::t().accent)))
}

/// `label` in a column of its own, then `value`.
fn field(label: &str, value: String) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!(" {label:<14}"), theme::muted()),
        Span::raw(value),
    ])
}

/// Everything known about the focused pane: its session, tokens by kind, the tools it used,
/// the files it wrote, its latest events and an hour of activity. Two columns when there is
/// room; on a short screen the end of each column is cut.
fn inspect(f: &mut Frame, area: Rect, info: &Info, now: DateTime<Utc>) {
    let w = 100.min(area.width.saturating_sub(4)).saturating_sub(4).max(20) as usize;
    let h = 30.min(area.height.saturating_sub(4)).saturating_sub(4).max(3) as usize;
    let accent = theme::t().accent;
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
    let title = format!("{} · {}", info.display_name(), info.kind.label());
    let inner = dialog(f, area, w as u16, lines.len() as u16, &title);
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
        lines.push(Line::from(Span::styled(" none yet", theme::muted())));
    }
    let max = tools.first().map_or(0, |t| *t.1 as u64);
    let name_w = tools.iter().map(|t| t.0.chars().count()).max().unwrap_or(0).min(18);
    let count_w = max.to_string().len();
    let bar_w = col.saturating_sub(name_w + count_w + 4).max(1);
    for (name, n) in tools {
        lines.push(Line::from(vec![
            Span::raw(format!(" {:<name_w$} ", clip(name, name_w))),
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
        lines.push(Line::from(Span::styled(" none written", theme::muted())));
    }
    for p in s.files_touched.iter().take(10) {
        let shown = p.strip_prefix(&s.cwd).unwrap_or(p).display().to_string();
        lines.push(Line::raw(format!(" {}", clip_start(&shown, col.saturating_sub(1)))));
    }
    if s.files_touched.len() > 10 {
        lines.push(Line::from(Span::styled(
            format!(" … {} more", s.files_touched.len() - 10),
            theme::muted(),
        )));
    }
    lines
}

/// Recent: the last eight events, `HH:MM kind text`.
fn recent_lines(s: &Session, col: usize, accent: Color) -> Vec<Line<'static>> {
    let t = theme::t();
    let mut lines = vec![heading("Recent")];
    if s.recent_events.is_empty() {
        lines.push(Line::from(Span::styled(" nothing yet", theme::muted())));
    }
    let start = s.recent_events.len().saturating_sub(8);
    for e in &s.recent_events[start..] {
        let (kind, color) = match e.kind {
            EventKind::Prompt => ("prompt", Color::Reset),
            EventKind::Tool => ("tool", accent),
            EventKind::Reply => ("reply", t.muted),
            EventKind::Error => ("error", t.bad),
        };
        let text = e.text.replace(['\n', '\r'], " ");
        lines.push(Line::from(vec![
            Span::styled(
                format!(" {} ", e.at.with_timezone(&Local).format("%H:%M")),
                theme::muted(),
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
            theme::muted(),
        )),
    ]
}

/// A row of the help: the key, what it does, and whether it stays on a short screen.
type HelpRow = (String, &'static str, bool);

/// The rows of the chords, each with the keys that do what it says now: a chord that is switched off gives way
/// to the prefix and its key, and what has neither is left out.
fn chord_rows(deck: &Deck) -> Vec<HelpRow> {
    let keys = |acts: &[Act]| {
        let each: Vec<String> = acts.iter().filter_map(|&act| deck.key_for(act)).collect();
        (!each.is_empty()).then(|| each.join(" / "))
    };
    let places: Vec<String> = (1..=9).filter_map(|n| deck.key_for(Act::Pane(n))).collect();
    let digits = places.len() == 9 && places.iter().zip(1..).all(|(key, n)| *key == format!("Alt+{n}"));
    let places = match digits {
        true => Some("Alt+1..9".to_string()),
        false => (!places.is_empty()).then(|| places.join(" ")),
    };
    // Said in the same row, since a row of its own would push another off a small screen.
    let moves = [Act::MoveUp, Act::MoveDown].map(|act| deck.keys.chords.label(act));
    let switching = match moves {
        [Some("Alt+⇧↑"), Some("Alt+⇧↓")] => "previous / next pane; with ⇧, move it",
        _ => "previous / next pane",
    };
    [
        (keys(&[Act::New]), "new agent (c g x a o), shell (s), command (r)", true),
        (keys(&[Act::Previous, Act::Next]), switching, true),
        (places, "go to that place of the list", true),
        (keys(&[Act::Waiting]), "jump to whoever waits", true),
        (
            keys(&[Act::Restart, Act::Resume]),
            "restart an exited pane / resume its session",
            true,
        ),
        (keys(&[Act::Close]), "close the pane (y if it still runs)", true),
        (
            keys(&[Act::Grid, Act::Sidebar]),
            "one pane or all / hide or show the list",
            true,
        ),
        // Whoever reads this already knows the key.
        (keys(&[Act::Help]), "this help", false),
        (keys(&[Act::Detach]), "detach: every pane goes on running", true),
    ]
    .into_iter()
    .filter_map(|(keys, what, keep)| Some((keys?, what, keep)))
    .collect()
}

/// The rows of what is typed after the prefix.
fn command_rows(deck: &Deck) -> Vec<HelpRow> {
    let key = |act| deck.keys.commands.label(act).map(String::from);
    let fixed = |text: &str| Some(text.to_string());
    let keys = |acts: &[Act]| {
        let each: Vec<String> = acts.iter().filter_map(|&act| key(act)).collect();
        (!each.is_empty()).then(|| each.join(" / "))
    };
    [
        (
            keys(&[Act::Zoom, Act::Layout]),
            "zoom the focused tile / next layout of the grid",
            true,
        ),
        (
            keys(&[Act::Mark, Act::Marked]),
            "mark the pane / show only the marked",
            true,
        ),
        (key(Act::Rename), "rename the pane", true),
        (key(Act::Scroll), "scroll the pane's history", true),
        (key(Act::Search), "search it: n older, N newer", true),
        (key(Act::Copy), "copy from it with the keys", true),
        (fixed("↑↓ PgUp PgDn"), "then move through it", false),
        (fixed("g G"), "top / bottom", false),
        (fixed("Esc"), "back to the live screen", false),
        (key(Act::Save), "save the layout (stalldeck -l NAME)", true),
        (key(Act::Log), "alert log; Enter goes to the pane", true),
        (
            keys(&[Act::Costs, Act::Inspect]),
            "cost of every session / inspect the focused pane",
            true,
        ),
        (key(Act::Leftovers), "end programs left running", true),
        (
            Some(deck.prefix.label()),
            "then itself or a chord: the program gets it",
            true,
        ),
    ]
    .into_iter()
    .filter_map(|(keys, what, keep)| Some((keys?, what, keep)))
    .collect()
}

fn help(f: &mut Frame, area: Rect, deck: &Deck) {
    let p = deck.prefix.label();
    // The chords come first, then what still needs the prefix. The scroll keys can go on a short screen, as
    // the footer shows them while scrolling. The help row can go too.
    let sections = [chord_rows(deck), command_rows(deck)];
    // Every chip gets the width of the widest, so the descriptions form one column.
    let chip = sections
        .iter()
        .flat_map(|rows| rows.iter().map(|(k, _, _)| k.chars().count()))
        .max()
        .unwrap_or(1);
    let heading = theme::loud(theme::t().accent);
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
        for (k, what, keep) in &rows {
            if !keep {
                optional.push(lines.len());
            }
            let padded = format!("{k}{}", " ".repeat(chip - k.chars().count()));
            lines.push(Line::from(vec![
                Span::raw(" "),
                key(&padded),
                Span::styled(format!("   {what}"), theme::muted()),
            ]));
        }
    }
    lines.push(Line::raw(""));
    optional.push(lines.len());
    lines.push(Line::from(Span::styled(
        "Mouse: click a pane, a name or a key; drag copies; the wheel scrolls",
        theme::muted(),
    )));
    lines.push(Line::from(Span::styled(
        "Everything else goes to the pane. New line: Shift+Enter or Alt+Enter.",
        theme::muted(),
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
    let inner = dialog(f, area, width, lines.len() as u16, "Help");
    f.render_widget(Paragraph::new(lines), inner);
}

/// Shown while no pane exists: what the deck is, which agents it found, and how to start.
pub fn welcome(f: &mut Frame, area: Rect, deck: &Deck) {
    let t = theme::t();
    let home = platform::home_dir(&platform::process_env);
    let mut lines = vec![
        Line::from(Span::styled("StallDeck", theme::loud(t.accent))),
        Line::raw("Several agents, one window."),
        Line::from(Span::styled("Context, cost and state of each, live.", theme::muted())),
        Line::raw(""),
    ];
    for kind in Kind::ALL {
        let mut line = Line::from(Span::raw(format!("{:<10}", kind.label())));
        if deck.available(kind) {
            line.push_span(Span::styled("✓", Style::new().fg(t.good)));
        } else {
            line = line.style(theme::faint());
            line.push_span(Span::raw("not found"));
        }
        lines.push(line);
    }
    let hint = |k: &str, what: &str| Line::from(vec![key(k), Span::styled(format!("   {what}"), theme::muted())]);
    let chord = |act, what| deck.key_for(act).map(|k| hint(&k, what));
    for (agent, found) in deck.agents() {
        let mut line = Line::from(Span::raw(format!("{:<10}", clip(&agent.label(), AGENT_NAME))));
        if *found {
            line.push_span(Span::styled(" ✓", Style::new().fg(t.good)));
        } else {
            line = line.style(theme::faint());
            line.push_span(Span::raw(" not found"));
        }
        lines.push(line);
    }
    lines.push(Line::raw(""));
    let last = match deck.last_panes() {
        0 => None,
        1 => Some("reopen the pane of last time".to_string()),
        n => Some(format!("reopen the {n} panes of last time")),
    };
    if let Some(what) = last {
        let resumed = Line::from(Span::styled("      sessions resumed", theme::faint()));
        lines.extend([hint("r", &what), resumed]);
    }
    lines.extend(chord(Act::New, "start the first one"));
    lines.extend(chord(Act::Help, "every key"));
    lines.push(Line::raw(""));
    let width = 40.min(area.width);
    let place = super::tilde(&deck.launch_cwd, home.as_deref());
    let place = clip_start(&place, usize::from(width).saturating_sub(3));
    lines.push(Line::from(Span::styled(format!("in {place}"), theme::muted())));
    let r = centered(area, width, lines.len() as u16);
    f.render_widget(Paragraph::new(lines), r);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn the_backdrop_is_dimmed() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 4, 3));
        // Something bright, as a program draws it.
        let bright = Style::new().fg(Color::Black).bg(Color::Yellow);
        buf[(1, 0)].set_style(bright.add_modifier(Modifier::REVERSED | Modifier::BOLD));
        let footer = Rect::new(0, 2, 4, 1);
        dim_backdrop(&mut buf, Rect::new(0, 0, 4, 3), footer);
        for y in 0..2 {
            for x in 0..4 {
                let cell = &buf[(x, y)];
                assert_eq!((cell.fg, cell.bg), (theme::t().faint, Color::Reset));
                assert_eq!(cell.modifier, Modifier::empty());
            }
        }
        assert_eq!(buf[(0, 2)].fg, Color::Reset, "the footer stays bright");
    }

    #[test]
    fn a_kind_in_the_dialog_is_where_it_can_be_clicked() {
        let mut deck = deck();
        deck.mode = Mode::NewKind;
        let rows = rows(&deck, 80, 24);
        let (dialog, places) = new_agent_places(Rect::new(0, 0, 80, 24), &deck);
        let kinds = Kind::ALL.into_iter().chain([Kind::Command]);
        assert_eq!(places.len(), kinds.clone().count());
        for (kind, (key, row)) in kinds.zip(places) {
            assert!(rows[usize::from(row.y)].contains(kind.label()), "{kind:?}");
            assert_eq!(key, KeyCode::Char(kind_key(kind).chars().next().unwrap()));
            assert_eq!(dialog.intersection(row), row);
        }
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
        let col = column(&rows, "new agent (");
        assert_eq!(col, column(&rows, "previous / next pane"));
        assert_eq!(col, column(&rows, "back to the live screen"));
        assert!(rows.iter().any(|r| r.contains("Mouse: click a pane")));
    }

    #[test]
    fn help_fits_80x24() {
        let mut deck = deck();
        deck.mode = Mode::Help;
        let rows = rows(&deck, 80, 24);
        let text = rows.join("\n");
        for needle in [
            "new agent (",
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
        assert!(
            welcomed.contains("agy       ✓") && welcomed.contains("opencode  ✓"),
            "{welcomed}"
        );
        assert!(
            dialog.contains("a   agy") && dialog.contains("o   opencode"),
            "{dialog}"
        );
    }

    #[test]
    fn the_welcome_screen_offers_the_panes_of_last_time() {
        let dir = crate::platform::testing::TempDir::new("welcome-last");
        let pane = crate::layout::SavedPane {
            kind: "shell".into(),
            cwd: "/tmp".into(),
            name: None,
            session: None,
            command: Vec::new(),
            agent: None,
        };
        let last = crate::layout::Layout {
            version: crate::layout::VERSION,
            panes: vec![pane],
            focus: 0,
            grid: false,
            sidebar: true,
        };
        let mut deck = deck();
        let welcomed = |deck: &Deck| {
            let mut t = Terminal::new(TestBackend::new(80, 24)).unwrap();
            t.draw(|f| welcome(f, f.area(), deck)).unwrap();
            t.backend().to_string()
        };
        assert!(!welcomed(&deck).contains("reopen"), "nothing to reopen");
        crate::layout::save(dir.path(), crate::layout::LAST, &last).unwrap();
        deck.remote.layouts_dir = Some(dir.path().into());
        deck.offer_last();
        let text = welcomed(&deck);
        assert!(text.contains("reopen the pane of last time"), "{text}");
        assert!(text.contains("sessions resumed"), "{text}");
    }

    #[test]
    fn a_missing_agent_is_marked_not_found() {
        let mut deck = deck();
        deck.available = [true, true, false, true, true, true];
        deck.mode = Mode::NewKind;
        let rows = rows(&deck, 80, 24);
        let codex = rows.iter().find(|r| r.contains("codex")).expect("codex is listed");
        assert!(codex.contains("not found"), "{codex}");
        let claude = rows.iter().find(|r| r.contains("claude")).expect("claude is listed");
        assert!(!claude.contains("not found"), "{claude}");
    }
}
