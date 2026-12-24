//! Codex CLI: liveness from running processes, activity from the rollout files in
//! `sessions/YYYY/MM/DD/rollout-*.jsonl`. Codex does not persist approval prompts, so
//! sessions are working / idle / limited / ended.

use super::pair::{Log, SLACK, Writer, pair};
use super::{ProviderReport, RESCAN_EVERY, clip, local_day, modified_on, mtime};
use crate::limits::LimitHit;
use crate::model::{Activity, Agent, DayTotals, Event, EventKind, ProviderState, Session, TokenUsage, into_session};
use crate::pricing::cost_usd;
use crate::procfs::{ProcInfo, ProcessTable};
use crate::status::{codex_status, keep_dead};
use crate::tail::JsonlTail;
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Subcommands that do not run a session in the process's directory.
const NOT_SESSIONS: [&str; 12] = [
    "login",
    "logout",
    "mcp",
    "mcp-server",
    "plugin",
    "app-server",
    "app",
    "remote-control",
    "completion",
    "update",
    "tcp-tunnel",
    "agents",
];

/// Codex counters are cumulative for the thread. Each update is turned into the
/// difference with the previous one, so repeated or duplicated records (a
/// `token_count` event and a `token_usage_record` for the same response) bill nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Counters {
    input: u64,
    cached: u64,
    cache_write: u64,
    output: u64,
}

impl Counters {
    fn parse(v: &Value) -> Option<Self> {
        if !v.is_object() {
            return None;
        }
        let n = |k: &str| v[k].as_i64().unwrap_or(0).max(0) as u64;
        Some(Self {
            input: n("input_tokens"),
            cached: n("cached_input_tokens"),
            cache_write: n("cache_write_input_tokens"),
            output: n("output_tokens"),
        })
    }

    fn total(&self) -> u64 {
        self.input + self.output
    }

    /// `self` minus `prev`. When the total went down the thread was reset (or the
    /// file rewritten): `self` counts from zero.
    fn since(&self, prev: &Counters) -> Counters {
        if self.total() < prev.total() {
            return *self;
        }
        Counters {
            input: self.input.saturating_sub(prev.input),
            cached: self.cached.saturating_sub(prev.cached),
            cache_write: self.cache_write.saturating_sub(prev.cache_write),
            output: self.output.saturating_sub(prev.output),
        }
    }

    /// `input_tokens` includes cached input and cache writes. Reasoning tokens are
    /// part of `output_tokens`.
    fn usage(&self) -> TokenUsage {
        TokenUsage {
            input: self.input.saturating_sub(self.cached + self.cache_write),
            output: self.output,
            cache_write_5m: self.cache_write,
            cache_read: self.cached,
            ..Default::default()
        }
    }
}

/// Everything stalltop derives from one rollout file.
#[derive(Debug, Default)]
pub struct Rollout {
    pub thread_id: Option<String>,
    /// Set for subagent threads.
    pub parent: Option<String>,
    pub cwd: Option<PathBuf>,
    pub started_at: Option<DateTime<Utc>>,
    pub activity: Activity,
    /// Set while the last rate-limit snapshot says a limit is reached.
    pub limit: Option<LimitHit>,
    /// Whether the last turn that the log names is still running, and since when it says so.
    turn: Option<(bool, DateTime<Utc>)>,
    counters: Counters,
    pub skipped_lines: u64,
}

impl Rollout {
    /// One line: `{"timestamp":…,"type":…,"payload":{…}}`.
    pub fn ingest(&mut self, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            self.skipped_lines += 1;
            return;
        };
        let Some(ts) = v["timestamp"].as_str().and_then(|s| s.parse::<DateTime<Utc>>().ok()) else {
            self.skipped_lines += 1;
            return;
        };
        let p = &v["payload"];
        match v["type"].as_str() {
            Some("session_meta") => {
                self.thread_id = p["id"].as_str().map(String::from);
                self.parent = p["parent_thread_id"].as_str().map(String::from);
                self.cwd = p["cwd"].as_str().map(PathBuf::from);
                self.started_at = p["timestamp"].as_str().and_then(|s| s.parse().ok()).or(Some(ts));
            }
            Some("turn_context") => {
                if let Some(m) = p["model"].as_str() {
                    self.activity.model = Some(m.to_string());
                }
                self.activity.touch(ts);
            }
            Some("token_usage_record") => self.add_counters(ts, &p["thread_token_usage"]),
            Some("event_msg") if p["type"] == "token_count" => {
                self.add_counters(ts, &p["info"]["total_token_usage"]);
                if p["rate_limits"].is_object() {
                    self.limit = limit_hit(&p["rate_limits"]);
                }
            }
            Some("event_msg") => {
                match p["type"].as_str() {
                    Some("task_started" | "turn_started") => self.turn = Some((true, ts)),
                    Some("task_complete" | "turn_complete" | "turn_aborted") => self.turn = Some((false, ts)),
                    _ => {}
                }
                self.activity.touch(ts);
            }
            Some("response_item") => self.response_item(ts, p),
            Some(_) => self.activity.touch(ts),
            None => self.skipped_lines += 1,
        }
    }

    fn add_counters(&mut self, ts: DateTime<Utc>, v: &Value) {
        let Some(now) = Counters::parse(v) else {
            self.activity.touch(ts);
            return;
        };
        let delta = now.since(&self.counters);
        self.counters = now;
        if delta.total() == 0 {
            self.activity.touch(ts);
            return;
        }
        let usage = delta.usage();
        let cost = self.activity.model.as_deref().and_then(|m| cost_usd(m, &usage));
        self.activity.add_usage(ts, &usage, cost);
        // A new response means the limit no longer blocks the session.
        self.limit = None;
    }

    fn response_item(&mut self, ts: DateTime<Utc>, p: &Value) {
        let a = &mut self.activity;
        match p["type"].as_str() {
            Some("message") => {
                let text = message_text(&p["content"]);
                let kind = match p["role"].as_str() {
                    Some("user") if is_prompt(&text) => EventKind::Prompt,
                    Some("assistant") if !text.trim().is_empty() => EventKind::Reply,
                    _ => return a.touch(ts),
                };
                a.push_event(Event {
                    at: ts,
                    kind,
                    text: clip(&text, 120),
                });
            }
            Some("function_call") => {
                let args: Value = p["arguments"]
                    .as_str()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or_default();
                let name = p["name"].as_str().unwrap_or("tool");
                let desc = match (
                    command(&args["command"]).or(command(&args["cmd"])),
                    args["path"].as_str(),
                ) {
                    (Some(c), _) => clip(&format!("{name} {c}"), 60),
                    (None, Some(f)) => format!("{name} {}", base(f)),
                    _ => name.to_string(),
                };
                tool(a, ts, name, desc);
            }
            Some("local_shell_call") => {
                let desc = command(&p["action"]["command"])
                    .map(|c| clip(&format!("shell {c}"), 60))
                    .unwrap_or_else(|| "shell".into());
                tool(a, ts, "shell", desc);
            }
            Some("custom_tool_call") => {
                let name = p["name"].as_str().unwrap_or("tool");
                let input = p["input"].as_str().unwrap_or_default();
                let files = patched_files(input);
                let desc = match files.first() {
                    Some(f) => format!("{name} {}", base(f)),
                    None => name.to_string(),
                };
                a.files_touched.extend(files.into_iter().map(PathBuf::from));
                tool(a, ts, name, desc);
            }
            Some("web_search_call") => tool(a, ts, "web_search", "web_search".into()),
            _ => a.touch(ts),
        }
    }
}

fn tool(a: &mut Activity, ts: DateTime<Utc>, name: &str, desc: String) {
    *a.tool_counts.entry(name.to_string()).or_default() += 1;
    a.last_tool = Some(desc.clone());
    a.push_event(Event {
        at: ts,
        kind: EventKind::Tool,
        text: desc,
    });
}

/// `["bash","-lc","cargo test"]` → `cargo test`; a plain string as is.
fn command(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Array(parts) => {
            let parts: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
            match parts.as_slice() {
                [shell, flag, script] if is_shell(shell) && flag.starts_with('-') => Some(script.to_string()),
                [] => None,
                p => Some(p.join(" ")),
            }
        }
        _ => None,
    }
}

fn is_shell(s: &str) -> bool {
    matches!(base(s).as_str(), "bash" | "sh" | "zsh" | "dash")
}

fn base(p: &str) -> String {
    Path::new(p)
        .file_name()
        .map(|b| b.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string())
}

/// Files named in an `apply_patch` input (`*** Add File: <path>`, …).
pub fn patched_files(patch: &str) -> Vec<String> {
    patch
        .lines()
        .filter_map(|l| {
            [
                "*** Add File: ",
                "*** Update File: ",
                "*** Delete File: ",
                "*** Move to: ",
            ]
            .iter()
            .find_map(|h| l.strip_prefix(h))
        })
        .map(|f| f.trim().to_string())
        .collect()
}

/// Text of `input_text` / `output_text` parts.
fn message_text(c: &Value) -> String {
    c.as_array()
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

/// Codex also stores injected context as user messages: the environment block,
/// AGENTS.md and other instructions, all starting with a tag or a heading.
fn is_prompt(text: &str) -> bool {
    let t = text.trim_start();
    !t.is_empty() && !t.starts_with('<') && !t.starts_with("# AGENTS.md")
}

/// A rate-limit snapshot: Some when a window is used up or the server says a limit is
/// reached. The kind comes from the window length.
pub fn limit_hit(rl: &Value) -> Option<LimitHit> {
    let windows = [&rl["primary"], &rl["secondary"]];
    let full = windows
        .iter()
        .filter(|w| w["used_percent"].as_f64().is_some_and(|p| p >= 100.0))
        .max_by_key(|w| w["resets_at"].as_i64().unwrap_or(0));
    let reached = rl["rate_limit_reached_type"].is_string();
    if full.is_none() && !reached {
        return None;
    }
    let w = full.copied().unwrap_or(&Value::Null);
    let kind = match w["window_minutes"].as_i64() {
        Some(300) => "5-hour".to_string(),
        Some(10_080) => "weekly".to_string(),
        Some(m) if m > 0 && m % 1440 == 0 => format!("{}-day", m / 1440),
        Some(m) if m > 0 && m % 60 == 0 => format!("{}-hour", m / 60),
        _ => "usage".to_string(),
    };
    let reset_at = w["resets_at"].as_i64().and_then(|s| Utc.timestamp_opt(s, 0).single());
    Some(LimitHit { kind, reset_at })
}

/// The native binary (`codex`), or the npm wrapper (`node …/bin/codex.js`).
pub fn is_codex(argv: &[String]) -> bool {
    let Some(first) = argv.first() else { return false };
    let (cmd, rest) = if base(first) == "codex" {
        (true, &argv[1..])
    } else if super::gemini::is_runtime(&base(first))
        && argv
            .get(1)
            .is_some_and(|a| matches!(base(a).as_str(), "codex" | "codex.js") || a.contains("@openai/codex"))
    {
        (true, &argv[2..])
    } else {
        (false, &argv[..0])
    };
    cmd && rest.first().is_none_or(|a| !NOT_SESSIONS.contains(&a.as_str()))
}

/// `sessions/YYYY/MM/DD` for a local date: where Codex creates new rollouts.
pub fn day_dir(sessions: &Path, day: NaiveDate) -> PathBuf {
    sessions.join(day.format("%Y/%m/%d").to_string())
}

fn is_rollout(p: &Path) -> bool {
    p.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
}

fn rollouts_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries.flatten().map(|e| e.path()).filter(|p| is_rollout(p)).collect()
}

/// Every rollout under `sessions/`, at any depth. Compressed (`.zst`) rollouts are
/// old ones Codex archived: they are not read.
fn all_rollouts(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for p in entries.flatten().map(|e| e.path()) {
        if p.is_dir() {
            all_rollouts(&p, out);
        } else if is_rollout(&p) {
            out.push(p);
        }
    }
}

struct Cached {
    modified: SystemTime,
    tail: JsonlTail,
    rollout: Rollout,
}

struct Seen {
    cwd: PathBuf,
    proc_start: u64,
    rollout: Option<PathBuf>,
    started_at: DateTime<Utc>,
    /// When the process started, if the system says.
    proc_started: Option<DateTime<Utc>>,
    dead_since: Option<DateTime<Utc>>,
}

pub struct CodexProvider {
    root: PathBuf,
    polls: u64,
    rollouts: HashMap<PathBuf, Cached>,
    /// By pid.
    seen: HashMap<u32, Seen>,
}

impl CodexProvider {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            polls: 0,
            rollouts: HashMap::new(),
            seen: HashMap::new(),
        }
    }

    fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }

    /// Reads the lines appended since the last call.
    fn load(&mut self, path: &Path) {
        let Ok(modified) = std::fs::metadata(path).and_then(|m| m.modified()) else {
            return;
        };
        let c = self.rollouts.entry(path.to_path_buf()).or_insert_with(|| Cached {
            modified,
            tail: JsonlTail::new(path),
            rollout: Rollout::default(),
        });
        if c.modified == modified && c.rollout.thread_id.is_some() {
            return;
        }
        let Ok(read) = c.tail.read_new() else { return };
        if read.reset {
            c.rollout = Rollout::default();
        }
        for line in &read.lines {
            c.rollout.ingest(line);
        }
        c.modified = modified;
    }

    /// Loads every rollout modified today and forgets those neither in use nor from today.
    fn scan_today(&mut self, now: DateTime<Utc>) {
        let day = local_day(now);
        let in_use: HashSet<PathBuf> = self.in_use();
        self.rollouts.retain(|p, _| in_use.contains(p) || modified_on(p, day));
        let mut files = Vec::new();
        all_rollouts(&self.sessions_dir(), &mut files);
        for p in files.into_iter().filter(|p| modified_on(p, day)) {
            self.load(&p);
        }
    }

    /// Rollouts shown in a row: the session's own and its subagents'.
    fn in_use(&self) -> HashSet<PathBuf> {
        let ids: HashSet<&str> = self
            .seen
            .values()
            .filter_map(|s| s.rollout.as_ref())
            .filter_map(|p| self.rollouts.get(p)?.rollout.thread_id.as_deref())
            .collect();
        self.rollouts
            .iter()
            .filter(|(p, c)| {
                self.seen.values().any(|s| s.rollout.as_ref() == Some(*p))
                    || c.rollout.parent.as_deref().is_some_and(|id| ids.contains(id))
            })
            .map(|(p, _)| p.clone())
            .collect()
    }

    /// The main-thread rollouts of the sessions started in `cwd`.
    fn logs_for(&self, cwd: &Path) -> Vec<Log> {
        self.rollouts
            .iter()
            .filter(|(_, c)| c.rollout.parent.is_none() && c.rollout.cwd.as_deref() == Some(cwd))
            .map(|(path, c)| Log {
                path: path.clone(),
                id: c.rollout.thread_id.clone(),
                started: c.rollout.started_at,
                modified: c.modified.into(),
            })
            .collect()
    }

    fn track(&mut self, running: &[&ProcInfo], procs: &dyn ProcessTable, now: DateTime<Utc>) {
        let mut folders: HashMap<&Path, Vec<Writer>> = HashMap::new();
        for &p in running {
            let cwd = p.cwd.as_deref().expect("filtered by the caller");
            let resumes = p.argv.iter().any(|a| a == "resume");
            let had = self.seen.get(&p.pid).filter(|s| s.proc_start == p.start_time);
            let writer = Writer::new(p, procs, resumes, had.and_then(|s| s.rollout.clone()));
            folders.entry(cwd).or_default().push(writer);
        }
        for (cwd, mut writers) in folders {
            pair(&mut writers, &self.logs_for(cwd));
            for w in writers {
                let rollout = w.log.as_ref().and_then(|r| self.rollouts.get(r));
                let started_at = rollout.and_then(|c| c.rollout.started_at).unwrap_or(now);
                let e = self.seen.entry(w.info.pid).or_insert(Seen {
                    cwd: cwd.to_path_buf(),
                    proc_start: w.info.start_time,
                    rollout: None,
                    started_at,
                    proc_started: w.started,
                    dead_since: None,
                });
                e.cwd = cwd.to_path_buf();
                e.proc_start = w.info.start_time;
                e.proc_started = w.started;
                e.rollout = w.log;
                e.dead_since = None;
            }
        }
        for (pid, s) in self.seen.iter_mut() {
            if s.dead_since.is_none() && !running.iter().any(|p| p.pid == *pid) {
                s.dead_since = Some(now);
            }
        }
        self.seen.retain(|_, s| s.dead_since.is_none_or(|d| keep_dead(d, now)));
    }

    /// One row per process, like Gemini: processes sharing a directory share its
    /// newest rollout, which only the first (live before dead, then oldest) shows.
    fn sessions(&self, now: DateTime<Utc>) -> Vec<Session> {
        let mut order: Vec<(&u32, &Seen)> = self.seen.iter().collect();
        order.sort_by_key(|(pid, s)| (s.dead_since.is_some(), s.proc_start, **pid));
        let empty = Rollout::default();
        let mut claimed = HashSet::new();
        let mut sessions: Vec<Session> = order
            .into_iter()
            .map(|(pid, s)| {
                let owned = s
                    .rollout
                    .as_ref()
                    .filter(|p| claimed.insert((*p).clone()))
                    .and_then(|p| self.rollouts.get(p));
                let r = owned.map(|c| &c.rollout).unwrap_or(&empty);
                let mut activity = r.activity.clone();
                let mut last_write = s.rollout.as_deref().filter(|_| owned.is_some()).and_then(mtime);
                if let Some(id) = r.thread_id.as_deref() {
                    for (path, c) in &self.rollouts {
                        if c.rollout.parent.as_deref() == Some(id) {
                            activity.merge_usage(&c.rollout.activity);
                            last_write = last_write.max(mtime(path));
                        }
                    }
                }
                // A turn that an earlier process left open, as one that was killed does, is not this one's.
                let ours = |since: DateTime<Utc>| s.proc_started.is_none_or(|started| since >= started - SLACK);
                let turn = r.turn.filter(|&(open, since)| !open || ours(since));
                let turn_open = turn.map(|(open, _)| open);
                let status = codex_status(s.dead_since, r.limit.as_ref(), turn_open, last_write, now);
                let id = r.thread_id.clone().unwrap_or_else(|| format!("pid-{pid}"));
                let session = into_session(
                    Agent::Codex,
                    &id,
                    Some(*pid),
                    &s.cwd,
                    s.started_at,
                    status,
                    &activity,
                    now,
                );
                // A log that names no turns is judged like a Gemini chat.
                Session {
                    by_silence: turn_open.is_none(),
                    ..session
                }
            })
            .collect();
        sessions.sort_by(|a, b| a.id.cmp(&b.id));
        sessions
    }
}

impl super::Provider for CodexProvider {
    fn poll(&mut self, now: DateTime<Utc>, procs: &dyn ProcessTable) -> ProviderReport {
        let found = self.root.is_dir();
        if found && self.polls.is_multiple_of(RESCAN_EVERY) {
            self.scan_today(now);
        }
        self.polls += 1;

        let all = if found { procs.all() } else { Vec::new() };
        let codex_pids: Vec<u32> = all.iter().filter(|p| is_codex(&p.argv)).map(|p| p.pid).collect();
        // The npm wrapper runs the native binary as its child: keep the parent only.
        let running: Vec<&ProcInfo> = all
            .iter()
            .filter(|p| codex_pids.contains(&p.pid) && !codex_pids.contains(&p.ppid) && p.cwd.is_some())
            .collect();
        if !running.is_empty() {
            // New rollouts are created in today's directory: look there every poll,
            // and read what the rollouts on screen appended.
            for p in rollouts_in(&day_dir(&self.sessions_dir(), local_day(now))) {
                self.load(&p);
            }
            for p in self.in_use() {
                self.load(&p);
            }
        }
        self.track(&running, procs, now);

        let day = local_day(now);
        let mut today = DayTotals::default();
        for c in self.rollouts.values() {
            today.add(&c.rollout.activity.day(day));
        }
        ProviderReport {
            sessions: self.sessions(now),
            today,
            state: ProviderState {
                name: "codex",
                found,
                skipped_lines: self.rollouts.values().map(|c| c.rollout.skipped_lines).sum(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Status;
    use crate::procfs::FakeProcs;
    use crate::providers::Provider;
    use crate::providers::pair::testing::Started;

    /// A rollout as Codex writes it: metadata, turn context, a prompt (plus injected
    /// context), a shell call, a patch, the same usage as a `token_count` event and as
    /// a `token_usage_record`, then a reply.
    const ROLLOUT: [&str; 10] = [
        r#"{"timestamp":"2026-09-26T11:40:00.000Z","type":"session_meta","payload":{"id":"0199a1b2-0000-7000-8000-000000000001","session_id":"0199a1b2-0000-7000-8000-000000000001","timestamp":"2026-09-26T11:40:00.000Z","cwd":"/p","originator":"codex_cli_rs","cli_version":"0.150.0","source":"cli"}}"#,
        r#"{"timestamp":"2026-09-26T11:40:01.000Z","type":"turn_context","payload":{"cwd":"/p","approval_policy":"on-request","sandbox_policy":{"type":"workspace-write"},"model":"gpt-5.4","summary":"auto"}}"#,
        r#"{"timestamp":"2026-09-26T11:40:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<environment_context>\n<cwd>/p</cwd>\n</environment_context>"}]}}"#,
        r#"{"timestamp":"2026-09-26T11:40:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"fix the failing test"}]}}"#,
        r#"{"timestamp":"2026-09-26T11:40:05.000Z","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"command\":[\"bash\",\"-lc\",\"cargo test\"]}","call_id":"c1"}}"#,
        r#"{"timestamp":"2026-09-26T11:40:20.000Z","type":"response_item","payload":{"type":"custom_tool_call","name":"apply_patch","call_id":"c2","input":"*** Begin Patch\n*** Update File: /p/src/lib.rs\n@@\n-a\n+b\n*** End Patch"}}"#,
        r#"{"timestamp":"2026-09-26T11:40:21.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":20000,"cached_input_tokens":15000,"output_tokens":800,"reasoning_output_tokens":300,"total_tokens":20800},"last_token_usage":{"input_tokens":20000,"cached_input_tokens":15000,"output_tokens":800,"reasoning_output_tokens":300,"total_tokens":20800},"model_context_window":272000},"rate_limits":{"primary":{"used_percent":40.0,"window_minutes":300,"resets_at":1790431200}}}}"#,
        r#"{"timestamp":"2026-09-26T11:40:21.000Z","type":"token_usage_record","payload":{"thread_id":"0199a1b2-0000-7000-8000-000000000001","turn_id":"t1","session_id":"0199a1b2-0000-7000-8000-000000000001","root_turn_id":"t1","response_id":"r1","usage":{"input_tokens":20000,"cached_input_tokens":15000,"cache_write_input_tokens":0,"output_tokens":800,"reasoning_output_tokens":300,"total_tokens":20800},"turn_token_usage":{"input_tokens":20000,"cached_input_tokens":15000,"cache_write_input_tokens":0,"output_tokens":800,"reasoning_output_tokens":300,"total_tokens":20800},"thread_token_usage":{"input_tokens":20000,"cached_input_tokens":15000,"cache_write_input_tokens":0,"output_tokens":800,"reasoning_output_tokens":300,"total_tokens":20800}}}"#,
        r#"{"timestamp":"2026-09-26T11:40:22.000Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Fixed: the test now passes."}]}}"#,
        r#"{"timestamp":"2026-09-26T11:40:22.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":20000,"cached_input_tokens":15000,"output_tokens":800,"reasoning_output_tokens":300,"total_tokens":20800},"last_token_usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0,"total_tokens":0},"model_context_window":272000},"rate_limits":null}}"#,
    ];

    fn replay(lines: &[&str]) -> Rollout {
        let mut r = Rollout::default();
        for l in lines {
            r.ingest(l);
        }
        r
    }

    #[test]
    fn rollout_tokens_tools_and_events() {
        let r = replay(&ROLLOUT);
        assert_eq!(r.thread_id.as_deref(), Some("0199a1b2-0000-7000-8000-000000000001"));
        assert_eq!(r.cwd.as_deref(), Some(Path::new("/p")));
        assert_eq!(r.parent, None);
        let a = &r.activity;
        assert_eq!(a.model.as_deref(), Some("gpt-5.4"));
        // Billed once: the token_usage_record and the repeated token_count add nothing.
        assert_eq!(
            a.tokens,
            TokenUsage {
                input: 5000,
                output: 800,
                cache_read: 15_000,
                ..Default::default()
            }
        );
        // 5000 * 2.5 + 800 * 15 + 15000 * 0.25, per million.
        assert!((a.cost_usd - 0.02825).abs() < 1e-9);
        assert_eq!(a.tool_counts["shell"], 1);
        assert_eq!(a.tool_counts["apply_patch"], 1);
        assert!(a.files_touched.contains(Path::new("/p/src/lib.rs")));
        let texts: Vec<&str> = a.events.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "fix the failing test",
                "shell cargo test",
                "apply_patch lib.rs",
                "Fixed: the test now passes."
            ]
        );
        assert_eq!(a.last_tool.as_deref(), Some("apply_patch lib.rs"));
        assert_eq!(r.limit, None);
        assert_eq!(r.skipped_lines, 0);
    }

    #[test]
    fn counters_reset_counts_from_zero() {
        let mut r = replay(&ROLLOUT);
        r.ingest(
            r#"{"timestamp":"2026-09-26T11:50:00.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":0,"output_tokens":10,"total_tokens":110}}}}"#,
        );
        assert_eq!(r.activity.tokens.input, 5100);
        assert_eq!(r.activity.tokens.output, 810);
    }

    #[test]
    fn full_window_is_a_limit_until_the_next_response() {
        let mut r = replay(&ROLLOUT);
        r.ingest(
            r#"{"timestamp":"2026-09-26T11:45:00.000Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"primary":{"used_percent":100.0,"window_minutes":300,"resets_at":1790431200},"secondary":{"used_percent":61.0,"window_minutes":10080,"resets_at":1790900000}}}}"#,
        );
        let hit = r.limit.clone().unwrap();
        assert_eq!(hit.kind, "5-hour");
        assert_eq!(hit.reset_at, Utc.timestamp_opt(1_790_431_200, 0).single());
        r.ingest(
            r#"{"timestamp":"2026-09-26T16:01:00.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":21000,"cached_input_tokens":15000,"output_tokens":900,"total_tokens":21900}},"rate_limits":{"primary":{"used_percent":2.0,"window_minutes":300,"resets_at":1790449200}}}}"#,
        );
        assert_eq!(r.limit, None);
    }

    #[test]
    fn limit_kinds() {
        let rl = |w: &str| limit_hit(&serde_json::from_str(w).unwrap()).map(|h| h.kind);
        assert_eq!(rl(r#"{"primary":{"used_percent":50.0,"window_minutes":300}}"#), None);
        assert_eq!(
            rl(r#"{"secondary":{"used_percent":100.0,"window_minutes":10080}}"#).as_deref(),
            Some("weekly")
        );
        assert_eq!(
            rl(r#"{"primary":{"used_percent":3.0},"rate_limit_reached_type":"workspace_member_usage_limit_reached"}"#)
                .as_deref(),
            Some("usage")
        );
    }

    #[test]
    fn junk_lines_are_skipped() {
        let r = replay(&[
            "not json",
            r#"{"type":"turn_context"}"#,
            r#"{"timestamp":"2026-09-26T11:40:00Z"}"#,
        ]);
        assert_eq!(r.skipped_lines, 3);
    }

    #[test]
    fn commands_and_patches() {
        let v = |s: &str| serde_json::from_str::<Value>(s).unwrap();
        assert_eq!(command(&v(r#"["bash","-lc","ls -la"]"#)).as_deref(), Some("ls -la"));
        assert_eq!(command(&v(r#"["rg","foo"]"#)).as_deref(), Some("rg foo"));
        assert_eq!(command(&v(r#""git status""#)).as_deref(), Some("git status"));
        assert_eq!(command(&v("[]")), None);
        assert_eq!(
            patched_files("*** Add File: a.rs\n*** Delete File: b.rs\n*** Update File: c.rs\n*** Move to: d.rs"),
            ["a.rs", "b.rs", "c.rs", "d.rs"]
        );
    }

    #[test]
    fn process_matching() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_codex(&v(&["codex"])));
        assert!(is_codex(&v(&[
            "/usr/lib/node_modules/@openai/codex/vendor/x86_64-unknown-linux-musl/codex/codex",
            "resume"
        ])));
        assert!(is_codex(&v(&["node", "/home/u/.nvm/bin/codex", "exec", "fix it"])));
        assert!(is_codex(&v(&[
            "node",
            "/usr/lib/node_modules/@openai/codex/bin/codex.js"
        ])));
        assert!(!is_codex(&v(&["codex", "login"])));
        assert!(!is_codex(&v(&["codex", "app-server"])));
        assert!(!is_codex(&v(&["node", "/usr/bin/codex", "mcp-server"])));
        assert!(!is_codex(&v(&["grep", "codex"])));
        assert!(!is_codex(&v(&["vim", "codex.md"])));
    }

    #[test]
    fn day_dir_is_local_date() {
        let d = NaiveDate::from_ymd_opt(2026, 9, 6).unwrap();
        assert_eq!(
            day_dir(Path::new("/h/.codex/sessions"), d),
            Path::new("/h/.codex/sessions/2026/09/06")
        );
    }

    /// Writes a rollout and dates it `at`: "today" and liveness come from mtimes.
    fn write(path: &Path, lines: &[&str], at: DateTime<Utc>) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, lines.join("\n") + "\n").unwrap();
        let f = std::fs::File::options().write(true).open(path).unwrap();
        f.set_modified(SystemTime::from(at)).unwrap();
    }

    fn proc(pid: u32, ppid: u32, argv: &[&str], cwd: &str) -> ProcInfo {
        ProcInfo {
            pid,
            ppid,
            start_time: pid as u64,
            argv: argv.iter().map(|s| s.to_string()).collect(),
            cwd: Some(PathBuf::from(cwd)),
        }
    }

    #[test]
    fn process_gets_its_rollout_and_subagents() {
        let root = tempfile::tempdir().unwrap();
        let now: DateTime<Utc> = "2026-09-26T11:41:10Z".parse().unwrap();
        let dir = day_dir(&root.path().join("sessions"), local_day(now));
        write(&dir.join("rollout-2026-09-26T11-40-00-0199a1b2.jsonl"), &ROLLOUT, now);
        write(
            &dir.join("rollout-2026-09-26T11-41-00-0199a1b3.jsonl"),
            &[
                r#"{"timestamp":"2026-09-26T11:41:00.000Z","type":"session_meta","payload":{"id":"sub","parent_thread_id":"0199a1b2-0000-7000-8000-000000000001","timestamp":"2026-09-26T11:41:00.000Z","cwd":"/p","originator":"codex_cli_rs","cli_version":"0.150.0","source":{"subagent":"review"}}}"#,
                r#"{"timestamp":"2026-09-26T11:41:01.000Z","type":"turn_context","payload":{"cwd":"/p","model":"gpt-5.4-mini"}}"#,
                r#"{"timestamp":"2026-09-26T11:41:09.000Z","type":"token_usage_record","payload":{"thread_token_usage":{"input_tokens":1000,"cached_input_tokens":0,"output_tokens":50,"total_tokens":1050}}}"#,
            ],
            now,
        );
        let mut c = CodexProvider::new(root.path().to_path_buf());
        let procs = FakeProcs {
            procs: vec![
                proc(10, 1, &["node", "/usr/bin/codex"], "/p"),
                proc(
                    11,
                    10,
                    &["/usr/lib/node_modules/@openai/codex/vendor/codex/codex"],
                    "/p",
                ),
                proc(12, 1, &["codex"], "/elsewhere"),
            ],
        };
        let r = c.poll(now, &procs);
        let rows: Vec<(&str, Option<u32>)> = r.sessions.iter().map(|s| (s.id.as_str(), s.pid)).collect();
        assert_eq!(
            rows,
            [("0199a1b2-0000-7000-8000-000000000001", Some(10)), ("pid-12", Some(12))]
        );
        let s = &r.sessions[0];
        assert_eq!(s.agent, Agent::Codex);
        // 5000 own + 1000 from the subagent.
        assert_eq!(s.tokens.input, 6000);
        assert_eq!(s.tokens.output, 850);
        assert_eq!(s.status, crate::model::Status::Working { quiet_secs: 0 });
        assert_eq!(r.today.tokens.input, 6000);
        assert!(r.state.found);
    }

    #[test]
    fn a_new_process_shows_no_session_of_before() {
        let root = tempfile::tempdir().unwrap();
        let written: DateTime<Utc> = "2026-09-26T11:40:22Z".parse().unwrap();
        let dir = day_dir(&root.path().join("sessions"), local_day(written));
        write(
            &dir.join("rollout-2026-09-26T11-40-00-0199a1b2.jsonl"),
            &ROLLOUT,
            written,
        );
        let mut c = CodexProvider::new(root.path().to_path_buf());
        let later = written + chrono::TimeDelta::hours(3);
        let procs = Started(vec![(proc(10, 1, &["codex"], "/p"), later)]);
        let r = c.poll(later, &procs);
        assert_eq!(r.sessions.len(), 1);
        assert_eq!(r.sessions[0].id, "pid-10");
        assert_eq!(
            (r.sessions[0].tokens, r.sessions[0].context_tokens),
            (TokenUsage::default(), 0)
        );
    }

    #[test]
    fn a_turn_counts_as_working_from_its_start_to_its_end() {
        let root = tempfile::tempdir().unwrap();
        let started: DateTime<Utc> = "2026-09-26T11:39:59Z".parse().unwrap();
        let dir = day_dir(&root.path().join("sessions"), local_day(started));
        let path = dir.join("rollout-2026-09-26T11-40-00-0199a1b2.jsonl");
        let event = |at: &str, kind: &str| {
            format!(r#"{{"timestamp":"{at}","type":"event_msg","payload":{{"type":"{kind}"}}}}"#)
        };
        let begun = event("2026-09-26T11:41:00.000Z", "task_started");
        let mut lines = vec![ROLLOUT[0], ROLLOUT[1], &begun];
        write(&path, &lines, "2026-09-26T11:41:00Z".parse().unwrap());
        let mut c = CodexProvider::new(root.path().to_path_buf());
        let procs = Started(vec![(proc(10, 1, &["codex"], "/p"), started)]);
        // A long command writes nothing.
        let later: DateTime<Utc> = "2026-09-26T11:43:00Z".parse().unwrap();
        let status = |c: &mut CodexProvider, procs: &Started| c.poll(later, procs).sessions[0].status.clone();
        assert_eq!(status(&mut c, &procs), Status::Working { quiet_secs: 120 });

        for end in ["task_complete", "turn_aborted"] {
            let done = event("2026-09-26T11:42:59.000Z", end);
            let ended = [lines.as_slice(), &[done.as_str()]].concat();
            write(&path, &ended, later);
            assert_eq!(status(&mut c, &procs), Status::Idle, "{end}");
            // And the next turn.
            lines.push(&begun);
        }

        // Left open by a process that was killed: the one that resumes it is not in that turn.
        write(&path, &lines[..3], later - chrono::TimeDelta::seconds(60));
        let mut c = CodexProvider::new(root.path().to_path_buf());
        let resumed = proc(
            11,
            1,
            &["codex", "resume", "0199a1b2-0000-7000-8000-000000000001"],
            "/p",
        );
        let procs = Started(vec![(resumed, "2026-09-26T11:41:30Z".parse().unwrap())]);
        assert_eq!(status(&mut c, &procs), Status::Idle);
    }

    #[test]
    fn missing_root_does_not_list_processes() {
        let root = tempfile::tempdir().unwrap();
        let mut c = CodexProvider::new(root.path().join("absent"));
        let procs = FakeProcs {
            procs: vec![proc(10, 1, &["codex"], "/p")],
        };
        let r = c.poll(Utc::now(), &procs);
        assert!(r.sessions.is_empty());
        assert!(!r.state.found);
    }
}
