//! The limits dock's lines (spec §6.5.9). Pure: the clock, the zone and the theme are passed in,
//! so a test can build them in any palette without touching the theme in use.

use super::sidebar::{DockForm, agent_rows};
use super::theme::{Theme, fill_in};
use crate::limits::{AgentLimits, LimitsView, Shown, age_label, reset_label};
use crate::model::Agent;
use chrono::{DateTime, FixedOffset, Utc};
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthStr;

/// The narrowest bar of the full form, in cells (the cards' minimum is 4).
pub const GAUGE_MIN_DOCK: u16 = 3;
/// The widest bar: past this, more cells say nothing more.
const GAUGE_MAX_DOCK: usize = 10;
/// The agent's name and the blank after it, or a stale figure's age on the second row.
const NAME_W: usize = 8;
/// What a hit says instead of a figure.
const HIT: &str = "limit reached";

/// One line of the dock: its pieces of text, each in its style.
pub type DockLine = Vec<(String, Style)>;

/// The lines of the dock in `form`, each at most `width` cells, drawn in `theme`: a title and
/// each agent's rows (Claude 2, Codex 2, Gemini 1), one row per agent, or one row for all.
/// Times of day are in `zone`.
pub fn dock_lines(
    view: &LimitsView,
    form: DockForm,
    now: DateTime<Utc>,
    zone: FixedOffset,
    width: u16,
    theme: &Theme,
) -> Vec<DockLine> {
    lines_named(view, form, now, zone, width, theme, &|a| (a.label(), short(a)))
}

/// An agent's name in the one-line form.
fn short(agent: Agent) -> &'static str {
    match agent {
        Agent::Claude => "cl",
        Agent::Codex => "cx",
        Agent::Gemini => "ge",
    }
}

/// `dock_lines` with the agents' names given: (in the rows, in the one-line form).
fn lines_named<'n>(
    view: &LimitsView,
    form: DockForm,
    now: DateTime<Utc>,
    zone: FixedOffset,
    width: u16,
    theme: &Theme,
    names: &dyn Fn(Agent) -> (&'n str, &'n str),
) -> Vec<DockLine> {
    let cx = Ctx { now, zone, theme };
    let width = usize::from(width);
    let lines = match form {
        DockForm::Full => cx.full(view, width, names),
        DockForm::PerAgent => view.agents.iter().map(|a| cx.per_agent(a, names(a.agent).0)).collect(),
        DockForm::OneLine => vec![cx.one_line(view, names)],
    };
    lines.into_iter().map(|line| fit(line, width)).collect()
}

/// A figure as it is printed.
struct Figure {
    /// The rounded percentage, the one the row prints and is coloured by.
    pct: u32,
    /// When its window resets, or empty when that is not known.
    reset: String,
    stale: bool,
}

/// What the lines are drawn at and with.
struct Ctx<'a> {
    now: DateTime<Utc>,
    zone: FixedOffset,
    theme: &'a Theme,
}

impl Ctx<'_> {
    fn figure(&self, s: &Shown) -> Figure {
        Figure {
            pct: s.used_pct.round().clamp(0.0, 100.0) as u32,
            reset: s
                .resets_at
                .map(|r| reset_label(r, self.now, self.zone))
                .unwrap_or_default(),
            stale: s.stale(self.now),
        }
    }

    /// The colour of a figure is the fill colour of the percentage it prints; without colour,
    /// bold from 85 %.
    fn severity(&self, pct: u32) -> Style {
        let style = Style::new().fg(fill_in(self.theme, f64::from(pct) / 100.0));
        if self.theme.mono && pct >= 85 {
            style.add_modifier(Modifier::BOLD)
        } else {
            style
        }
    }

    /// `!` at 100 % without colour.
    fn mark(&self, pct: u32) -> &'static str {
        if self.theme.mono && pct >= 100 { "!" } else { "" }
    }

    /// `62%`, right-aligned in three cells when `pad`; without colour a `!` follows 100 %
    /// unless `pad` (the full form puts it in the blank cell before the figure instead).
    fn pct_text(&self, pct: u32, pad: bool) -> String {
        if pad {
            format!("{pct:>2}%")
        } else {
            format!("{pct}%{}", self.mark(pct))
        }
    }

    fn faint(&self) -> Style {
        Style::new().fg(self.theme.faint)
    }

    fn muted(&self) -> Style {
        Style::new().fg(self.theme.muted)
    }

    fn accent(&self, agent: Agent) -> Style {
        let t = self.theme;
        Style::new().fg(match agent {
            Agent::Claude => t.claude,
            Agent::Codex => t.codex,
            Agent::Gemini => t.gemini,
        })
    }

    /// A hit is a 100 % reading.
    fn hit_style(&self) -> Style {
        self.severity(100).add_modifier(Modifier::BOLD)
    }

    /// `limit reached · 2h07m`, dimmed when stale.
    fn hit(&self, s: &Shown) -> Vec<(String, Style)> {
        let f = self.figure(s);
        let text = if f.reset.is_empty() {
            HIT.to_string()
        } else {
            format!("{HIT} · {}", f.reset)
        };
        vec![(text, dim_if(self.hit_style(), f.stale))]
    }

    fn no_data(&self) -> Vec<(String, Style)> {
        vec![("no data".into(), self.faint())]
    }

    /// ` ─ limits ───…` across the width.
    fn title(&self, width: usize) -> DockLine {
        let rest = width.saturating_sub(" ─ limits ".width());
        vec![
            (" ─ ".into(), self.faint()),
            ("limits".into(), self.muted()),
            (format!(" {}", "─".repeat(rest)), self.faint()),
        ]
    }

    /// The rows of the full form.
    fn full<'n>(&self, view: &LimitsView, width: usize, names: &dyn Fn(Agent) -> (&'n str, &'n str)) -> Vec<DockLine> {
        let bar = self.bar_width(view, width);
        let mut lines = vec![self.title(width)];
        for a in &view.agents {
            let name = (cell(names(a.agent).0, NAME_W), self.accent(a.agent));
            let figures = [a.five_hour, a.weekly, a.quota];
            if figures.iter().all(Option::is_none) {
                lines.push(row(name, self.no_data()));
                lines.extend((1..agent_rows(a.agent)).map(|_| Vec::new()));
                continue;
            }
            if agent_rows(a.agent) == 1 {
                // Gemini's one row: its quota, as it names no window.
                let rest = a.quota.as_ref().map_or_else(|| self.no_data(), |q| self.hit(q));
                lines.push(row(name, rest));
                continue;
            }
            let first = match &a.quota {
                Some(q) => self.hit(q),
                None => self.window(Some("5h"), a.five_hour.as_ref(), bar),
            };
            lines.push(row(name, first));
            // The second row's left cell says how old the oldest stale figure is.
            let age = figures
                .iter()
                .flatten()
                .filter(|s| s.stale(self.now))
                .map(|s| s.observed_at)
                .min()
                .map_or_else(String::new, |at| age_label(at, self.now));
            let left = (cell(&age, NAME_W), self.faint());
            lines.push(row(left, self.window(Some("wk"), a.weekly.as_ref(), bar)));
        }
        lines
    }

    /// The bar's width in the full form: what the widest row leaves, the same on every row so
    /// that the figures line up, between `GAUGE_MIN_DOCK` and `GAUGE_MAX_DOCK`.
    fn bar_width(&self, view: &LimitsView, width: usize) -> usize {
        let drawn = view.agents.iter().filter(|a| agent_rows(a.agent) == 2).flat_map(|a| {
            let five_hour = if a.quota.is_some() { None } else { a.five_hour };
            [five_hour, a.weekly]
        });
        let widest = drawn
            .flatten()
            .map(|s| {
                let f = self.figure(&s);
                let reset = if f.reset.is_empty() { 0 } else { 1 + f.reset.width() };
                // Margin, name, `5h `, the blank after the bar, the percentage, the reset.
                1 + NAME_W + 3 + 1 + self.pct_text(f.pct, true).width() + reset
            })
            .max()
            .unwrap_or(0);
        width
            .saturating_sub(widest)
            .clamp(usize::from(GAUGE_MIN_DOCK), GAUGE_MAX_DOCK)
    }

    /// `5h ███░ 62% 1h40m`, or `5h –` without a figure; without a bar when `bar` is 0, and
    /// without the label when there is none.
    fn window(&self, label: Option<&str>, shown: Option<&Shown>, bar: usize) -> Vec<(String, Style)> {
        let mut cells = Vec::new();
        if let Some(label) = label {
            cells.push((format!("{label} "), self.muted()));
        }
        let Some(s) = shown else {
            cells.push(("–".into(), self.faint()));
            return cells;
        };
        let f = self.figure(s);
        let style = self.severity(f.pct);
        if bar > 0 {
            // A cell counts once it holds a whole eighth; full only at 100 %.
            let filled = if f.pct >= 100 {
                bar
            } else {
                (f.pct as usize * bar * 8 / 100).div_ceil(8).min(bar - 1)
            };
            cells.push(("█".repeat(filled), style));
            cells.push(("░".repeat(bar - filled), self.faint()));
            // Without colour, a hit's `!` takes the blank cell before the figure, so a
            // `100%` row is no wider than the others.
            match self.mark(f.pct) {
                "" => cells.push((" ".into(), Style::new())),
                mark => cells.push((mark.into(), style)),
            }
        }
        cells.push((self.pct_text(f.pct, bar > 0), style));
        if !f.reset.is_empty() {
            cells.push((format!(" {}", f.reset), self.muted()));
        }
        cells.retain(|(text, _)| !text.is_empty());
        cells
    }

    /// One row for an agent: its hit, else its most-used window, dimmed when stale.
    fn per_agent(&self, a: &AgentLimits, name: &str) -> DockLine {
        let name = (cell(name, NAME_W), self.accent(a.agent));
        if let Some(q) = &a.quota {
            return row(name, self.hit(q));
        }
        let most = most_used(a);
        let Some((label, s)) = most else {
            return row(name, self.no_data());
        };
        let stale = s.stale(self.now);
        let rest = self
            .window(Some(label), Some(&s), 0)
            .into_iter()
            .enumerate()
            .map(|(i, (text, style))| (text, if i == 0 { style } else { dim_if(style, stale) }))
            .collect();
        row(name, rest)
    }

    /// `cl 62% · cx 12% · ge !`: each agent's highest window, `!` at a hit, `–` without one.
    fn one_line<'n>(&self, view: &LimitsView, names: &dyn Fn(Agent) -> (&'n str, &'n str)) -> DockLine {
        let mut line = vec![(" ".to_string(), Style::new())];
        for (i, a) in view.agents.iter().enumerate() {
            if i > 0 {
                line.push((" · ".into(), self.faint()));
            }
            line.push((format!("{} ", names(a.agent).1), self.accent(a.agent)));
            let most = most_used(a).map(|(_, s)| (self.figure(&s), s));
            line.push(match most {
                _ if a.quota.is_some() => ("!".into(), self.hit_style()),
                Some((f, _)) if f.pct >= 100 => ("!".into(), self.hit_style()),
                Some((f, _)) => (format!("{}%", f.pct), dim_if(self.severity(f.pct), f.stale)),
                None => ("–".into(), self.faint()),
            });
        }
        line
    }
}

/// The agent's most-used window and its label; the five-hour one on a tie.
fn most_used(a: &AgentLimits) -> Option<(&'static str, Shown)> {
    let five_hour = a.five_hour.map(|s| ("5h", s));
    let weekly = a.weekly.map(|s| ("wk", s));
    match (five_hour, weekly) {
        (Some(h), Some(w)) if w.1.used_pct > h.1.used_pct => Some(w),
        (Some(h), _) => Some(h),
        (None, w) => w,
    }
}

fn dim_if(style: Style, stale: bool) -> Style {
    if stale {
        style.add_modifier(Modifier::DIM)
    } else {
        style
    }
}

/// A row: the blank margin, its left cell, then the rest.
fn row(left: (String, Style), rest: Vec<(String, Style)>) -> DockLine {
    let mut line = vec![(" ".to_string(), Style::new()), left];
    line.extend(rest);
    line
}

/// `text` in exactly `w` cells: cut to leave at least one blank cell after it, then padded.
/// Widths are measured in cells, so wide and combining characters are counted right.
fn cell(text: &str, w: usize) -> String {
    let mut out = String::new();
    for c in text.chars() {
        out.push(c);
        if out.width() > w.saturating_sub(1) {
            out.pop();
            break;
        }
    }
    let pad = w.saturating_sub(out.width());
    out + &" ".repeat(pad)
}

fn line_width(line: &DockLine) -> usize {
    line.iter().map(|(s, _)| s.as_str()).collect::<String>().width()
}

/// `line` in at most `width` cells: cut, with `…` in its last cell, when it is wider.
fn fit(mut line: DockLine, width: usize) -> DockLine {
    if line_width(&line) <= width {
        return line;
    }
    let room = width.saturating_sub(1);
    while line_width(&line) > room {
        let Some((text, _)) = line.last_mut() else { break };
        if text.pop().is_none() {
            line.pop();
        }
    }
    line.retain(|(text, _)| !text.is_empty());
    if width > 0 {
        let style = line.last().map_or_else(Style::new, |(_, style)| *style);
        line.push(("…".into(), style));
        if line_width(&line) > width {
            line.pop();
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::{AgentLimits, Shown, Source};
    use crate::ui::theme::{Depth, Palette, fill_in};
    use chrono::TimeDelta;
    use ratatui::style::Modifier;
    use unicode_width::UnicodeWidthStr;

    fn now() -> DateTime<Utc> {
        // A Tuesday.
        "2026-12-15T08:00:00Z".parse().unwrap()
    }

    fn zone() -> FixedOffset {
        FixedOffset::east_opt(3600).unwrap()
    }

    fn mono() -> Theme {
        Theme::build(Palette::Mono, Depth::Truecolor)
    }

    fn ember() -> Theme {
        Theme::build(Palette::Ember, Depth::Truecolor)
    }

    fn shown(used: f32, resets_in: TimeDelta) -> Shown {
        Shown {
            used_pct: used,
            resets_at: Some(now() + resets_in),
            source: Source::StatusLine,
            observed_at: now(),
        }
    }

    fn agent(agent: Agent, five_hour: Option<Shown>, weekly: Option<Shown>, quota: Option<Shown>) -> AgentLimits {
        AgentLimits {
            agent,
            five_hour,
            weekly,
            quota,
        }
    }

    /// Claude with `used` in its five-hour window and nothing else.
    fn claude_at(used: f32) -> LimitsView {
        LimitsView {
            agents: vec![agent(
                Agent::Claude,
                Some(shown(used, TimeDelta::minutes(100))),
                None,
                None,
            )],
        }
    }

    /// The fullest view: Claude and Codex with both windows (resets a day and more away), a
    /// Gemini hit.
    fn busy() -> LimitsView {
        let days = |d| TimeDelta::days(d) + TimeDelta::hours(1);
        LimitsView {
            agents: vec![
                agent(
                    Agent::Claude,
                    Some(shown(100.0, TimeDelta::minutes(100))),
                    Some(shown(41.0, days(1))),
                    None,
                ),
                agent(
                    Agent::Codex,
                    Some(shown(12.0, TimeDelta::minutes(185))),
                    Some(shown(3.0, days(5))),
                    None,
                ),
                agent(Agent::Gemini, None, None, Some(shown(100.0, TimeDelta::minutes(127)))),
            ],
        }
    }

    fn text(line: &DockLine) -> String {
        line.iter().map(|(s, _)| s.as_str()).collect()
    }

    /// The piece of `line` that holds `needle`.
    fn piece<'a>(line: &'a DockLine, needle: &str) -> &'a (String, Style) {
        line.iter()
            .find(|(s, _)| s.contains(needle))
            .unwrap_or_else(|| panic!("no {needle:?} in {:?}", text(line)))
    }

    /// The first line of Claude's in the full form, for `used` in five hours.
    fn claude_row(used: f32, theme: &Theme) -> DockLine {
        dock_lines(&claude_at(used), DockForm::Full, now(), zone(), 30, theme)
            .into_iter()
            .nth(1)
            .expect("a title, then claude's first row")
    }

    #[test]
    fn mono_marks_severity_without_colour() {
        let theme = mono();
        let bold = |used: f32, pct: &str| {
            let row = claude_row(used, &theme);
            piece(&row, pct).1.add_modifier.contains(Modifier::BOLD)
        };
        assert!(!bold(84.0, "84%"));
        assert!(bold(85.0, "85%"));
        assert!(bold(99.0, "99%"));
        assert!(!text(&claude_row(99.0, &theme)).contains('!'));
        let full = claude_row(100.0, &theme);
        assert!(text(&full).contains("!100%"), "{:?}", text(&full));
        assert!(piece(&full, "100%").1.add_modifier.contains(Modifier::BOLD));
        // In colour the colour says it.
        assert!(!text(&claude_row(100.0, &ember())).contains('!'));
    }

    #[test]
    fn dock_colours_follow_the_printed_percentage() {
        let theme = ember();
        for (used, printed, colour) in [
            (59.0, "59%", theme.good),
            (60.0, "60%", theme.warn),
            (84.0, "84%", theme.warn),
            (84.6, "85%", theme.bad),
            (85.0, "85%", theme.bad),
        ] {
            let row = claude_row(used, &theme);
            let (_, style) = piece(&row, printed);
            assert_eq!(style.fg, Some(colour), "{used} % prints {printed}: {:?}", text(&row));
            let bar = piece(&row, "█");
            assert_eq!(bar.1.fg, Some(colour), "the bar too, at {used} %");
            assert_eq!(fill_in(&theme, f64::from(used.round()) / 100.0), colour);
        }
    }

    fn widths(lines: &[DockLine]) -> Vec<usize> {
        lines.iter().map(|l| text(l).width()).collect()
    }

    /// Cells of the bar on `line`.
    fn bar_cells(line: &DockLine) -> usize {
        text(line).chars().filter(|c| *c == '█' || *c == '░').count()
    }

    #[test]
    fn every_dock_line_fits_its_width() {
        let kinds = [Agent::Claude, Agent::Codex, Agent::Gemini];
        for theme in [ember(), mono()] {
            for form in [DockForm::Full, DockForm::PerAgent, DockForm::OneLine] {
                for width in [30, 28, 20, 8, 1, 0] {
                    let lines = dock_lines(&busy(), form, now(), zone(), width, &theme);
                    assert_eq!(lines.len(), usize::from(form.rows(&kinds)), "{form:?}");
                    for w in widths(&lines) {
                        assert!(w <= usize::from(width), "{form:?} at {width}: {lines:?}");
                    }
                }
            }
            // At 30 `Wed 10:00` leaves the bar 4 cells; at 28 it shrinks to its minimum, and
            // the row that still does not fit is cut, never wrapped.
            let lines = dock_lines(&busy(), DockForm::Full, now(), zone(), 30, &theme);
            assert_eq!(bar_cells(&lines[1]), 4, "{:?}", text(&lines[1]));
            assert!(text(&lines[2]).ends_with("41% Wed 10:00"), "{:?}", text(&lines[2]));
            let lines = dock_lines(&busy(), DockForm::Full, now(), zone(), 28, &theme);
            assert_eq!(
                bar_cells(&lines[1]),
                usize::from(GAUGE_MIN_DOCK),
                "{:?}",
                text(&lines[1])
            );
            assert!(text(&lines[1]).contains("100%"), "{:?}", text(&lines[1]));
            assert!(text(&lines[2]).contains("41% Wed 10:"), "{:?}", text(&lines[2]));
        }
        // Labels with wide and combining characters are measured in cells, and cut safely.
        for label in [
            "クロード",
            "cla\u{301}ude",
            "e\u{301}\u{301}\u{301}",
            "漢字漢字漢字漢字漢字",
        ] {
            let names = |_| (label, label);
            for form in [DockForm::Full, DockForm::PerAgent, DockForm::OneLine] {
                for width in [30, 28, 9, 3, 2, 1] {
                    let lines = lines_named(&busy(), form, now(), zone(), width, &ember(), &names);
                    for w in widths(&lines) {
                        assert!(w <= usize::from(width), "{label:?} {form:?} at {width}: {lines:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_bars_match_the_spec_mockup() {
        // §6.5.9 at 30 columns: 62 % `███░`, 41 % `██░░`, 12 % `█░░░`, 3 % `░░░░`.
        let wed = TimeDelta::hours(24);
        let view = LimitsView {
            agents: vec![
                agent(
                    Agent::Claude,
                    Some(shown(62.0, TimeDelta::minutes(100))),
                    Some(shown(41.0, wed)),
                    None,
                ),
                agent(
                    Agent::Codex,
                    Some(shown(12.0, TimeDelta::minutes(185))),
                    Some(shown(3.0, wed)),
                    None,
                ),
            ],
        };
        let lines = dock_lines(&view, DockForm::Full, now(), zone(), 30, &ember());
        let bars: Vec<String> = lines[1..]
            .iter()
            .map(|l| text(l).chars().filter(|c| *c == '█' || *c == '░').collect())
            .collect();
        assert_eq!(bars, ["███░", "██░░", "█░░░", "░░░░"], "{lines:?}");
    }

    #[test]
    fn a_mono_hit_with_a_weekday_reset_fits_30() {
        let view = LimitsView {
            agents: vec![agent(
                Agent::Claude,
                None,
                Some(shown(100.0, TimeDelta::hours(24))),
                None,
            )],
        };
        let lines = dock_lines(&view, DockForm::Full, now(), zone(), 30, &mono());
        let row = text(&lines[2]);
        assert!(row.width() <= 30 && !row.contains('…'), "{row:?}");
        assert!(
            row.contains('!') && row.contains("100%") && row.ends_with("Wed 09:00"),
            "{row:?}"
        );
    }

    #[test]
    fn the_bar_uses_its_own_glyphs() {
        let theme = ember();
        let row = claude_row(50.0, &theme);
        let bar: String = text(&row).chars().filter(|c| "█░─┊▏▎▍▌▋▊▉#-".contains(*c)).collect();
        assert!(!bar.is_empty() && bar.chars().all(|c| c == '█' || c == '░'), "{bar:?}");
        assert!(bar.contains('█') && bar.contains('░'), "{bar:?}");
        assert_eq!(piece(&row, "░").1.fg, Some(theme.faint));
        // Mono keeps the same glyphs: they need no colour.
        let row = claude_row(50.0, &mono());
        assert!(text(&row).contains('█') && text(&row).contains('░'));
        // Empty at 0 %, full at 100 %.
        assert!(!text(&claude_row(0.0, &theme)).contains('█'));
        assert!(!text(&claude_row(100.0, &theme)).contains('░'));
    }
}
