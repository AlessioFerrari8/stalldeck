//! Gemini CLI: liveness from running processes, activity from the chat files in
//! `tmp/<project id>/chats/`. Two chat formats exist: append-only `session-*.jsonl`
//! (Gemini CLI 0.60+) and whole-file `session-*.json` (older versions). Gemini CLI does
//! not expose a permission state, so sessions are only working / idle / ended.

use super::pair::{Log as SessionLog, SLACK, Writer, pair};
use super::{ProviderReport, RESCAN_EVERY, clip, local_day, modified_on, mtime};
use crate::model::{Activity, Agent, DayTotals, Event, EventKind, ProviderState, Session, TokenUsage, into_session};
use crate::pricing::cost_usd_at;
use crate::procfs::{ProcInfo, ProcessTable};
use crate::status::{gemini_status, keep_dead};
use crate::tail::{JsonlTail, read_regular};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const WRITE_TOOLS: [&str; 3] = ["write_file", "replace", "edit"];

/// What stalltop knows about one chat, whatever its format.
#[derive(Debug, Clone, Default)]
pub struct Chat {
    pub session_id: Option<String>,
    pub start_time: Option<DateTime<Utc>>,
    pub activity: Activity,
}

impl Chat {
    fn from_messages(session_id: Option<String>, start_time: Option<DateTime<Utc>>, messages: &[Value]) -> Self {
        let mut activity = Activity::default();
        for m in messages {
            add_message(&mut activity, m);
        }
        Self {
            session_id,
            start_time,
            activity,
        }
    }
}

/// Parses a whole legacy `.json` chat. None when it is not valid JSON (e.g. caught mid-write).
pub fn parse_chat(json: &str) -> Option<Chat> {
    let v: Value = serde_json::from_str(json).ok()?;
    Some(Chat::from_messages(
        v["sessionId"].as_str().map(String::from),
        parse_time(&v["startTime"]),
        v["messages"].as_array().map(Vec::as_slice).unwrap_or(&[]),
    ))
}

/// Replays a `.jsonl` chat line by line, the way Gemini CLI's own loader
/// (`loadConversationRecord`) does. Each line is one record:
/// - `{"sessionId","projectHash",…}`: session metadata (first line);
/// - `{"id",…}`: a message. The same id is written again whenever the message
///   changes (tokens arrive, tool calls are added): the last version wins;
/// - `{"$set":{…}}`: metadata update; `$set.messages` replaces every message;
/// - `{"$rewindTo":"<id>"}`: drops that message and every later one.
#[derive(Debug, Default)]
pub struct ChatLog {
    session_id: Option<String>,
    start_time: Option<DateTime<Utc>>,
    /// In first-seen order.
    messages: Vec<Value>,
    /// Message id -> index in `messages`.
    index: HashMap<String, usize>,
    pub skipped_lines: u64,
}

impl ChatLog {
    pub fn ingest(&mut self, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            self.skipped_lines += 1;
            return;
        };
        if let Some(id) = v["$rewindTo"].as_str() {
            self.rewind(id);
        } else if v["id"].is_string() {
            self.upsert(v);
        } else if v["$set"].is_object() {
            let set = &v["$set"];
            self.metadata(set);
            if let Some(messages) = set["messages"].as_array() {
                self.messages.clear();
                self.index.clear();
                for m in messages.iter().filter(|m| m["id"].is_string()) {
                    self.upsert(m.clone());
                }
            }
        } else if v["sessionId"].is_string() && v["projectHash"].is_string() {
            self.metadata(&v);
        } else {
            self.skipped_lines += 1;
        }
    }

    pub fn chat(&self) -> Chat {
        Chat::from_messages(self.session_id.clone(), self.start_time, &self.messages)
    }

    fn metadata(&mut self, v: &Value) {
        if let Some(id) = v["sessionId"].as_str() {
            self.session_id = Some(id.to_string());
        }
        if let Some(t) = parse_time(&v["startTime"]) {
            self.start_time = Some(t);
        }
    }

    fn upsert(&mut self, message: Value) {
        let id = message["id"].as_str().unwrap_or_default().to_string();
        let message = compact(&message);
        match self.index.get(&id) {
            Some(&i) => self.messages[i] = message,
            None => {
                self.index.insert(id, self.messages.len());
                self.messages.push(message);
            }
        }
    }

    /// Like Gemini CLI: an unknown id clears everything.
    fn rewind(&mut self, id: &str) {
        let keep = self.index.get(id).copied().unwrap_or(0);
        self.messages.truncate(keep);
        self.index.retain(|_, i| *i < keep);
    }
}

/// Keeps only what `add_message` reads. A message record carries the full text of
/// replies and tool arguments (whole files for `write_file`): a long chat would
/// otherwise stay in memory in full.
fn compact(m: &Value) -> Value {
    let calls: Vec<Value> = m["toolCalls"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[])
        .iter()
        .map(|c| {
            let a = &c["args"];
            json!({
                "name": c["name"],
                "args": {
                    "file_path": a["file_path"],
                    "absolute_path": a["absolute_path"],
                    "command": a["command"].as_str().map(|s| clip(s, 60)),
                },
            })
        })
        .collect();
    json!({
        "id": m["id"],
        "timestamp": m["timestamp"],
        "type": m["type"],
        "model": m["model"],
        "tokens": m["tokens"],
        "content": clip(&content_text(&m["content"]), 120),
        "toolCalls": calls,
    })
}

fn parse_time(v: &Value) -> Option<DateTime<Utc>> {
    v.as_str().and_then(|s| s.parse().ok())
}

/// Adds one message (either format) to the activity.
fn add_message(a: &mut Activity, m: &Value) {
    let Some(ts) = parse_time(&m["timestamp"]) else {
        return;
    };
    let text = content_text(&m["content"]);
    match m["type"].as_str() {
        Some("user") if !text.trim().is_empty() => a.push_event(Event {
            at: ts,
            kind: EventKind::Prompt,
            text: clip(&text, 120),
        }),
        Some("gemini") => {
            let model = m["model"].as_str();
            if let Some(model) = model {
                a.model = Some(model.to_string());
            }
            let t = &m["tokens"];
            if t.is_object() {
                let n = |k: &str| t[k].as_u64().unwrap_or(0);
                let usage = TokenUsage {
                    input: n("input").saturating_sub(n("cached")),
                    output: n("output") + n("thoughts"),
                    cache_read: n("cached"),
                    ..Default::default()
                };
                a.add_usage(ts, &usage, model.and_then(|m| cost_usd_at(m, &usage, ts)));
            }
            for call in m["toolCalls"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                add_tool_call(a, call, ts);
            }
            if !text.trim().is_empty() {
                a.push_event(Event {
                    at: ts,
                    kind: EventKind::Reply,
                    text: clip(&text, 120),
                });
            }
        }
        Some("error") => a.push_event(Event {
            at: ts,
            kind: EventKind::Error,
            text: clip(&text, 120),
        }),
        _ => a.touch(ts),
    }
}

fn add_tool_call(a: &mut Activity, call: &Value, ts: DateTime<Utc>) {
    let name = call["name"].as_str().unwrap_or("tool");
    let file = call["args"]["file_path"]
        .as_str()
        .or(call["args"]["absolute_path"].as_str());
    let desc = match (file, call["args"]["command"].as_str()) {
        (Some(f), _) => format!(
            "{name} {}",
            Path::new(f)
                .file_name()
                .map(|b| b.to_string_lossy().into_owned())
                .unwrap_or_default()
        ),
        (None, Some(c)) => clip(&format!("{name} {c}"), 60),
        _ => name.to_string(),
    };
    if let (true, Some(f)) = (WRITE_TOOLS.contains(&name), file) {
        a.files_touched.insert(PathBuf::from(f));
    }
    *a.tool_counts.entry(name.to_string()).or_default() += 1;
    a.last_tool = Some(desc.clone());
    a.push_event(Event {
        at: ts,
        kind: EventKind::Tool,
        text: desc,
    });
}

/// Content is either a string or a list of parts with `text`.
fn content_text(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// Before 0.60 Gemini CLI named the per-project directory after the SHA-256 of the
/// project root. 0.60 copies such directories to the short id on first start.
pub fn project_hash(cwd: &Path) -> String {
    Sha256::digest(cwd.to_string_lossy().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `~/.gemini/projects.json` (Gemini CLI 0.60+): `{"projects":{"<project root>":"<short id>"}}`.
pub fn parse_projects(json: &str) -> HashMap<PathBuf, String> {
    let Ok(v) = serde_json::from_str::<Value>(json) else {
        return HashMap::new();
    };
    v["projects"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(path, id)| Some((PathBuf::from(path), id.as_str()?.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

/// Directories under `tmp` that may hold the chats of a project: its short id (if
/// registered), then the legacy hash directory.
pub fn project_dirs(tmp: &Path, cwd: &Path, ids: &HashMap<PathBuf, String>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = ids.get(cwd).map(|id| tmp.join(id)).into_iter().collect();
    dirs.push(tmp.join(project_hash(cwd)));
    dirs
}

/// Chat files (`.json` or `.jsonl`) directly in a `chats` directory. Subagent chats
/// live in subdirectories and backups have other extensions: both are left out.
fn chat_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json" || e == "jsonl"))
        .collect()
}

/// Like Gemini CLI's `sanitizeFilenamePart`.
fn sanitize(part: &str) -> String {
    part.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Subagent chats of a session: `chats/<parent sessionId>/<subagent sessionId>.jsonl`,
/// next to the parent's chat file.
pub fn subagent_chats(chat: &Path, session_id: &str) -> Vec<PathBuf> {
    let Some(dir) = chat.parent() else { return Vec::new() };
    chat_files(&dir.join(sanitize(session_id)))
        .into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
        .collect()
}

/// Every subagent chat under a `chats` directory, whatever its parent.
fn all_subagent_chats(chats: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(chats) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .flat_map(|d| chat_files(&d))
        .collect()
}

/// A JavaScript runtime: `node`, `bun`, `deno`, or a versioned `node22`.
pub(crate) fn is_runtime(name: &str) -> bool {
    matches!(name, "node" | "bun" | "deno")
        || name
            .strip_prefix("node")
            .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
}

/// `gemini` itself, `node …/bin/gemini`, or a script from the @google/gemini-cli package.
pub fn is_gemini(argv: &[String]) -> bool {
    let base = |a: &String| {
        Path::new(a)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let Some(first) = argv.first() else { return false };
    if base(first) == "gemini" {
        return true;
    }
    is_runtime(&base(first))
        && argv
            .get(1)
            .is_some_and(|a| base(a) == "gemini" || a.contains("@google/gemini-cli"))
}

enum Source {
    /// Legacy `.json`: re-parsed whole when its mtime changes.
    Whole,
    /// `.jsonl`: only new lines are read.
    Log(JsonlTail, ChatLog),
}

struct Cached {
    modified: SystemTime,
    source: Source,
    chat: Chat,
}

struct Seen {
    cwd: PathBuf,
    /// Process start time (clock ticks), to decide which process owns a shared chat.
    proc_start: u64,
    chat_path: Option<PathBuf>,
    /// Chats of the subagents the session started.
    subagents: Vec<PathBuf>,
    started_at: DateTime<Utc>,
    dead_since: Option<DateTime<Utc>>,
}

pub struct GeminiProvider {
    root: PathBuf,
    polls: u64,
    chats: HashMap<PathBuf, Cached>,
    /// By pid.
    seen: HashMap<u32, Seen>,
}

impl GeminiProvider {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            polls: 0,
            chats: HashMap::new(),
            seen: HashMap::new(),
        }
    }

    fn load(&mut self, path: &Path) {
        let Ok(modified) = std::fs::metadata(path).and_then(|m| m.modified()) else {
            return;
        };
        if path.extension().is_some_and(|e| e == "jsonl") {
            self.load_log(path, modified);
        } else {
            self.load_whole(path, modified);
        }
    }

    /// Re-parses a legacy chat only when its mtime changed.
    fn load_whole(&mut self, path: &Path, modified: SystemTime) {
        if self.chats.get(path).is_some_and(|c| c.modified == modified) {
            return;
        }
        if let Some(chat) = read_regular(path).ok().and_then(|s| parse_chat(&s)) {
            let source = Source::Whole;
            self.chats.insert(path.to_path_buf(), Cached { modified, source, chat });
        }
    }

    /// Reads the lines appended since the last call.
    fn load_log(&mut self, path: &Path, modified: SystemTime) {
        let c = self.chats.entry(path.to_path_buf()).or_insert_with(|| Cached {
            modified,
            source: Source::Log(JsonlTail::new(path), ChatLog::default()),
            chat: Chat::default(),
        });
        let Source::Log(tail, log) = &mut c.source else { return };
        let Ok(read) = tail.read_new() else { return };
        if read.reset {
            *log = ChatLog::default();
        }
        for line in &read.lines {
            log.ingest(line);
        }
        c.modified = modified;
        if read.reset || !read.lines.is_empty() {
            c.chat = log.chat();
        }
    }

    fn read_projects(&self) -> HashMap<PathBuf, String> {
        read_regular(&self.root.join("projects.json"))
            .map(|s| parse_projects(&s))
            .unwrap_or_default()
    }

    /// Loads and lists the chats of `cwd` that were written since `since`, or all of them.
    fn logs_for(
        &mut self,
        cwd: &Path,
        ids: &HashMap<PathBuf, String>,
        since: Option<DateTime<Utc>>,
    ) -> Vec<SessionLog> {
        let dirs = project_dirs(&self.root.join("tmp"), cwd, ids);
        let files = dirs.iter().flat_map(|d| chat_files(&d.join("chats")));
        let written: Vec<(PathBuf, DateTime<Utc>)> = files
            .filter_map(|path| mtime(&path).map(|at| (path, at)))
            .filter(|(_, at)| since.is_none_or(|since| *at >= since))
            .collect();
        written
            .into_iter()
            .filter_map(|(path, modified)| {
                self.load(&path);
                let chat = &self.chats.get(&path)?.chat;
                Some(SessionLog {
                    id: chat.session_id.clone(),
                    started: chat.start_time,
                    modified,
                    path,
                })
            })
            .collect()
    }

    /// Loads the chats modified today and forgets those neither in use nor from today.
    fn scan_today(&mut self, now: DateTime<Utc>) {
        let day = local_day(now);
        let in_use: HashSet<&PathBuf> = self
            .seen
            .values()
            .flat_map(|s| s.chat_path.iter().chain(&s.subagents))
            .collect();
        self.chats.retain(|p, _| in_use.contains(p) || modified_on(p, day));
        let Ok(dirs) = std::fs::read_dir(self.root.join("tmp")) else {
            return;
        };
        let files: Vec<PathBuf> = dirs
            .flatten()
            .flat_map(|d| {
                let chats = d.path().join("chats");
                let mut files = chat_files(&chats);
                files.extend(all_subagent_chats(&chats));
                files
            })
            .filter(|p| modified_on(p, day))
            .collect();
        for p in files {
            self.load(&p);
        }
    }

    fn track(&mut self, running: &[&ProcInfo], procs: &dyn ProcessTable, now: DateTime<Utc>) {
        let ids = self.read_projects();
        let mut folders: HashMap<&Path, Vec<Writer>> = HashMap::new();
        for &p in running {
            let cwd = p.cwd.as_deref().expect("filtered by the caller");
            let resume = |a: &String| a == "--resume" || a == "-r" || a.starts_with("--resume=");
            let had = self.seen.get(&p.pid).filter(|s| s.proc_start == p.start_time);
            let log = had.and_then(|s| s.chat_path.clone());
            let writer = Writer::new(p, procs, p.argv.iter().any(resume), log);
            folders.entry(cwd).or_default().push(writer);
        }
        for (cwd, mut writers) in folders {
            // Nothing older than the first of them to start is any of theirs.
            let since = writers.iter().map(|w| w.started).min().flatten();
            let logs = self.logs_for(cwd, &ids, since.map(|t| t - SLACK));
            pair(&mut writers, &logs);
            for w in writers {
                let chat = w.log.as_ref().and_then(|c| self.chats.get(c)).map(|c| &c.chat);
                let started_at = chat.and_then(|c| c.start_time).unwrap_or(now);
                let subagents = match (&w.log, chat.and_then(|c| c.session_id.as_deref())) {
                    (Some(path), Some(id)) => subagent_chats(path, id),
                    _ => Vec::new(),
                };
                for s in &subagents {
                    self.load(s);
                }
                let e = self.seen.entry(w.info.pid).or_insert(Seen {
                    cwd: cwd.to_path_buf(),
                    proc_start: w.info.start_time,
                    chat_path: None,
                    subagents: Vec::new(),
                    started_at,
                    dead_since: None,
                });
                e.cwd = cwd.to_path_buf();
                e.proc_start = w.info.start_time;
                e.chat_path = w.log;
                e.subagents = subagents;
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

    /// One row per process. One without a chat of its own (see [`pair`]) is listed
    /// as `pid-N` without activity, and a chat that a dead process had is shown by
    /// the live one that has it now, so keys stay unique.
    fn sessions(&self, now: DateTime<Utc>) -> Vec<Session> {
        let mut order: Vec<(&u32, &Seen)> = self.seen.iter().collect();
        order.sort_by_key(|(pid, s)| (s.dead_since.is_some(), s.proc_start, **pid));
        let empty = Chat::default();
        let mut claimed = HashSet::new();
        let mut sessions: Vec<Session> = order
            .into_iter()
            .map(|(pid, s)| {
                let chat = s
                    .chat_path
                    .as_ref()
                    .and_then(|c| self.chats.get(c))
                    .map(|c| &c.chat)
                    .filter(|c| c.session_id.as_ref().is_none_or(|id| claimed.insert(id.clone())));
                let owns_chat = chat.is_some();
                let chat = chat.unwrap_or(&empty);
                // Subagent usage is not repeated in the parent chat: fold it in, and
                // count a subagent's writes as the parent working.
                let mut activity = chat.activity.clone();
                let mut last_write = s.chat_path.as_deref().filter(|_| owns_chat).and_then(mtime);
                if owns_chat {
                    for sub in &s.subagents {
                        if let Some(c) = self.chats.get(sub) {
                            activity.merge_usage(&c.chat.activity);
                        }
                        last_write = last_write.max(mtime(sub));
                    }
                }
                let status = gemini_status(s.dead_since, last_write, now);
                let id = chat.session_id.clone().unwrap_or_else(|| format!("pid-{pid}"));
                let session = into_session(
                    Agent::Gemini,
                    &id,
                    Some(*pid),
                    &s.cwd,
                    s.started_at,
                    status,
                    &activity,
                    now,
                );
                Session {
                    by_silence: true,
                    ..session
                }
            })
            .collect();
        sessions.sort_by(|a, b| a.id.cmp(&b.id));
        sessions
    }
}

/// Sums one day over every known chat, counting each session once: a legacy chat
/// resumed by Gemini CLI 0.60 is copied to `<name>.jsonl`, and its storage migration
/// copies whole project directories, so one session can be in several files. The
/// most recently modified copy wins.
fn day_totals<'a>(chats: impl Iterator<Item = (&'a PathBuf, &'a Cached)>, day: NaiveDate) -> DayTotals {
    let mut newest: HashMap<String, &Cached> = HashMap::new();
    for (path, c) in chats {
        let key = c.chat.session_id.clone().unwrap_or_else(|| path.display().to_string());
        let slot = newest.entry(key).or_insert(c);
        if c.modified > slot.modified {
            *slot = c;
        }
    }
    let mut today = DayTotals::default();
    for c in newest.values() {
        today.add(&c.chat.activity.day(day));
    }
    today
}

impl super::Provider for GeminiProvider {
    fn poll(&mut self, now: DateTime<Utc>, procs: &dyn ProcessTable) -> ProviderReport {
        let found = self.root.is_dir();
        if found && self.polls.is_multiple_of(RESCAN_EVERY) {
            self.scan_today(now);
        }
        self.polls += 1;

        // Without ~/.gemini there is nothing to show: do not even scan /proc.
        let all = if found { procs.all() } else { Vec::new() };
        let gemini_pids: Vec<u32> = all.iter().filter(|p| is_gemini(&p.argv)).map(|p| p.pid).collect();
        // Skip helper processes whose parent is itself a Gemini CLI process.
        let running: Vec<&ProcInfo> = all
            .iter()
            .filter(|p| gemini_pids.contains(&p.pid) && !gemini_pids.contains(&p.ppid) && p.cwd.is_some())
            .collect();
        self.track(&running, procs, now);

        let skipped = self
            .chats
            .values()
            .map(|c| match &c.source {
                Source::Log(_, log) => log.skipped_lines,
                Source::Whole => 0,
            })
            .sum();
        ProviderReport {
            sessions: self.sessions(now),
            today: day_totals(self.chats.iter(), local_day(now)),
            state: ProviderState {
                name: "gemini",
                found,
                skipped_lines: skipped,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procfs::FakeProcs;
    use crate::providers::Provider;
    use crate::providers::pair::testing::Started;

    const CHAT: &str = r#"{"sessionId":"g1","startTime":"2026-09-26T12:00:00Z","lastUpdated":"2026-09-26T12:01:00Z","messages":[
      {"id":"1","type":"user","timestamp":"2026-09-26T12:00:00Z","content":"add a test"},
      {"id":"2","type":"gemini","timestamp":"2026-09-26T12:00:30Z","model":"gemini-2.5-pro","content":"Done.",
       "tokens":{"input":7000,"output":20,"cached":6000,"thoughts":100,"tool":0,"total":7120},
       "toolCalls":[{"name":"write_file","args":{"file_path":"/p/tests/a_test.py"}},{"name":"run_shell_command","args":{"command":"pytest -q"}}]}
    ]}"#;

    /// A `.jsonl` chat as Gemini CLI 0.60 writes it (ChatRecordingService): metadata,
    /// the user message, the model message written once without and once with tokens,
    /// then again with a tool call added, and `$set` updates of `lastUpdated`.
    const LOG: [&str; 7] = [
        r#"{"sessionId":"5f1c2d3e-aaaa-bbbb-cccc-000000000001","projectHash":"ab12","startTime":"2026-09-26T12:00:00.000Z","lastUpdated":"2026-09-26T12:00:00.000Z","kind":"main"}"#,
        r#"{"id":"u1","timestamp":"2026-09-26T12:00:01.000Z","type":"user","content":[{"text":"add a test"}]}"#,
        r#"{"$set":{"lastUpdated":"2026-09-26T12:00:01.000Z"}}"#,
        r#"{"id":"m1","timestamp":"2026-09-26T12:00:30.000Z","type":"gemini","content":"Done.","thoughts":[],"tokens":null,"model":"gemini-2.5-pro"}"#,
        r#"{"id":"m1","timestamp":"2026-09-26T12:00:30.000Z","type":"gemini","content":"Done.","thoughts":[],"tokens":{"input":7000,"output":20,"cached":6000,"thoughts":100,"tool":0,"total":7120},"model":"gemini-2.5-pro"}"#,
        r#"{"id":"m1","timestamp":"2026-09-26T12:00:30.000Z","type":"gemini","content":"Done.","thoughts":[],"tokens":{"input":7000,"output":20,"cached":6000,"thoughts":100,"tool":0,"total":7120},"model":"gemini-2.5-pro","toolCalls":[{"id":"c1","name":"write_file","args":{"file_path":"/p/tests/a_test.py"},"status":"success","timestamp":"2026-09-26T12:00:31.000Z"}]}"#,
        r#"{"$set":{"lastUpdated":"2026-09-26T12:00:31.000Z"}}"#,
    ];

    /// CHAT after Gemini CLI 0.60 resumed it: metadata line, then every message.
    const CHAT_AS_LOG: [&str; 3] = [
        r#"{"sessionId":"g1","projectHash":"ab12","startTime":"2026-09-26T12:00:00Z","lastUpdated":"2026-09-26T12:01:00Z"}"#,
        r#"{"id":"1","type":"user","timestamp":"2026-09-26T12:00:00Z","content":"add a test"}"#,
        r#"{"id":"2","type":"gemini","timestamp":"2026-09-26T12:00:30Z","model":"gemini-2.5-pro","content":"Done.","tokens":{"input":7000,"output":20,"cached":6000,"thoughts":100,"tool":0,"total":7120}}"#,
    ];

    fn replay(lines: &[&str]) -> ChatLog {
        let mut log = ChatLog::default();
        for l in lines {
            log.ingest(l);
        }
        log
    }

    #[test]
    fn chat_tokens_tools_and_events() {
        let c = parse_chat(CHAT).unwrap();
        let a = &c.activity;
        assert_eq!(c.session_id.as_deref(), Some("g1"));
        assert_eq!(
            a.tokens,
            TokenUsage {
                input: 1000,
                output: 120,
                cache_read: 6000,
                ..Default::default()
            }
        );
        assert_eq!(a.model.as_deref(), Some("gemini-2.5-pro"));
        assert_eq!(a.last_tool.as_deref(), Some("run_shell_command pytest -q"));
        assert!(a.files_touched.contains(Path::new("/p/tests/a_test.py")));
        // prompt, 2 tools, reply
        assert_eq!(a.events.len(), 4);
        assert!(a.cost_usd > 0.0);
    }

    #[test]
    fn broken_chat_is_none() {
        assert!(parse_chat(r#"{"messages":[{"#).is_none());
    }

    #[test]
    fn log_keeps_the_last_version_of_each_message() {
        let log = replay(&LOG);
        let c = log.chat();
        assert_eq!(c.session_id.as_deref(), Some("5f1c2d3e-aaaa-bbbb-cccc-000000000001"));
        assert_eq!(c.start_time, Some("2026-09-26T12:00:00Z".parse().unwrap()));
        // Billed once although m1 was written three times, twice with tokens.
        assert_eq!(
            c.activity.tokens,
            TokenUsage {
                input: 1000,
                output: 120,
                cache_read: 6000,
                ..Default::default()
            }
        );
        assert_eq!(c.activity.last_tool.as_deref(), Some("write_file a_test.py"));
        assert_eq!(c.activity.tool_counts["write_file"], 1);
        // prompt, tool, reply
        assert_eq!(c.activity.events.len(), 3);
        assert_eq!(log.skipped_lines, 0);
    }

    #[test]
    fn log_set_messages_replaces_everything() {
        let mut log = replay(&LOG);
        log.ingest(
            r#"{"$set":{"messages":[{"id":"u1","timestamp":"2026-09-26T12:00:01.000Z","type":"user","content":[{"text":"add a test"}]}],"lastUpdated":"2026-09-26T12:01:00.000Z"}}"#,
        );
        let c = log.chat();
        assert_eq!(c.activity.tokens, TokenUsage::default());
        assert_eq!(c.activity.events.len(), 1);
    }

    #[test]
    fn log_rewind_drops_the_message_and_later_ones() {
        let mut log = replay(&LOG);
        log.ingest(r#"{"$rewindTo":"m1"}"#);
        assert_eq!(log.chat().activity.tokens, TokenUsage::default());
        assert_eq!(log.chat().activity.events.len(), 1);
        // Messages written after a rewind are counted again.
        log.ingest(LOG[4]);
        assert_eq!(log.chat().activity.tokens.input, 1000);
        log.ingest(r#"{"$rewindTo":"unknown"}"#);
        assert!(log.chat().activity.events.is_empty());
    }

    #[test]
    fn log_skips_junk() {
        let log = replay(&["not json", r#"{"what":1}"#, LOG[0]]);
        assert_eq!(log.skipped_lines, 2);
        assert!(log.chat().session_id.is_some());
    }

    #[test]
    fn hash_matches_gemini_cli() {
        // sha256 of a home folder, as found under ~/.gemini/tmp.
        assert_eq!(project_hash(Path::new("/home/u")).len(), 64);
        assert_eq!(
            project_hash(Path::new("abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn project_dirs_prefer_the_registered_short_id() {
        let ids = parse_projects(r#"{"projects":{"/home/u/My App":"my-app","/x":"x-1"}}"#);
        let tmp = Path::new("/h/.gemini/tmp");
        let dirs = project_dirs(tmp, Path::new("/home/u/My App"), &ids);
        assert_eq!(dirs[0], Path::new("/h/.gemini/tmp/my-app"));
        assert_eq!(dirs[1], tmp.join(project_hash(Path::new("/home/u/My App"))));
        // Not registered (older Gemini CLI): only the hash directory.
        assert_eq!(project_dirs(tmp, Path::new("/other"), &ids).len(), 1);
        assert!(parse_projects("{").is_empty());
    }

    #[test]
    fn process_matching() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_gemini(&v(&["gemini"])));
        assert!(is_gemini(&v(&[
            "node",
            "/usr/lib/node_modules/@google/gemini-cli/dist/index.js"
        ])));
        assert!(is_gemini(&v(&["node", "/home/u/.nvm/bin/gemini", "-p", "x"])));
        assert!(is_gemini(&v(&["/usr/bin/node22", "/usr/local/bin/gemini"])));
        assert!(!is_gemini(&v(&["grep", "gemini"])));
        assert!(!is_gemini(&v(&["vim", "notes/gemini.md"])));
        assert!(!is_gemini(&v(&["nodemon", "/usr/local/bin/gemini"])));
        assert!(!is_gemini(&v(&["bunx-helper", "/usr/local/bin/gemini"])));
    }

    fn proc(pid: u32, start_time: u64, cwd: &str) -> ProcInfo {
        ProcInfo {
            pid,
            ppid: 1,
            start_time,
            argv: vec!["gemini".into()],
            cwd: Some(PathBuf::from(cwd)),
        }
    }

    #[test]
    fn two_processes_in_one_directory_get_unique_keys() {
        let root = tempfile::tempdir().unwrap();
        let chats = root
            .path()
            .join("tmp")
            .join(project_hash(Path::new("/p")))
            .join("chats");
        std::fs::create_dir_all(&chats).unwrap();
        std::fs::write(chats.join("session-2026-09-26T12-00-g1.json"), CHAT).unwrap();
        let mut g = GeminiProvider::new(root.path().to_path_buf());
        // pid 20 started first.
        let procs = FakeProcs {
            procs: vec![proc(10, 900, "/p"), proc(20, 100, "/p")],
        };
        let r = g.poll(Utc::now(), &procs);
        let ids: Vec<(&str, Option<u32>)> = r.sessions.iter().map(|s| (s.id.as_str(), s.pid)).collect();
        assert_eq!(ids, [("g1", Some(20)), ("pid-10", Some(10))]);
        assert_eq!(r.sessions[1].tokens, TokenUsage::default());
    }

    #[test]
    fn a_process_without_the_chat_is_not_working() {
        let root = tempfile::tempdir().unwrap();
        let chats = root
            .path()
            .join("tmp")
            .join(project_hash(Path::new("/p")))
            .join("chats");
        std::fs::create_dir_all(&chats).unwrap();
        std::fs::write(chats.join("session-2026-09-26T12-00-g1.json"), CHAT).unwrap();
        let mut g = GeminiProvider::new(root.path().to_path_buf());
        let procs = FakeProcs {
            procs: vec![proc(10, 900, "/p"), proc(20, 100, "/p")],
        };
        let r = g.poll(Utc::now(), &procs);
        // The chat was just written: its owner works, the other process shows nothing.
        let status = |id: u32| r.sessions.iter().find(|s| s.pid == Some(id)).unwrap().status.label();
        assert_eq!(status(20), "working");
        assert_eq!(status(10), "idle");
    }

    #[test]
    fn a_new_process_shows_no_chat_of_before() {
        let root = tempfile::tempdir().unwrap();
        let chats = root
            .path()
            .join("tmp")
            .join(project_hash(Path::new("/p")))
            .join("chats");
        std::fs::create_dir_all(&chats).unwrap();
        std::fs::write(chats.join("session-2026-09-26T12-00-g1.json"), CHAT).unwrap();
        let mut g = GeminiProvider::new(root.path().to_path_buf());
        let later = Utc::now() + chrono::TimeDelta::hours(1);
        let procs = Started(vec![(proc(10, 100, "/p"), later)]);
        let r = g.poll(later, &procs);
        assert_eq!((r.sessions.len(), r.sessions[0].id.as_str()), (1, "pid-10"));
        assert_eq!(r.sessions[0].tokens, TokenUsage::default());

        // Resumed and written to, it is that process's.
        let mut resumed = proc(11, 200, "/p");
        resumed.argv.extend(["--resume".to_string(), "latest".into()]);
        let procs = Started(vec![(resumed, Utc::now() - chrono::TimeDelta::seconds(30))]);
        let r = g.poll(Utc::now(), &procs);
        let live = r.sessions.iter().find(|s| s.pid == Some(11)).unwrap();
        assert_eq!(live.id, "g1");
    }

    #[test]
    fn missing_root_does_not_list_processes() {
        let root = tempfile::tempdir().unwrap();
        let mut g = GeminiProvider::new(root.path().join("absent"));
        let procs = FakeProcs {
            procs: vec![proc(10, 100, "/p")],
        };
        assert!(g.poll(Utc::now(), &procs).sessions.is_empty());
    }

    #[test]
    fn log_keeps_only_what_it_reads() {
        let big = "x".repeat(10_000);
        let line = json!({"id":"m1","timestamp":"2026-09-26T12:00:30Z","type":"gemini","model":"gemini-2.5-pro",
            "content": big, "tokens": null,
            "toolCalls":[{"name":"write_file","args":{"file_path":"/p/a.rs","content": big},"result":[{"text": big}]}]})
        .to_string();
        let log = replay(&[&line]);
        assert!(log.messages[0].to_string().len() < 500);
        assert_eq!(log.chat().activity.last_tool.as_deref(), Some("write_file a.rs"));
        assert!(log.chat().activity.files_touched.contains(Path::new("/p/a.rs")));
    }

    #[test]
    fn sanitize_like_gemini_cli() {
        assert_eq!(sanitize("5f1c2d3e-aaaa_b"), "5f1c2d3e-aaaa_b");
        assert_eq!(sanitize("a/b.c"), "a_b_c");
    }

    /// A subagent chat as Gemini CLI 0.61 writes it: same records, `kind: "subagent"`.
    const SUB: [&str; 2] = [
        r#"{"sessionId":"sub-1","projectHash":"ab12","startTime":"2026-09-26T12:00:40.000Z","lastUpdated":"2026-09-26T12:00:40.000Z","kind":"subagent","directories":["/p"]}"#,
        r#"{"id":"s1","timestamp":"2026-09-26T12:00:50.000Z","type":"gemini","content":"found it","tokens":{"input":3000,"output":100,"cached":0,"thoughts":0,"tool":0,"total":3100},"model":"gemini-2.5-flash"}"#,
    ];

    #[test]
    fn subagent_usage_is_added_to_the_parent() {
        let root = tempfile::tempdir().unwrap();
        let chats = root.path().join("tmp/p/chats");
        let parent_id = "5f1c2d3e-aaaa-bbbb-cccc-000000000001";
        std::fs::create_dir_all(chats.join(parent_id)).unwrap();
        std::fs::write(root.path().join("projects.json"), r#"{"projects":{"/p":"p"}}"#).unwrap();
        std::fs::write(
            chats.join("session-2026-09-26T12-00-5f1c2d3e.jsonl"),
            LOG.join("\n") + "\n",
        )
        .unwrap();
        std::fs::write(chats.join(parent_id).join("sub-1.jsonl"), SUB.join("\n") + "\n").unwrap();
        let mut g = GeminiProvider::new(root.path().to_path_buf());
        let procs = FakeProcs {
            procs: vec![proc(10, 100, "/p")],
        };
        let r = g.poll(Utc::now(), &procs);
        assert_eq!(r.sessions.len(), 1);
        // 1000 uncached from the parent + 3000 from the subagent.
        assert_eq!(r.sessions[0].tokens.input, 4000);
        assert_eq!(r.sessions[0].tokens.output, 220);
        // Only the parent's own tools.
        assert_eq!(r.sessions[0].tool_counts.len(), 1);
    }

    #[test]
    fn rescan_forgets_chats_from_other_days() {
        let root = tempfile::tempdir().unwrap();
        let chats = root.path().join("tmp/proj/chats");
        std::fs::create_dir_all(&chats).unwrap();
        std::fs::write(chats.join("session-a.jsonl"), LOG.join("\n") + "\n").unwrap();
        let mut g = GeminiProvider::new(root.path().to_path_buf());
        let procs = FakeProcs { procs: vec![] };
        let now = Utc::now();
        g.poll(now, &procs);
        assert_eq!(g.chats.len(), 1);
        g.polls = 0;
        g.poll(now + chrono::TimeDelta::days(2), &procs);
        assert!(g.chats.is_empty());
    }

    #[test]
    fn a_session_in_several_files_counts_once_today() {
        let root = tempfile::tempdir().unwrap();
        let old = root
            .path()
            .join("tmp")
            .join(project_hash(Path::new("/p")))
            .join("chats");
        let new = root.path().join("tmp/p/chats");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        // The migration copies the legacy chat; resuming it converts it to .jsonl.
        let files = [
            old.join("session-x-g1.json"),
            new.join("session-x-g1.json"),
            new.join("session-x-g1.jsonl"),
        ];
        std::fs::write(&files[0], CHAT).unwrap();
        std::fs::write(&files[1], CHAT).unwrap();
        std::fs::write(&files[2], CHAT_AS_LOG.join("\n") + "\n").unwrap();
        let mut g = GeminiProvider::new(root.path().to_path_buf());
        for f in &files {
            g.load(f);
        }
        assert_eq!(g.chats.len(), 3);
        let day = "2026-09-26T12:05:00Z".parse::<DateTime<Utc>>().unwrap();
        assert_eq!(day_totals(g.chats.iter(), local_day(day)).tokens.input, 1000);
    }
}
