//! Reads what Claude Code used from its transcripts, `projects/**/*.jsonl` under its directory:
//! one JSON object per line, with the tokens of every answer in `message.usage`. The transcripts
//! only grow, and there can be a gigabyte of them, so each is read in pieces from where the last
//! scan stopped, and only the lines that name a usage are parsed.

use super::{UsageRecord, cost_usd};
use crate::model::{Agent, TokenUsage, project_name};
use crate::platform::{self, FileId};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// How far below `projects` a transcript can lie. The deepest are those of the subagents of a
/// workflow: `<project>/<session>/subagents/workflows/<run>/agent-<id>.jsonl`.
const DEPTH_MAX: usize = 6;
/// The longest line that is read, in bytes without its end. The longest seen has 3.3 MiB.
const LINE_MAX: u64 = 32 << 20;
/// How much of a file is read at a time.
const PIECE: usize = 256 << 10;

/// What an answer of Claude is known by: its `message.id` and its `requestId`.
type MessageKey = (String, String);

/// Reads the billed messages of Claude's transcripts, and remembers what it has read.
pub struct ClaudeReader {
    projects: PathBuf,
    /// The moment the last scan was asked for.
    since: DateTime<Utc>,
    files: HashMap<PathBuf, Transcript>,
    /// The messages already counted, with their time.
    seen: HashMap<MessageKey, DateTime<Utc>>,
}

impl ClaudeReader {
    /// `claude_root` is Claude's directory, `~/.claude` unless the user moved it.
    pub fn new(claude_root: &Path) -> ClaudeReader {
        ClaudeReader {
            projects: claude_root.join("projects"),
            since: DateTime::<Utc>::MIN_UTC,
            files: HashMap::new(),
            seen: HashMap::new(),
        }
    }

    /// The messages billed at `since` or later that no scan has returned yet, in the order of the
    /// files (the one that changed longest ago first) and of their lines. What cannot be read now
    /// is left out and comes with a later scan.
    ///
    /// Claude writes a message on several lines that repeat its usage, and takes the old lines
    /// along into a session resumed under another id. So a message counts once over all files, as
    /// its first line has it, which is what stalltop does too. (A later line has more output now
    /// and then: 9 of 18,603 messages measured, 0.2 % of all output.)
    ///
    /// What lies before `since` is forgotten, so that the memory of a daemon that runs for weeks
    /// does not grow: the caller drops its own records of that time too. When `since` goes back,
    /// as after a correction of the clock, the files are read again for what was passed over.
    pub fn scan_since(&mut self, since: DateTime<Utc>) -> Vec<UsageRecord> {
        if since < self.since {
            self.files.clear();
        }
        self.since = since;
        let mut found = Vec::new();
        find_transcripts(&self.projects, DEPTH_MAX, &mut found);
        // Nothing billed since then can be in a file that has not changed since then.
        let oldest = SystemTime::from(since);
        found.retain(|file| file.modified >= oldest);
        found.sort_by(|a, b| (a.modified, &a.path).cmp(&(b.modified, &b.path)));
        let kept: HashSet<&PathBuf> = found.iter().map(|file| &file.path).collect();
        self.files.retain(|path, _| kept.contains(path));

        let mut records = Vec::new();
        let mut buffer = Vec::new();
        for Found { path, meta, .. } in &found {
            if self.files.get(path).is_some_and(|known| known.is_read(meta)) {
                continue;
            }
            let Some((file, meta)) = open(path) else { continue };
            if self.files.get(path).is_some_and(|known| known.is_replaced(&meta)) {
                self.files.remove(path);
            }
            let known = self
                .files
                .entry(path.clone())
                .or_insert_with(|| Transcript::new(&self.projects, path, &meta));
            known.read(file, &mut buffer, |key, record| {
                if let Entry::Vacant(new) = self.seen.entry(key) {
                    new.insert(record.at);
                    if record.at >= since {
                        records.push(record);
                    }
                }
            });
        }
        self.seen.retain(|_, at| *at >= since);
        records
    }
}

/// A transcript in the tree, as it was when its folder was listed.
struct Found {
    path: PathBuf,
    modified: SystemTime,
    meta: Metadata,
}

/// Adds the transcripts under `dir`, down to `depth` levels. No symlink is followed but `dir`
/// itself, and a folder that cannot be read has none.
fn find_transcripts(dir: &Path, depth: usize, found: &mut Vec<Found>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let (path, Ok(kind)) = (entry.path(), entry.file_type()) else {
            continue;
        };
        if kind.is_dir() && depth > 1 {
            find_transcripts(&path, depth - 1, found);
        } else if kind.is_file()
            && path.extension().is_some_and(|e| e == "jsonl")
            && let Ok(meta) = entry.metadata()
            && let Ok(modified) = meta.modified()
        {
            found.push(Found { path, modified, meta });
        }
    }
}

fn open(path: &Path) -> Option<(File, Metadata)> {
    let file = platform::open_regular(path).ok()??;
    let meta = file.metadata().ok()?;
    Some((file, meta))
}

/// How far one transcript was read, and what its later lines may leave out.
struct Transcript {
    id: FileId,
    /// Where its last whole line ended: the next scan starts here.
    offset: u64,
    /// How far the last scan got, the unfinished line at the end included.
    reached: u64,
    /// The file's name, which is the session's id unless a line says another.
    session: String,
    project: Project,
}

impl Transcript {
    fn new(projects: &Path, path: &Path, meta: &Metadata) -> Transcript {
        // A subagent's folder is called `subagents`: the project's is the first below `projects`.
        let folder = path.strip_prefix(projects).ok().and_then(|below| below.iter().next());
        let name = |part: Option<&OsStr>| part.unwrap_or_default().to_string_lossy().into_owned();
        Transcript {
            id: platform::file_id(meta),
            offset: 0,
            reached: 0,
            session: name(path.file_stem()),
            project: Project {
                name: name(folder),
                unread: String::new(),
            },
        }
    }

    /// Whether the file has nothing that was not read.
    fn is_read(&self, meta: &Metadata) -> bool {
        self.id == platform::file_id(meta) && self.reached == meta.len()
    }

    /// Whether the file is another one by now, or was cut: what was read of it says nothing about
    /// what it holds.
    fn is_replaced(&self, meta: &Metadata) -> bool {
        self.id != platform::file_id(meta) || meta.len() < self.reached
    }

    /// Reads on in `file` and gives `each` the messages of the lines that were added.
    fn read(&mut self, file: File, buffer: &mut Vec<u8>, mut each: impl FnMut(MessageKey, UsageRecord)) {
        let from = self.offset;
        (self.offset, self.reached) = read_lines(file, from, buffer, |line| {
            if let Some((key, record)) = self.record(line) {
                each(key, record);
            }
        });
        // Not left for the next scan: a line can have megabytes, and there are hundreds of files.
        self.project.settle();
    }

    /// The message of a line. `None` when it has none, or one that was billed nothing, as Claude's
    /// own error messages are.
    fn record(&mut self, text: &str) -> Option<(MessageKey, UsageRecord)> {
        let line = text.contains(r#""usage""#).then(|| serde_json::from_str::<Line>(text));
        let Some(Ok(line)) = line else {
            self.project.pass(text);
            return None;
        };
        match line.cwd.as_deref() {
            Some(cwd) if !cwd.is_empty() => self.project.set(cwd),
            _ => self.project.settle(),
        }
        if line.kind.as_deref() != Some("assistant") {
            return None;
        }
        let (at, message) = (line.timestamp?, line.message?);
        let (model, tokens) = (message.model?, message.usage?.tokens());
        if tokens == TokenUsage::default() {
            return None;
        }
        let session = line.session_id.filter(|id| !id.is_empty());
        let session = session.unwrap_or_else(|| self.session.clone());
        let mut key = (message.id.unwrap_or_default(), line.request_id.unwrap_or_default());
        if key == MessageKey::default() {
            key = (session.clone(), at.to_rfc3339());
        }
        let record = UsageRecord {
            at,
            agent: Agent::Claude,
            project: self.project.name.clone(),
            cost_usd: cost_usd(&model, &tokens),
            model,
            tokens,
            session,
        };
        Some((key, record))
    }
}

/// Gives `each` the whole lines of `file` from `from` on, but for those longer than [`LINE_MAX`].
/// The answer is where the last whole line ended and how far the file was read. An error counts as
/// the end of the file, since the next scan goes on from there.
fn read_lines(file: File, from: u64, line: &mut Vec<u8>, mut each: impl FnMut(&str)) -> (u64, u64) {
    let mut file = BufReader::with_capacity(PIECE, file);
    let (mut offset, mut reached) = (from, from);
    if file.seek(SeekFrom::Start(from)).is_err() {
        return (offset, reached);
    }
    let mut too_long = false;
    loop {
        line.clear();
        let Ok(read) = file.by_ref().take(LINE_MAX + 1).read_until(b'\n', line) else {
            break;
        };
        reached += read as u64;
        if line.last() == Some(&b'\n') {
            if !too_long {
                each(&String::from_utf8_lossy(line));
            }
            too_long = false;
            offset = reached;
        } else if read as u64 > LINE_MAX {
            too_long = true;
        } else {
            break;
        }
    }
    (offset, reached)
}

/// The project a transcript's lines belong to: the last component of the `cwd` last seen in it.
struct Project {
    name: String,
    /// The last line passed over since that names a `cwd`. It is parsed only when a message comes
    /// that has none of its own, which is seldom, since most of a transcript is such lines.
    unread: String,
}

impl Project {
    fn set(&mut self, cwd: &str) {
        self.name = project_name(Path::new(cwd));
        self.unread.clear();
    }

    /// Takes note of a line without a message.
    fn pass(&mut self, text: &str) {
        if text.contains(r#""cwd""#) {
            self.unread.clear();
            self.unread.push_str(text);
        }
    }

    /// Takes the directory of the line kept in `unread`, if there is one, and lets the line go.
    fn settle(&mut self) {
        let text = std::mem::take(&mut self.unread);
        if let Ok(Place { cwd: Some(cwd) }) = serde_json::from_str(&text)
            && !cwd.is_empty()
        {
            self.set(&cwd);
        }
    }
}

/// What is read of a line that has no message.
#[derive(Deserialize)]
struct Place {
    cwd: Option<String>,
}

/// What is read of a line; serde passes over the rest, which is nearly all of it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Line {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<DateTime<Utc>>,
    session_id: Option<String>,
    request_id: Option<String>,
    cwd: Option<String>,
    message: Option<Message>,
}

#[derive(Deserialize)]
struct Message {
    id: Option<String>,
    model: Option<String>,
    usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Usage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    /// All that was written to the cache; older transcripts have only this.
    cache_creation_input_tokens: Option<u64>,
    cache_creation: Option<CacheCreation>,
}

/// What was written to the cache, by how long it is kept.
#[derive(Deserialize)]
struct CacheCreation {
    ephemeral_5m_input_tokens: Option<u64>,
    ephemeral_1h_input_tokens: Option<u64>,
}

impl Usage {
    fn tokens(&self) -> TokenUsage {
        let (cache_write_5m, cache_write_1h) = match &self.cache_creation {
            Some(split) => (split.ephemeral_5m_input_tokens, split.ephemeral_1h_input_tokens),
            None => (self.cache_creation_input_tokens, None),
        };
        TokenUsage {
            input: self.input_tokens.unwrap_or(0),
            output: self.output_tokens.unwrap_or(0),
            cache_write_5m: cache_write_5m.unwrap_or(0),
            cache_write_1h: cache_write_1h.unwrap_or(0),
            cache_read: self.cache_read_input_tokens.unwrap_or(0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::testing::{TempDir, fifo, set_mode, symlink};
    use chrono::{TimeDelta, TimeZone};
    use serde_json::{Value, json};
    use std::fs::OpenOptions;
    use std::io::Write;

    /// `minutes` after the moment the tests take for the first one.
    fn at(minutes: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap() + TimeDelta::minutes(minutes)
    }

    /// A Claude directory with one session in it, removed on drop.
    struct Claude(TempDir);

    impl Claude {
        fn new(tag: &str) -> Claude {
            Claude(TempDir::new(tag))
        }

        fn root(&self) -> &Path {
            self.0.path()
        }

        fn path(&self, name: &str) -> PathBuf {
            self.root().join("projects").join(name)
        }

        fn reader(&self) -> ClaudeReader {
            ClaudeReader::new(self.root())
        }

        /// Adds `text` to the transcript `name` as if at `at(minutes)`; it is made when missing.
        fn add(&self, name: &str, minutes: i64, text: &str) -> PathBuf {
            let path = self.path(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut file = OpenOptions::new().append(true).create(true).open(&path).unwrap();
            file.write_all(text.as_bytes()).unwrap();
            file.set_modified(at(minutes).into()).unwrap();
            path
        }

        fn add_lines(&self, name: &str, minutes: i64, lines: &[Value]) -> PathBuf {
            let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
            self.add(name, minutes, &text)
        }
    }

    /// A line of the message `id`, `minutes` after the first moment, with that many tokens of output.
    fn message(id: &str, minutes: i64, output: u64) -> Value {
        json!({
            "type": "assistant",
            "timestamp": at(minutes),
            "sessionId": "s1",
            "cwd": "/work/api",
            "requestId": format!("req_{id}"),
            "message": {
                "id": format!("msg_{id}"),
                "model": "claude-opus-5-5",
                "content": [{"type": "text", "text": "\"usage\" and \n \"cwd\""}],
                "usage": {"input_tokens": 0, "output_tokens": output},
            },
        })
    }

    /// `line` with `value` in place of what is at `pointer`.
    fn with(mut line: Value, pointer: &str, value: Value) -> Value {
        *line.pointer_mut(pointer).unwrap() = value;
        line
    }

    /// `line` without `key` in the object at `pointer`.
    fn without(mut line: Value, pointer: &str, key: &str) -> Value {
        let object = line.pointer_mut(pointer).unwrap().as_object_mut().unwrap();
        object.remove(key).unwrap();
        line
    }

    /// The outputs of the records, by which the tests tell the messages apart.
    fn outputs(records: &[UsageRecord]) -> Vec<u64> {
        records.iter().map(|record| record.tokens.output).collect()
    }

    fn projects(records: &[UsageRecord]) -> Vec<&str> {
        records.iter().map(|record| record.project.as_str()).collect()
    }

    #[test]
    fn claude_messages_become_records() {
        let claude = Claude::new("usage-records");
        let split = json!({
            "input_tokens": 2, "output_tokens": 440, "cache_read_input_tokens": 54952,
            "cache_creation_input_tokens": 1661,
            "cache_creation": {"ephemeral_5m_input_tokens": 61, "ephemeral_1h_input_tokens": 1600},
            "service_tier": "standard",
        });
        let whole = json!({
            "input_tokens": 1, "output_tokens": 1_000_000, "cache_creation_input_tokens": 7,
            "cache_creation": null, "cache_read_input_tokens": null,
        });
        let lines = [
            json!({"type": "user", "timestamp": at(0), "cwd": "/work/api", "message": {"role": "user", "content": "hi"}}),
            with(message("a", 1, 0), "/message/usage", split),
            with(
                with(message("b", 2, 0), "/message/usage", whole),
                "/message/model",
                json!("claude-of-tomorrow"),
            ),
        ];
        claude.add_lines("-work-api/s1.jsonl", 2, &lines);
        let first = UsageRecord {
            at: at(1),
            agent: Agent::Claude,
            project: "api".into(),
            model: "claude-opus-5-5".into(),
            tokens: TokenUsage {
                input: 2,
                output: 440,
                cache_write_5m: 61,
                cache_write_1h: 1600,
                cache_read: 54952,
            },
            cost_usd: None,
            session: "s1".into(),
        };
        let second = UsageRecord {
            at: at(2),
            model: "claude-of-tomorrow".into(),
            tokens: TokenUsage {
                input: 1,
                output: 1_000_000,
                cache_write_5m: 7,
                ..TokenUsage::default()
            },
            ..first.clone()
        };
        let mut records = claude.reader().scan_since(at(0));
        // Opus 5.5: 4 and 20 dollars a million, 5 and 8 to write the cache, 0.20 to read it.
        let price = records[0].cost_usd.take().unwrap();
        assert!((price - 0.032_903_4).abs() < 1e-9, "{price}");
        assert_eq!(records, [first, second]);
    }

    #[test]
    fn a_line_that_was_billed_nothing_is_no_record() {
        let claude = Claude::new("usage-zero");
        let error = with(message("a", 1, 0), "/message/model", json!("<synthetic>"));
        // It does not count as the first line of the message either.
        claude.add_lines("p/s1.jsonl", 2, &[error, message("a", 2, 5)]);
        assert_eq!(outputs(&claude.reader().scan_since(at(0))), [5]);
    }

    #[test]
    fn old_files_are_skipped_by_mtime() {
        let claude = Claude::new("usage-old");
        // The time in its line says it is recent: only the file's own keeps it from being opened.
        claude.add_lines("p/old.jsonl", 9, &[message("old", 20, 1)]);
        claude.add_lines("p/edge.jsonl", 10, &[message("edge", 20, 2)]);
        let mut reader = claude.reader();
        assert_eq!(outputs(&reader.scan_since(at(10))), [2]);
        assert!(reader.scan_since(at(10)).is_empty());
        // Written to again, it is read from its start.
        claude.add_lines("p/old.jsonl", 21, &[message("new", 21, 3)]);
        assert_eq!(outputs(&reader.scan_since(at(10))), [1, 3]);
    }

    #[test]
    fn a_record_older_than_asked_is_not_returned() {
        let claude = Claude::new("usage-since");
        // The first line of `b` is before the moment asked, and it is the one that counts.
        let lines = [
            message("a", 9, 1),
            message("b", 9, 2),
            message("b", 11, 3),
            message("c", 10, 4),
            message("d", 11, 5),
        ];
        claude.add_lines("p/s1.jsonl", 11, &lines);
        assert_eq!(outputs(&claude.reader().scan_since(at(10))), [4, 5]);
    }

    #[test]
    fn incremental_scan_returns_only_new_records() {
        let claude = Claude::new("usage-incremental");
        claude.add_lines("p/s1.jsonl", 1, &[message("a", 1, 1)]);
        let mut reader = claude.reader();
        assert_eq!(outputs(&reader.scan_since(at(0))), [1]);
        assert!(reader.scan_since(at(0)).is_empty());
        // A line without ids has nothing to be recognised by but its place in the file.
        let bare = without(without(message("x", 1, 9), "", "requestId"), "/message", "id");
        claude.add_lines("p/s1.jsonl", 2, &[message("b", 2, 2), bare]);
        claude.add_lines("p/s2.jsonl", 3, &[message("c", 3, 3)]);
        assert_eq!(outputs(&reader.scan_since(at(0))), [2, 9, 3]);
        assert!(reader.scan_since(at(0)).is_empty());
    }

    #[test]
    fn a_scan_goes_on_from_where_the_last_one_stopped() {
        let claude = Claude::new("usage-offset");
        let first = format!("{}\n", message("a", 1, 1));
        let path = claude.add("p/s1.jsonl", 1, &first);
        let mut reader = claude.reader();
        reader.scan_since(at(0));
        // What stands before that point can change without the reader noticing: it is not read again.
        let changed = first.replace("_a\"", "_z\"");
        assert_eq!(changed.len(), first.len());
        let mut file = OpenOptions::new().write(true).open(&path).unwrap();
        file.write_all(changed.as_bytes()).unwrap();
        claude.add_lines("p/s1.jsonl", 2, &[message("b", 2, 2)]);
        assert_eq!(outputs(&reader.scan_since(at(0))), [2]);
    }

    #[test]
    fn a_torn_last_line_is_left_for_the_next_scan() {
        let claude = Claude::new("usage-torn");
        let torn = message("b", 2, 2).to_string();
        let (head, tail) = torn.split_at(torn.len() / 2);
        claude.add_lines("p/s1.jsonl", 1, &[message("a", 1, 1)]);
        claude.add("p/s1.jsonl", 2, head);
        let mut reader = claude.reader();
        assert_eq!(outputs(&reader.scan_since(at(0))), [1]);
        // All of it but its end: it could still go on.
        claude.add("p/s1.jsonl", 3, tail);
        assert!(reader.scan_since(at(0)).is_empty());
        claude.add("p/s1.jsonl", 4, "\n");
        assert_eq!(outputs(&reader.scan_since(at(0))), [2]);
    }

    #[test]
    fn a_message_counts_once_over_all_files() {
        let claude = Claude::new("usage-once");
        let lines = [message("a", 1, 10), message("a", 1, 11), message("b", 2, 20)];
        claude.add_lines("p/s1.jsonl", 5, &lines);
        // Resumed as a new session, which takes the old lines along.
        let copied = with(message("a", 1, 12), "/sessionId", json!("s2"));
        claude.add_lines("p/s2.jsonl", 6, &[copied, message("c", 6, 30)]);
        let mut reader = claude.reader();
        let records = reader.scan_since(at(0));
        assert_eq!(outputs(&records), [10, 20, 30]);
        assert_eq!(records[0].session, "s1");
        claude.add_lines("q/s3.jsonl", 7, &[message("b", 2, 21), message("d", 7, 40)]);
        assert_eq!(outputs(&reader.scan_since(at(0))), [40], "nor in a later scan");
        // One of the two ids is not enough to be the same message.
        let other_request = with(message("a", 8, 50), "/requestId", json!("req_other"));
        let other_id = with(message("a", 8, 51), "/message/id", json!("msg_other"));
        claude.add_lines("p/s1.jsonl", 8, &[other_request, other_id]);
        assert_eq!(outputs(&reader.scan_since(at(0))), [50, 51]);
    }

    #[test]
    fn the_oldest_file_is_read_first_then_by_path() {
        let claude = Claude::new("usage-order");
        for (name, minutes, output) in [("a/late", 9, 4), ("b/two", 5, 3), ("c/early", 1, 1), ("b/one", 5, 2)] {
            let own = message(name, 1, output);
            claude.add_lines(
                &format!("{name}.jsonl"),
                minutes,
                &[message("same", 1, 100 + output), own],
            );
        }
        assert_eq!(outputs(&claude.reader().scan_since(at(0))), [101, 1, 2, 3, 4]);
    }

    #[test]
    fn lines_without_ids_are_told_apart_by_session_and_time() {
        let claude = Claude::new("usage-no-ids");
        let bare = |minutes, output| without(message("x", minutes, output), "", "requestId");
        let bare = |minutes, output| with(bare(minutes, output), "/message/id", json!(""));
        let elsewhere = with(bare(1, 3), "/sessionId", json!("s2"));
        let path = claude.add_lines("p/s1.jsonl", 2, &[bare(1, 1), bare(2, 2), elsewhere]);
        let mut reader = claude.reader();
        assert_eq!(outputs(&reader.scan_since(at(0))), [1, 2, 3]);
        // Read again from the start, they are not counted again.
        std::fs::remove_file(path).unwrap();
        claude.add_lines("p/s1.jsonl", 3, &[bare(1, 1), bare(3, 4)]);
        assert_eq!(outputs(&reader.scan_since(at(0))), [4]);
        // One id is enough to know a message by.
        let half = |minutes, output| without(message("h", minutes, output), "", "requestId");
        claude.add_lines("p/s1.jsonl", 5, &[half(4, 5), half(5, 6)]);
        assert_eq!(outputs(&reader.scan_since(at(0))), [5]);
    }

    #[test]
    fn subagents_are_billed_too() {
        let claude = Claude::new("usage-subagents");
        let names = [
            "p/s1.jsonl",
            "p/s1/subagents/agent-1.jsonl",
            "p/s1/subagents/workflows/run/agent-2.jsonl",
            // Neither a transcript, nor as deep as Claude puts them.
            "p/s1/subagents/agent-1.meta.json",
            "p/s1/subagents/workflows/run/deeper/agent-3.jsonl",
        ];
        for (n, name) in (1..).zip(names) {
            claude.add_lines(name, n, &[message(name, n, n as u64)]);
        }
        let records = claude.reader().scan_since(at(0));
        assert_eq!(outputs(&records), [1, 2, 3]);
        assert!(records.iter().all(|record| record.session == "s1"));
    }

    #[test]
    fn only_the_root_and_projects_can_be_links() {
        let claude = Claude::new("usage-links");
        let elsewhere = Claude::new("usage-links-to");
        elsewhere.add_lines("p/s1.jsonl", 1, &[message("a", 1, 1)]);
        elsewhere.add_lines("q/s2.jsonl", 1, &[message("b", 1, 2)]);
        let root = claude.root().join("linked");
        symlink(elsewhere.root(), &root).unwrap();
        assert_eq!(outputs(&ClaudeReader::new(&root).scan_since(at(0))), [1, 2]);
        symlink(&elsewhere.root().join("projects"), &claude.root().join("projects")).unwrap();
        assert_eq!(outputs(&claude.reader().scan_since(at(0))), [1, 2]);

        let claude = Claude::new("usage-links-below");
        claude.add_lines("mine/s3.jsonl", 1, &[message("c", 1, 3)]);
        symlink(&elsewhere.path("p"), &claude.path("p")).unwrap();
        symlink(&elsewhere.path("q/s2.jsonl"), &claude.path("mine/s2.jsonl")).unwrap();
        assert_eq!(outputs(&claude.reader().scan_since(at(0))), [3]);
    }

    #[test]
    fn a_line_without_a_directory_takes_the_one_before_it() {
        let claude = Claude::new("usage-cwd");
        let bare = |id: &str| without(message(id, 1, 1), "", "cwd");
        let other = |cwd: &str| json!({"type": "user", "cwd": cwd, "message": {"content": "hi"}});
        // It has `"usage"` in it and is no message.
        let result = json!({"type": "user", "cwd": "/work/third", "toolUseResult": {"usage": {}}, "message": "x"});
        let first = [
            bare("a"),
            message("b", 1, 1),
            bare("c"),
            other("/work/old"),
            other("/work/web"),
            json!({"type": "summary"}),
            bare("d"),
            with(message("e", 1, 1), "/cwd", json!("")),
            result,
            bare("f"),
            other(""),
            bare("g"),
            other("/work/passed"),
            message("h", 1, 1),
            bare("i"),
            other("/work/last"),
        ];
        claude.add_lines("-work-api/s1.jsonl", 1, &first);
        let mut reader = claude.reader();
        let records = reader.scan_since(at(0));
        let expected = ["-work-api", "api", "api", "web", "web", "third", "third", "api", "api"];
        assert_eq!(projects(&records), expected);
        let holds_text = |file: &Transcript| !file.project.unread.is_empty();
        assert!(!reader.files.values().any(holds_text), "no line is kept between scans");
        claude.add_lines("-work-api/s1.jsonl", 2, &[bare("j")]);
        assert_eq!(
            projects(&reader.scan_since(at(0))),
            ["last"],
            "it is known from the last scan"
        );
    }

    #[test]
    fn what_the_lines_do_not_say_is_taken_from_the_path() {
        let claude = Claude::new("usage-names");
        let bare = |id: &str| without(without(message(id, 1, 1), "", "cwd"), "", "sessionId");
        claude.add_lines("-work-api/abc.jsonl", 1, &[bare("a")]);
        claude.add_lines("-work-api/abc/subagents/agent-7.jsonl", 2, &[bare("b")]);
        let records = claude.reader().scan_since(at(0));
        assert_eq!(projects(&records), ["-work-api", "-work-api"]);
        let sessions: Vec<_> = records.iter().map(|record| record.session.as_str()).collect();
        assert_eq!(sessions, ["abc", "agent-7"]);
    }

    #[test]
    fn a_file_that_became_shorter_is_read_from_its_start() {
        let claude = Claude::new("usage-shorter");
        let lines = [message("a", 1, 1), message("b", 1, 2), message("c", 1, 3)];
        let path = claude.add_lines("p/s1.jsonl", 1, &lines);
        let mut reader = claude.reader();
        assert_eq!(reader.scan_since(at(0)).len(), 3);
        // Emptied and written again, the same file by its identity.
        OpenOptions::new().write(true).open(path).unwrap().set_len(0).unwrap();
        let bare = without(message("d", 2, 4), "", "cwd");
        claude.add_lines("p/s1.jsonl", 2, &[bare, message("b", 1, 2)]);
        let records = reader.scan_since(at(0));
        assert_eq!(outputs(&records), [4], "and what was counted is not counted again");
        assert_eq!(projects(&records), ["p"], "nor is the old text's directory its own");
    }

    #[test]
    fn a_file_in_the_place_of_another_is_read_from_its_start() {
        let claude = Claude::new("usage-replaced");
        let path = claude.add_lines("p/s1.jsonl", 1, &[message("a", 1, 1)]);
        let mut reader = claude.reader();
        assert_eq!(outputs(&reader.scan_since(at(0))), [1]);
        let mut replace = |lines: &[Value]| {
            std::fs::rename(claude.add_lines("new", 2, lines), &path).unwrap();
            outputs(&reader.scan_since(at(0)))
        };
        let same_length = message("b", 1, 2);
        assert_eq!(replace(&[same_length]), [2]);
        let longer = [message("c", 2, 3), message("a", 1, 1), message("d", 2, 4)];
        assert_eq!(replace(&longer), [3, 4]);
    }

    #[test]
    fn what_can_no_longer_matter_is_forgotten() {
        let claude = Claude::new("usage-forget");
        claude.add_lines("p/s1.jsonl", 1, &[message("a", 1, 1)]);
        claude.add_lines("p/s2.jsonl", 5, &[message("b", 2, 2), message("c", 5, 3)]);
        let gone = claude.add_lines("p/s3.jsonl", 6, &[message("d", 6, 4)]);
        let mut reader = claude.reader();
        assert_eq!(reader.scan_since(at(0)).len(), 4);
        assert_eq!((reader.files.len(), reader.seen.len()), (3, 4));
        assert!(reader.scan_since(at(5)).is_empty());
        // The edge still matters, and so does a message whose file went: a copy may come.
        std::fs::remove_file(gone).unwrap();
        assert!(reader.scan_since(at(5)).is_empty());
        assert_eq!((reader.files.len(), reader.seen.len()), (1, 2));
        reader.scan_since(at(7));
        assert_eq!((reader.files.len(), reader.seen.len()), (0, 0));
    }

    #[test]
    fn an_earlier_moment_brings_what_was_passed_over() {
        let claude = Claude::new("usage-back");
        claude.add_lines("p/s1.jsonl", 9, &[message("a", 1, 1), message("b", 9, 2)]);
        let mut reader = claude.reader();
        assert_eq!(outputs(&reader.scan_since(at(5))), [2]);
        assert_eq!(outputs(&reader.scan_since(at(0))), [1]);
    }

    #[test]
    fn what_cannot_be_read_is_tried_again_and_stops_nothing() {
        let claude = Claude::new("usage-unreadable");
        let file = claude.add_lines("a/s1.jsonl", 1, &[message("a", 1, 1)]);
        claude.add_lines("b/s2.jsonl", 2, &[message("b", 1, 2)]);
        claude.add_lines("c/s3.jsonl", 3, &[message("c", 1, 3)]);
        fifo(&claude.path("c/pipe.jsonl")).unwrap();
        std::fs::create_dir(claude.path("c/folder.jsonl")).unwrap();
        let folder = claude.path("b");
        set_mode(&file, 0o000).unwrap();
        set_mode(&folder, 0o000).unwrap();
        let mut reader = claude.reader();
        let without_them = reader.scan_since(at(0));
        set_mode(&file, 0o600).unwrap();
        set_mode(&folder, 0o700).unwrap();
        assert_eq!(outputs(&without_them), [3]);
        assert_eq!(outputs(&reader.scan_since(at(0))), [1, 2]);
        // Without any transcript there is just nothing.
        assert!(
            ClaudeReader::new(&claude.root().join("none"))
                .scan_since(at(0))
                .is_empty()
        );
    }

    #[test]
    fn a_line_of_another_shape_is_skipped() {
        let claude = Claude::new("usage-shapes");
        let other = |id: &str| message(id, 1, 9);
        let lines = [
            r#"not JSON, with "usage" in it"#.to_string(),
            String::new(),
            r#"["usage"]"#.to_string(),
            with(other("a"), "/type", json!("user")).to_string(),
            with(other("b"), "/timestamp", json!("yesterday")).to_string(),
            with(other("c"), "/message", json!("usage")).to_string(),
            with(other("d"), "/message/usage", json!(5)).to_string(),
            with(other("e"), "/message/usage/output_tokens", json!(-5)).to_string(),
            without(other("f"), "", "timestamp").to_string(),
            without(other("g"), "/message", "model").to_string(),
            without(other("h"), "/message", "usage").to_string(),
            message("good", 1, 1).to_string(),
        ];
        claude.add("p/s1.jsonl", 1, &(lines.join("\n") + "\n"));
        assert_eq!(outputs(&claude.reader().scan_since(at(0))), [1]);
    }

    #[test]
    fn broken_text_in_a_message_does_not_lose_it() {
        let claude = Claude::new("usage-utf8");
        let line = with(message("a", 1, 1), "/message/content", json!("caf?")).to_string();
        let bytes: Vec<u8> = line.bytes().map(|b| if b == b'?' { 0xe9 } else { b }).collect();
        let path = claude.add("p/s1.jsonl", 1, "");
        std::fs::write(&path, [&bytes[..], b"\r\n"].concat()).unwrap();
        assert_eq!(outputs(&claude.reader().scan_since(at(0))), [1]);
    }

    #[test]
    fn a_line_that_is_too_long_is_skipped_to_its_end() {
        let claude = Claude::new("usage-long");
        // A message after `blanks` blanks, and one that ends `extra` bytes after 32 MiB.
        let after = |id: &str, blanks: usize| " ".repeat(blanks) + &message(id, 1, 1).to_string();
        let long = |id: &str, extra: usize| {
            let length = message(id, 1, 1).to_string().len();
            after(id, (32 << 20) + extra - length)
        };
        claude.add("p/s1.jsonl", 1, &long("over", 1));
        let mut reader = claude.reader();
        assert!(reader.scan_since(at(0)).is_empty(), "it has no end yet");
        claude.add("p/s1.jsonl", 2, "\n");
        claude.add_lines("p/s1.jsonl", 2, &[message("next", 2, 2)]);
        claude.add("p/s1.jsonl", 2, &(long("most", 0) + "\n"));
        // What is left of this one past the limit would be a line of its own.
        claude.add("p/s1.jsonl", 2, &(after("rest", (32 << 20) + 1) + "\n"));
        claude.add_lines("p/s1.jsonl", 2, &[message("last", 2, 3)]);
        assert_eq!(outputs(&reader.scan_since(at(0))), [2, 1, 3]);
    }
}
