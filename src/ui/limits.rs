//! The lines on the limits (spec §6.5.9). Pure: the clock, the zone and the theme are passed in, so a test can
//! build them in any palette without touching the theme in use.

use super::spans_width;
use super::theme::{Theme, fill_in};
use crate::limits::{AgentLimits, LimitAgent, LimitsView, Shown, age_label, reset_label};
use chrono::{DateTime, FixedOffset, Utc};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

/// From this percentage on, when a window ends says more than how full the other one is.
const NEARLY: u32 = 85;

/// The lines, `rows` at most and each at most `width` cells wide: one for each agent of `view`, which says
/// `no data` where nothing is known of it, or one for all of them where there is no room for that.
pub fn dock_lines(
    view: &LimitsView,
    rows: usize,
    now: DateTime<Utc>,
    zone: FixedOffset,
    width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let cx = Ctx { now, zone, theme };
    let agents: Vec<&AgentLimits> = view.agents.iter().collect();
    if agents.is_empty() || rows == 0 {
        return Vec::new();
    }
    if agents.len() > rows {
        return cx.one_line(agents, width).into_iter().collect();
    }
    let names = agents.iter().map(|a| a.agent.label().len()).max().unwrap_or(0);
    let lines = agents.iter().filter_map(|a| {
        let name = Span::styled(format!("{:<names$}  ", a.agent.label()), cx.muted());
        let room = width.saturating_sub(name.width());
        let mut spans = first_that_fits(cx.agent(a), room)?.spans;
        spans.insert(0, name);
        Some(Line::from(spans))
    });
    lines.collect()
}

/// The first of `lines` that has no more than `width` cells: they go from the one that says most to the
/// shortest.
fn first_that_fits(lines: Vec<Vec<Span<'static>>>, width: usize) -> Option<Line<'static>> {
    lines
        .into_iter()
        .find(|line| spans_width(line) <= width)
        .map(Line::from)
}

/// What the lines are drawn at and with.
struct Ctx<'a> {
    now: DateTime<Utc>,
    zone: FixedOffset,
    theme: &'a Theme,
}

impl Ctx<'_> {
    fn muted(&self) -> Style {
        Style::new().fg(self.theme.muted)
    }

    /// The percentage as it is printed, which is also what it is coloured by.
    fn pct(shown: &Shown) -> u32 {
        shown.used_pct.round().clamp(0.0, 100.0) as u32
    }

    /// `62%` in the colour of how full that is, bold from 85 %, and dimmed once it is old.
    fn figure(&self, shown: &Shown) -> Span<'static> {
        let pct = Self::pct(shown);
        let mut style = Style::new().fg(fill_in(self.theme, f64::from(pct) / 100.0));
        if pct >= NEARLY {
            style = style.add_modifier(Modifier::BOLD);
        }
        if shown.stale(self.now) {
            style = style.add_modifier(Modifier::DIM);
        }
        Span::styled(format!("{pct}%"), style)
    }

    fn window(&self, label: &'static str, shown: &Shown) -> Vec<Span<'static>> {
        vec![Span::styled(format!("{label} "), self.muted()), self.figure(shown)]
    }

    /// What can be said of `agent`, from the most to the least.
    fn agent(&self, agent: &AgentLimits) -> Vec<Vec<Span<'static>>> {
        let Some((label, most)) = most_used(agent) else {
            return vec![vec![Span::styled("no data", self.muted())]];
        };
        let with = |mut spans: Vec<Span<'static>>, more: String| {
            spans.push(Span::styled(more, self.muted()));
            spans
        };
        let short = if label.is_empty() {
            let style = self.figure(&most).style;
            vec![Span::styled("at its limit", style)]
        } else {
            self.window(label, &most)
        };
        // An old percentage says its age before anything else, or it would read like a fresh one. A hit
        // holds until it ends, whenever it was read.
        let age = (!label.is_empty() && most.stale(self.now)).then(|| age_label(most.observed_at, self.now));
        let mut lines = Vec::new();
        if let (Some(five_hour), Some(weekly)) = (agent.five_hour, agent.weekly)
            && Self::pct(&most) < NEARLY
        {
            let mut both = self.window("5h", &five_hour);
            both.push(Span::styled(" · ", Style::new().fg(self.theme.faint)));
            both.extend(self.window("wk", &weekly));
            lines.push(match &age {
                Some(age) => with(both, format!(" · {age}")),
                None => both,
            });
        }
        if let Some(age) = &age {
            if let Some(at) = most.resets_at {
                let at = reset_label(at, self.now, self.zone);
                lines.push(with(short.clone(), format!(" · {age} · resets {at}")));
            }
            lines.push(with(short.clone(), format!(" · {age}")));
            lines.push(with(short.clone(), format!(" {age}")));
        }
        if let Some(at) = most.resets_at {
            let at = reset_label(at, self.now, self.zone);
            lines.push(with(short.clone(), format!(" · resets {at}")));
            lines.push(with(short.clone(), format!(" · {at}")));
            // Of a limit that was hit, when it ends says more than the words for it.
            if label.is_empty() {
                let style = self.figure(&most).style;
                lines.push(with(vec![Span::styled("limit", style)], format!(" · {at}")));
            }
        }
        lines.push(short);
        lines
    }

    /// One line for `agents` in `width` cells: closer together where that is what it takes, then without those
    /// of which nothing is known, then without the least used of them.
    fn one_line(&self, mut agents: Vec<&AgentLimits>, width: usize) -> Option<Line<'static>> {
        // `None` is the least.
        let used = |a: &AgentLimits| most_used(a).map(|(_, most)| Self::pct(&most));
        while !agents.is_empty() {
            let lines = [" · ", "  "].map(|apart| self.all(&agents, apart));
            if let Some(line) = first_that_fits(lines.into(), width) {
                return Some(line);
            }
            let least = (0..agents.len()).min_by_key(|&i| used(agents[i]))?;
            agents.remove(least);
        }
        None
    }

    /// `cl 62% · cx 12% · ge –`: the highest of each, with `apart` between two.
    fn all(&self, agents: &[&AgentLimits], apart: &'static str) -> Vec<Span<'static>> {
        let mut spans = Vec::new();
        for agent in agents {
            if !spans.is_empty() {
                spans.push(Span::styled(apart, Style::new().fg(self.theme.faint)));
            }
            spans.push(Span::styled(format!("{} ", short_name(agent.agent)), self.muted()));
            spans.push(match most_used(agent) {
                Some((_, most)) => self.figure(&most),
                None => Span::styled("–", self.muted()),
            });
        }
        spans
    }
}

/// An agent's name where there is one line for all.
fn short_name(agent: LimitAgent) -> &'static str {
    match agent {
        LimitAgent::Claude => "cl",
        LimitAgent::Codex => "cx",
        LimitAgent::Gemini => "ge",
        LimitAgent::Agy => "ag",
        LimitAgent::Opencode => "oc",
    }
}

/// The figure of the agent that says most: that it has hit a limit, which has no name, or else its most-used
/// window with its label; the five-hour one on a tie.
fn most_used(a: &AgentLimits) -> Option<(&'static str, Shown)> {
    if let Some(quota) = a.quota {
        return Some(("", quota));
    }
    let windows = [("5h", a.five_hour), ("wk", a.weekly), ("day", a.daily)];
    let known = windows
        .into_iter()
        .rev()
        .filter_map(|(label, shown)| Some((label, shown?)));
    // `max_by` keeps the last of equals, and the first is wanted.
    known.max_by(|a, b| a.1.used_pct.total_cmp(&b.1.used_pct))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::Source;
    use crate::ui::theme::{Depth, Palette};
    use chrono::TimeDelta;

    fn now() -> DateTime<Utc> {
        // A Tuesday.
        "2026-12-15T08:00:00Z".parse().unwrap()
    }

    fn mono() -> Theme {
        Theme::build(Palette::Mono, Depth::Truecolor)
    }

    fn ember() -> Theme {
        Theme::build(Palette::Ember, Depth::Truecolor)
    }

    fn shown(used: f32, resets_in: TimeDelta) -> Option<Shown> {
        Some(Shown {
            used_pct: used,
            resets_at: Some(now() + resets_in),
            source: Source::StatusLine,
            observed_at: now(),
        })
    }

    fn agent(agent: LimitAgent, five_hour: Option<Shown>, weekly: Option<Shown>, quota: Option<Shown>) -> AgentLimits {
        AgentLimits {
            agent,
            five_hour,
            weekly,
            quota,
            daily: None,
        }
    }

    const SOON: TimeDelta = TimeDelta::minutes(100);
    const TOMORROW: TimeDelta = TimeDelta::hours(24);

    fn claude(five_hour: f32, weekly: f32) -> AgentLimits {
        agent(
            LimitAgent::Claude,
            shown(five_hour, SOON),
            shown(weekly, TOMORROW),
            None,
        )
    }

    fn lines(agents: Vec<AgentLimits>, rows: usize, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let zone = FixedOffset::east_opt(3600).unwrap();
        dock_lines(&LimitsView { agents }, rows, now(), zone, width, theme)
    }

    fn texts(agents: Vec<AgentLimits>, rows: usize, width: usize) -> Vec<String> {
        lines(agents, rows, width, &ember())
            .iter()
            .map(Line::to_string)
            .collect()
    }

    fn unknown(of: LimitAgent) -> AgentLimits {
        agent(of, None, None, None)
    }

    #[test]
    fn every_agent_is_named_and_one_with_no_figure_says_no_data() {
        assert!(texts(vec![], 9, 29).is_empty());
        let codex = agent(LimitAgent::Codex, shown(12.0, SOON), None, None);
        let three = || vec![unknown(LimitAgent::Claude), codex, unknown(LimitAgent::Opencode)];
        assert_eq!(
            texts(three(), 9, 29),
            ["claude    no data", "codex     5h 12% · 1h40m", "opencode  no data"]
        );
        assert!(texts(three(), 0, 29).is_empty(), "no room");
        // In one line a dash stands for no data, and those agents are the first to go.
        assert_eq!(texts(three(), 1, 29), ["cl – · cx 12% · oc –"]);
        assert_eq!(texts(three(), 1, 14), ["cx 12% · oc –"]);
        assert_eq!(texts(three(), 1, 6), ["cx 12%"]);
    }

    #[test]
    fn both_windows_are_shown_until_one_is_nearly_full() {
        assert_eq!(texts(vec![claude(62.0, 41.0)], 2, 29), ["claude  5h 62% · wk 41%"]);
        assert_eq!(
            texts(vec![claude(90.0, 41.0)], 2, 29),
            ["claude  5h 90% · resets 1h40m"]
        );
        assert_eq!(texts(vec![claude(90.0, 41.0)], 2, 23), ["claude  5h 90% · 1h40m"]);
        assert_eq!(texts(vec![claude(12.0, 91.0)], 2, 29), ["claude  wk 91% · Wed 09:00"]);
        assert_eq!(texts(vec![claude(12.0, 91.0)], 2, 16), ["claude  wk 91%"]);
    }

    #[test]
    fn a_hit_says_so_and_when_it_ends() {
        let mut hit = claude(12.0, 3.0);
        hit.quota = shown(100.0, TimeDelta::minutes(127));
        assert_eq!(texts(vec![hit], 2, 29), ["claude  at its limit · 2h07m"]);
        assert_eq!(texts(vec![hit], 2, 23), ["claude  limit · 2h07m"]);
        assert_eq!(texts(vec![hit], 2, 20), ["claude  at its limit"]);
        // The longest name leaves the least room, and when it ends is still said.
        hit.agent = LimitAgent::Opencode;
        assert_eq!(texts(vec![hit], 2, 29), ["opencode  limit · 2h07m"]);
        assert_eq!(texts(vec![hit], 2, 23), ["opencode  limit · 2h07m"]);
    }

    #[test]
    fn a_daily_figure_is_a_percentage_and_not_a_hit() {
        let mut gemini = unknown(LimitAgent::Gemini);
        gemini.daily = shown(12.0, SOON).map(|s| Shown { resets_at: None, ..s });
        assert_eq!(texts(vec![gemini], 2, 29), ["gemini  day 12%"]);
    }

    #[test]
    fn an_old_figure_has_its_age_and_is_dim() {
        let mut old = claude(62.0, 41.0);
        for shown in [&mut old.five_hour, &mut old.weekly].into_iter().flatten() {
            shown.observed_at = now() - TimeDelta::minutes(14);
        }
        assert_eq!(texts(vec![old], 2, 40), ["claude  5h 62% · wk 41% · 14m ago"]);
        let line = &lines(vec![old], 2, 29, &ember())[0];
        let figure = line.spans.iter().find(|s| s.content == "62%").unwrap();
        assert!(figure.style.add_modifier.contains(Modifier::DIM));
    }

    /// `agent` as it was `ago`.
    fn seen(mut agent: AgentLimits, ago: TimeDelta) -> AgentLimits {
        let windows = [&mut agent.five_hour, &mut agent.weekly, &mut agent.quota];
        for shown in windows.into_iter().flatten() {
            shown.observed_at = now() - ago;
        }
        agent
    }

    #[test]
    fn an_old_figure_says_its_age_before_anything_else() {
        let week_old = || {
            let codex = agent(LimitAgent::Codex, None, shown(40.0, TOMORROW), None);
            seen(codex, TimeDelta::days(6))
        };
        assert_eq!(texts(vec![week_old()], 2, 29), ["codex  wk 40% · 6d ago"]);
        assert_eq!(
            texts(vec![week_old()], 2, 200),
            ["codex  wk 40% · 6d ago · resets Wed 09:00"]
        );
        // Beside the longest name on a narrow screen, the dot makes way.
        let beside = vec![week_old(), unknown(LimitAgent::Opencode)];
        assert_eq!(texts(beside, 2, 23)[0], "codex     wk 40% 6d ago");
        // It is worth more than the other window, and than when this one ends.
        let both = seen(claude(62.0, 41.0), TimeDelta::hours(4));
        assert_eq!(texts(vec![both], 2, 29), ["claude  5h 62% · 4h ago"]);
        let nearly = seen(claude(90.0, 41.0), TimeDelta::hours(4));
        assert_eq!(texts(vec![nearly], 2, 29), ["claude  5h 90% · 4h ago"]);
        // A hit holds until it ends, however long ago it was read.
        let mut hit = claude(12.0, 3.0);
        hit.quota = shown(100.0, TimeDelta::minutes(127));
        let hit = seen(hit, TimeDelta::hours(4));
        assert_eq!(texts(vec![hit], 2, 29), ["claude  at its limit · 2h07m"]);
    }

    #[test]
    fn agents_share_a_line_where_there_is_no_room_for_each() {
        let three = || {
            vec![
                claude(62.0, 41.0),
                agent(LimitAgent::Codex, shown(12.0, SOON), shown(3.0, TOMORROW), None),
                agent(LimitAgent::Gemini, None, None, shown(100.0, SOON)),
            ]
        };
        assert_eq!(texts(three(), 3, 29)[2], "gemini  at its limit · 1h40m");
        assert_eq!(texts(three(), 2, 29), ["cl 62% · cx 12% · ge 100%"]);
        // The list of a screen 80 columns wide has 23 cells for them.
        assert_eq!(texts(three(), 2, 23), ["cl 62%  cx 12%  ge 100%"]);
        // And then the least used goes first.
        assert_eq!(texts(three(), 2, 22), ["cl 62% · ge 100%"]);
        assert_eq!(texts(three(), 2, 7), ["ge 100%"]);
        assert!(texts(three(), 2, 6).is_empty());
    }

    #[test]
    fn no_line_is_wider_than_its_room() {
        let mut hit = claude(100.0, 100.0);
        for quota in [None, shown(100.0, TOMORROW)] {
            hit.quota = quota;
            for width in 0..40 {
                for rows in 1..3 {
                    let agents = vec![hit, agent(LimitAgent::Gemini, None, None, shown(100.0, SOON))];
                    let lines = lines(agents, rows, width, &mono());
                    assert!(lines.iter().all(|l| l.width() <= width), "{width}: {lines:?}");
                }
            }
        }
    }

    #[test]
    fn a_figure_has_the_colour_of_what_it_prints() {
        for theme in [ember(), mono()] {
            for (used, printed, colour, bold) in [
                (59.0, "59%", theme.muted, false),
                (60.0, "60%", theme.warn, false),
                (84.0, "84%", theme.warn, false),
                (84.6, "85%", theme.bad, true),
            ] {
                let line = &lines(vec![claude(used, 0.0)], 1, 29, &theme)[0];
                let figure = line.spans.iter().find(|s| s.content == printed).unwrap();
                assert_eq!(figure.style.fg, Some(colour), "{printed}");
                assert_eq!(figure.style.add_modifier.contains(Modifier::BOLD), bold, "{printed}");
            }
        }
    }
}
