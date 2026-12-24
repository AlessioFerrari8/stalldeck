//! stalldeck's own view of an agent session and of a pane: the types the deck, the list, the
//! inspector and the costs dialog read, and the small formatting helpers they share. Only three
//! modules name a stalltop type: the stats source, which converts stalltop's values into these
//! (the `From` impls in `stats.rs`), the pane matcher (`link.rs`), which reads stalltop's
//! sessions and process table, and `usage/`, which asks stalltop for the price of a message.

use crate::pty::Kind;
use chrono::{DateTime, Local, Utc};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use unicode_width::UnicodeWidthStr;

/// Working with nothing written to the transcript for this long reads as quiet.
pub const QUIET_AFTER_SECS: u64 = 5 * 60;

/// An agent stalldeck can run in a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Agent {
    Claude,
    Codex,
    Gemini,
}

impl Agent {
    /// The name stalltop gives the agent, and the first half of a session's key.
    pub fn label(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
            Agent::Gemini => "gemini",
        }
    }
}

/// Token counters. Gemini "thoughts" are billed as output and are added there.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub input: u64,
    pub output: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
    pub cache_read: u64,
}

impl TokenUsage {
    pub fn total(&self) -> u64 {
        // Counters can come from a transcript or over the wire: a total that does not fit is not wrapped.
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_write_5m)
            .saturating_add(self.cache_write_1h)
            .saturating_add(self.cache_read)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    /// Waiting on a human (permission prompt, question, dialog).
    NeedsYou {
        what: String,
        since: DateTime<Utc>,
    },
    /// Hit a usage limit. `reset_at` is None when the reset time could not be parsed.
    RateLimited {
        kind: String,
        reset_at: Option<DateTime<Utc>>,
    },
    /// Busy. `quiet_secs` = seconds since the transcript last changed.
    Working {
        quiet_secs: u64,
    },
    Idle,
    /// Process gone. Kept on screen for a few minutes.
    Dead {
        since: DateTime<Utc>,
    },
}

impl Status {
    /// Busy, but nothing written to the transcript for `QUIET_AFTER_SECS`.
    pub fn is_quiet(&self) -> bool {
        matches!(self, Status::Working { quiet_secs } if *quiet_secs >= QUIET_AFTER_SECS)
    }

    /// Sort rank: lower comes first on screen.
    pub fn rank(&self) -> u8 {
        match self {
            Status::NeedsYou { .. } => 0,
            Status::RateLimited { .. } => 1,
            Status::Working { .. } if self.is_quiet() => 2,
            Status::Working { .. } => 3,
            Status::Idle => 4,
            Status::Dead { .. } => 5,
        }
    }

    /// How an agent with this status waits for a person: its rank and since when, as far as that is
    /// known, for `app::next_waiting`. `None` when it goes on by itself.
    pub fn waits(&self) -> Option<(u8, Option<DateTime<Utc>>)> {
        match self {
            Status::NeedsYou { since, .. } => Some((self.rank(), Some(*since))),
            Status::RateLimited { .. } => Some((self.rank(), None)),
            Status::Working { .. } | Status::Idle | Status::Dead { .. } => None,
        }
    }

    /// Short label for the STATUS column.
    pub fn label(&self) -> &'static str {
        match self {
            Status::NeedsYou { .. } => "needs you",
            Status::RateLimited { .. } => "limited",
            Status::Working { .. } if self.is_quiet() => "quiet",
            Status::Working { .. } => "working",
            Status::Idle => "idle",
            Status::Dead { .. } => "ended",
        }
    }
}

/// What a pane is doing: what its program says of itself (`reported`), else what its session's files say and,
/// for the agents judged by their output (`busy`), whether it prints. `None` when nothing is known of it.
pub fn pane_status<'a>(
    reported: Option<&'a Status>,
    session: Option<&'a Status>,
    busy: Option<bool>,
    exited: bool,
) -> Option<&'a Status> {
    const WORKING: Status = Status::Working { quiet_secs: 0 };
    match (reported.filter(|_| !exited), session) {
        // A program that says it is idle does not know to say that it has hit a limit.
        (Some(Status::Idle), Some(limit @ Status::RateLimited { .. })) => return Some(limit),
        // Nor does its word of working say that anything still comes of it: a report is made once, and one that
        // hangs never takes it back. Its files say since when nothing was written.
        (Some(Status::Working { .. }), Some(session @ Status::Working { .. })) => return Some(session),
        (Some(reported), _) => return Some(reported),
        (None, _) => {}
    }
    let judged = busy.filter(|_| !exited);
    let judged = judged.map(|busy| if busy { &WORKING } else { &Status::Idle });
    match (session, judged) {
        // Its files say idle until something is written to them again.
        (Some(Status::Idle), Some(printing)) => Some(printing),
        (known, judged) => known.or(judged),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    Prompt,
    Tool,
    Reply,
    Error,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub at: DateTime<Utc>,
    pub kind: EventKind,
    pub text: String,
}

/// One agent session, as the transcripts describe it.
#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    /// Stable identity across polls: the agent's label and the session id (`claude:<id>`).
    pub key: String,
    pub id: String,
    pub project: String,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub status: Status,
    pub started_at: DateTime<Utc>,
    pub last_activity: DateTime<Utc>,
    pub tokens: TokenUsage,
    /// None when at least one message used a model with no known price.
    pub cost_usd: Option<f64>,
    pub last_tool: Option<String>,
    /// Tokens in the model's context at the latest message.
    pub context_tokens: u64,
    pub tool_counts: BTreeMap<String, u32>,
    pub files_touched: BTreeSet<PathBuf>,
    pub recent_events: Vec<Event>,
    /// Tokens per minute for the last 60 minutes, oldest first.
    pub tokens_per_minute: Vec<u64>,
    /// Its status is guessed from how long ago its log was written, which cannot tell that work has been
    /// finished. Only the daemon looks at this.
    pub by_silence: bool,
}

impl Session {
    /// A session of `agent` started at `started_at` in `cwd` that has recorded nothing yet:
    /// no tokens, no cost, no events, and an hour of empty minutes.
    pub fn new(agent: Agent, id: &str, cwd: &Path, started_at: DateTime<Utc>, status: Status) -> Session {
        Session {
            key: format!("{}:{id}", agent.label()),
            id: id.to_string(),
            project: project_name(cwd),
            cwd: cwd.to_path_buf(),
            model: None,
            status,
            started_at,
            last_activity: started_at,
            tokens: TokenUsage::default(),
            cost_usd: Some(0.0),
            last_tool: None,
            context_tokens: 0,
            tool_counts: BTreeMap::new(),
            files_touched: BTreeSet::new(),
            recent_events: Vec::new(),
            tokens_per_minute: vec![0; 60],
            by_silence: false,
        }
    }
}

/// A pane without its screen and its program: what the list, the titles, `ls` and a restart
/// read. The daemon describes its panes to the clients with these.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneState {
    pub id: u64,
    pub kind: Kind,
    pub cwd: PathBuf,
    /// Name given by the user, shown instead of the project.
    pub name: Option<String>,
    /// Window title the program set, or nothing.
    pub title: String,
    pub pid: Option<u32>,
    pub exited: bool,
    /// Exit code, once the program is gone and has been reaped.
    pub exit_code: Option<u32>,
    /// Rows and columns.
    pub size: (u16, u16),
    /// Lines of history above the live screen.
    pub history: u32,
    /// Id of the agent session last linked to this pane, kept for a resume after it exits.
    pub last_session: Option<String>,
    pub spawned_at: DateTime<Utc>,
    /// The workspace it belongs to, if any.
    pub workspace: Option<String>,
    /// Whether it is printing, for an agent whose files say too little (see `Kind::working_while_printing`).
    pub busy: Option<bool>,
}

/// What a pane's own program says of itself (spec §3.4), and what the daemon has kept of that.
#[derive(Debug, Clone, PartialEq)]
pub struct PaneReport {
    pub pane: u64,
    /// What it says it does, which beats what is read of it elsewhere. `None` when it says nothing.
    pub status: Option<Status>,
    /// It says that it failed.
    pub failed: bool,
    /// It has finished a piece of work that nobody has looked at yet.
    pub finished: bool,
}

/// One poll: when it ran and every session it found.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub at: DateTime<Utc>,
    pub sessions: Vec<Session>,
}

/// Last path component of a working directory, used as the project name.
pub fn project_name(cwd: &Path) -> String {
    cwd.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| cwd.to_string_lossy().into_owned())
}

/// One-line, length-limited version of a text for tables and event lists.
pub fn clip(s: &str, max: usize) -> String {
    let line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let cut: String = line.chars().take(max.saturating_sub(1)).collect();
    format!("{cut}…")
}

/// 950 -> "950", 41_234 -> "41k", 1_930_000 -> "1.9M".
pub fn tokens(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{}k", n / 1_000),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

pub fn cost(c: Option<f64>) -> String {
    c.map(|c| format!("${c:.2}")).unwrap_or_else(|| "?".into())
}

/// Compact age: "45s", "38m", "1h2m", "2d3h".
pub fn age(secs: i64) -> String {
    let s = secs.max(0);
    match s {
        0..=59 => format!("{s}s"),
        60..=3_599 => format!("{}m", s / 60),
        3_600..=86_399 => format!("{}h{}m", s / 3_600, s % 3_600 / 60),
        _ => format!("{}d{}h", s / 86_400, s % 86_400 / 3_600),
    }
}

/// Waiting time with seconds while under an hour: "2m14s".
pub fn wait(secs: i64) -> String {
    let s = secs.max(0);
    if s < 3_600 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        age(s)
    }
}

/// "claude-opus-5-5" -> "opus-5-5".
/// Model id without what every row would repeat: the `claude-` prefix, a date
/// snapshot suffix (`-20250929`) and `-preview`.
pub fn model(m: Option<&str>) -> String {
    let Some(m) = m else { return "—".into() };
    let m = m.strip_prefix("claude-").unwrap_or(m);
    let m = match m.rsplit_once('-') {
        Some((head, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => head,
        _ => m,
    };
    m.strip_suffix("-preview").unwrap_or(m).to_string()
}

/// Rows as aligned lines, two spaces between the columns. Those named in `right` are aligned there.
pub fn table<const N: usize>(rows: &[[String; N]], right: &[usize]) -> Vec<String> {
    let widths: [usize; N] = std::array::from_fn(|c| rows.iter().map(|r| r[c].width()).max().unwrap_or(0));
    let line = |row: &[String; N]| {
        let cells = row.iter().zip(widths).enumerate().map(|(c, (text, width))| {
            let blank = " ".repeat(width - text.width());
            if right.contains(&c) {
                blank + text
            } else {
                format!("{text}{blank}")
            }
        });
        cells.collect::<Vec<_>>().join("  ").trim_end().to_string()
    };
    rows.iter().map(line).collect()
}

/// Text for the NEEDS YOU panel and the detail header.
pub fn status_detail(status: &Status, now: DateTime<Utc>) -> String {
    match status {
        Status::NeedsYou { what, since } => format!("{what} · waiting {}", wait((now - *since).num_seconds())),
        Status::RateLimited {
            kind,
            reset_at: Some(r),
        } if *r > now => format!(
            "{kind} limit · resets {} (in {})",
            r.with_timezone(&Local).format("%H:%M"),
            age((*r - now).num_seconds())
        ),
        Status::RateLimited {
            kind,
            reset_at: Some(_),
        } => format!("{kind} limit · reset passed, can resume"),
        Status::RateLimited { kind, reset_at: None } => format!("{kind} limit · reset time unknown"),
        Status::Working { quiet_secs } if status.is_quiet() => {
            format!("working · quiet for {}", age(*quiet_secs as i64))
        }
        Status::Working { .. } => "working".into(),
        Status::Idle => "idle".into(),
        Status::Dead { since } => format!("ended {} ago", age((now - *since).num_seconds())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_is_aligned() {
        let row = |cells: [&str; 3]| cells.map(String::from);
        let rows = [row(["a", "1", ""]), row(["数", "234", "x"]), row(["bcd", "", "yz"])];
        assert_eq!(table(&rows, &[1]), ["a      1", "数   234  x", "bcd       yz"]);
        assert!(table::<3>(&[], &[]).is_empty());
    }

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    #[test]
    fn numbers() {
        assert_eq!(tokens(950), "950");
        assert_eq!(tokens(412_345), "412k");
        assert_eq!(tokens(1_930_000), "1.9M");
        assert_eq!(cost(Some(1.834)), "$1.83");
        assert_eq!(cost(None), "?");
    }

    #[test]
    fn durations() {
        assert_eq!(age(45), "45s");
        assert_eq!(age(38 * 60), "38m");
        assert_eq!(age(3_720), "1h2m");
        assert_eq!(age(2 * 86_400 + 3 * 3_600), "2d3h");
        assert_eq!(wait(134), "2m14s");
        assert_eq!(age(-5), "0s");
    }

    #[test]
    fn details() {
        let now = utc("2026-09-26T12:00:00Z");
        let s = Status::RateLimited {
            kind: "session".into(),
            reset_at: Some(utc("2026-09-26T13:12:00Z")),
        };
        assert!(status_detail(&s, now).ends_with("(in 1h12m)"));
        let s = Status::RateLimited {
            kind: "session".into(),
            reset_at: Some(utc("2026-09-26T11:00:00Z")),
        };
        assert_eq!(status_detail(&s, now), "session limit · reset passed, can resume");
        let s = Status::NeedsYou {
            what: "permission: Bash".into(),
            since: utc("2026-09-26T11:57:46Z"),
        };
        assert_eq!(status_detail(&s, now), "permission: Bash · waiting 2m14s");
    }

    #[test]
    fn model_names() {
        assert_eq!(model(Some("claude-opus-5-5")), "opus-5-5");
        assert_eq!(model(Some("gemini-2.5-pro")), "gemini-2.5-pro");
        assert_eq!(model(Some("claude-sonnet-4-5-20250929")), "sonnet-4-5");
        assert_eq!(model(Some("gemini-3.1-pro-preview")), "gemini-3.1-pro");
        assert_eq!(model(None), "—");
    }

    #[test]
    fn clip_flattens_and_cuts() {
        assert_eq!(clip("a\n  b", 10), "a b");
        assert_eq!(clip("abcdefghij", 5), "abcd…");
    }

    #[test]
    fn project_name_is_the_last_component() {
        // stalltop tests it through `into_session`: "/p/demo" is project "demo".
        assert_eq!(project_name(Path::new("/p/demo")), "demo");
        assert_eq!(project_name(Path::new("/")), "/");
    }

    #[test]
    fn a_long_quiet_spell_ranks_and_reads_as_quiet() {
        let quiet = Status::Working {
            quiet_secs: QUIET_AFTER_SECS,
        };
        let busy = Status::Working { quiet_secs: 0 };
        assert!(quiet.is_quiet() && !busy.is_quiet());
        assert_eq!((quiet.rank(), quiet.label()), (2, "quiet"));
        assert_eq!((busy.rank(), busy.label()), (3, "working"));
        assert_eq!(Status::Idle.rank(), 4);
        assert_eq!(
            status_detail(&quiet, utc("2026-09-26T12:00:00Z")),
            "working · quiet for 5m"
        );
    }

    #[test]
    fn a_new_session_has_nothing_recorded_yet() {
        let at = utc("2026-09-26T12:00:00Z");
        let s = Session::new(Agent::Gemini, "g1", Path::new("/work/web"), at, Status::Idle);
        assert_eq!((s.key.as_str(), s.project.as_str()), ("gemini:g1", "web"));
        assert_eq!((s.last_activity, s.cost_usd, s.tokens.total()), (at, Some(0.0), 0));
        assert_eq!(s.tokens_per_minute, vec![0; 60]);
    }

    #[test]
    fn total_adds_every_counter() {
        let t = TokenUsage {
            input: 1,
            output: 2,
            cache_write_5m: 3,
            cache_write_1h: 4,
            cache_read: 5,
        };
        assert_eq!(t.total(), 15);
    }

    #[test]
    fn a_total_of_tokens_that_does_not_fit_does_not_wrap() {
        let t = TokenUsage {
            input: u64::MAX,
            output: 1,
            ..TokenUsage::default()
        };
        assert_eq!(t.total(), u64::MAX);
    }

    #[test]
    fn what_a_program_says_beats_what_is_read_of_it_but_for_a_limit() {
        let working = Status::Working { quiet_secs: 0 };
        let idle = Status::Idle;
        let limit = Status::RateLimited {
            kind: "5-hour".into(),
            reset_at: None,
        };
        let asks = Status::NeedsYou {
            what: "input".into(),
            since: Utc::now(),
        };
        assert_eq!(pane_status(Some(&asks), Some(&working), None, false), Some(&asks));
        assert_eq!(pane_status(Some(&idle), Some(&working), Some(true), false), Some(&idle));
        assert_eq!(pane_status(Some(&working), Some(&limit), None, false), Some(&working));
        assert_eq!(pane_status(Some(&idle), Some(&limit), None, false), Some(&limit));
        assert_eq!(pane_status(Some(&asks), None, None, false), Some(&asks));
        assert_eq!(pane_status(Some(&asks), None, None, true), None, "its program is gone");
    }

    #[test]
    fn a_report_of_working_does_not_hide_that_the_session_has_gone_quiet() {
        let working = Status::Working { quiet_secs: 0 };
        let quiet = Status::Working {
            quiet_secs: QUIET_AFTER_SECS,
        };
        assert_eq!(pane_status(Some(&working), Some(&quiet), None, false), Some(&quiet));
        assert_eq!(
            pane_status(Some(&working), Some(&Status::Idle), None, false),
            Some(&working)
        );
    }
}
