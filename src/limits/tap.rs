//! The Claude tap (spec §6.5): what Claude's status line hands to `stalldeck tap`, and the
//! private state files that carry the rate limits from there to the deck. Only the session id
//! and the two windows are kept; nothing of the payload's paths or model leaves this module.

use super::LimitAgent;
use super::agy;
use super::snapshot::{Reading, Source, Window};
use crate::platform;
use crate::runtime::ensure_dir;
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The most a payload may be; the status line's is a few KiB.
pub const MAX_PAYLOAD: usize = 1 << 20;
/// The longest session id kept.
const MAX_SESSION: usize = 64;
/// A state file larger than this is not read.
pub(super) const MAX_STATE: u64 = 64 * 1024;
/// A state file whose figure is older than this is removed.
const SWEEP_AFTER: TimeDelta = TimeDelta::hours(24);
/// A temporary this old is a dead writer's, not a live one's.
const STALE_TMP: Duration = Duration::from_secs(10);
/// The state file format.
const VERSION: u32 = 1;
/// The directory under the limits directory that holds Claude's files.
const SUBDIR: &str = "claude";

/// One window of Claude's, as the status line reports it.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Win {
    pub used_pct: f32,
    /// Unix seconds.
    pub resets_at: i64,
}

/// What is kept of one payload.
#[derive(Debug, Clone, PartialEq)]
pub struct Capture {
    pub session: String,
    pub five_hour: Option<Win>,
    pub seven_day: Option<Win>,
}

/// Why a payload was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapError {
    TooLarge,
    NotJson,
    NoSession,
    BadSession,
}

impl fmt::Display for TapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            TapError::TooLarge => "payload larger than 1 MiB",
            TapError::NotJson => "payload is not a JSON object",
            TapError::NoSession => "payload has no session_id",
            TapError::BadSession => "session_id is not 1-64 characters of [A-Za-z0-9_-]",
        })
    }
}

impl std::error::Error for TapError {}

/// What is read of a payload; every other field is dropped by serde.
#[derive(Deserialize)]
struct Payload {
    session_id: Option<serde_json::Value>,
    rate_limits: Option<serde_json::Value>,
}

/// Reads at most `MAX_PAYLOAD + 1` bytes, so that [`parse_payload`] can tell "too large"
/// from "just fits" without holding an unbounded input.
pub fn read_payload(input: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input.take(MAX_PAYLOAD as u64 + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// A window from a JSON value: both figures must be numbers, else it is dropped.
fn window(value: Option<&serde_json::Value>) -> Option<Win> {
    let object = value?.as_object()?;
    let pct = object.get("used_percentage")?.as_f64()?;
    let reset = object.get("resets_at")?;
    let resets_at = reset.as_i64().or_else(|| reset.as_f64().map(|f| f as i64))?;
    pct.is_finite().then(|| Win {
        used_pct: pct.clamp(0.0, 100.0) as f32,
        resets_at,
    })
}

/// Whether `id` may name a file: 1-64 of ASCII letters, digits, `-` and `_`.
fn valid_session(id: &str) -> bool {
    (1..=MAX_SESSION).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Keeps the session id and the two windows of a status line payload.
pub fn parse_payload(bytes: &[u8]) -> Result<Capture, TapError> {
    if bytes.len() > MAX_PAYLOAD {
        return Err(TapError::TooLarge);
    }
    let payload: Payload = serde_json::from_slice(bytes).map_err(|_| TapError::NotJson)?;
    let session = match payload.session_id {
        Some(serde_json::Value::String(s)) => s,
        Some(_) => return Err(TapError::BadSession),
        None => return Err(TapError::NoSession),
    };
    if !valid_session(&session) {
        return Err(TapError::BadSession);
    }
    let limits = payload.rate_limits.as_ref();
    Ok(Capture {
        session,
        five_hour: window(limits.and_then(|l| l.get("five_hour"))),
        seven_day: window(limits.and_then(|l| l.get("seven_day"))),
    })
}

/// Whose status line runs the tap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tapped {
    Claude,
    Agy,
}

/// What `stalldeck __statusline [--agy] [LIMITS_DIR]` does, and nothing else: reads the payload from
/// stdin (the rest of an oversized one stays unread), and writes its state file under the
/// limits directory: `dir`, else `STALLDECK_LIMITS_DIR`, else `<runtime dir>/limits`. It
/// prints nothing and returns nothing: an agent's status line must never see an error, and a
/// directory that is not private (or cannot be found) is not used.
pub fn run_statusline(of: Tapped, dir: Option<PathBuf>) {
    // Debug builds only: lets a test prove that a panic here is silent and exits 0.
    #[cfg(debug_assertions)]
    if platform::process_env("STALLDECK_TEST_PANIC").is_some() {
        panic!("STALLDECK_TEST_PANIC");
    }
    let Ok(bytes) = read_payload(&mut io::stdin().lock()) else {
        return;
    };
    let now = Utc::now();
    let Some(keep) = kept(of, &bytes) else {
        return;
    };
    let dir = match dir.or_else(|| {
        platform::process_env("STALLDECK_LIMITS_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }) {
        Some(dir) => Some(dir),
        // The runtime directory itself may not exist yet; `ensure_dir` makes one level.
        None => platform::runtime_dir(&platform::process_env).and_then(|runtime| {
            ensure_dir(&runtime).ok()?;
            Some(runtime.join(crate::runtime::LIMITS))
        }),
    };
    let Some(dir) = dir else {
        return;
    };
    if ensure_dir(&dir).is_err() {
        return;
    }
    let _ = keep(&dir, now);
}

/// What writes down, under the limits directory, what is kept of a payload; None for one that leaves
/// everything as it is.
type Keep = Box<dyn FnOnce(&Path, DateTime<Utc>) -> io::Result<()>>;

fn kept(of: Tapped, payload: &[u8]) -> Option<Keep> {
    match of {
        Tapped::Claude => {
            let cap = parse_payload(payload).ok()?;
            Some(Box::new(move |dir, now| write_state(dir, &cap, now)))
        }
        Tapped::Agy => {
            let quota = agy::parse_quota(payload)?;
            Some(Box::new(move |dir, now| agy::write_quota(dir, &quota, now)))
        }
    }
}

/// The state file's content.
#[derive(Serialize, Deserialize)]
struct State {
    v: u32,
    session: String,
    observed_at: i64,
    five_hour: Option<Win>,
    seven_day: Option<Win>,
}

/// Writes `<dir>/claude/<session>.json` through a private temporary and a rename, so a reader
/// sees a whole file or the old one. A temporary there already is a live writer's, unless it
/// is older than about 10 s: then it is removed once and the write retried.
pub fn write_state(dir: &Path, cap: &Capture, now: DateTime<Utc>) -> io::Result<()> {
    if !valid_session(&cap.session) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, TapError::BadSession));
    }
    let state = State {
        v: VERSION,
        session: cap.session.clone(),
        observed_at: now.timestamp(),
        five_hour: cap.five_hour,
        seven_day: cap.seven_day,
    };
    let body = serde_json::to_vec(&state).map_err(io::Error::other)?;
    write_replacing(&dir.join(SUBDIR), &cap.session, &body)
}

/// Puts `body` in `<sub>/<name>.json` through a private temporary and a rename, making `sub` private.
pub(super) fn write_replacing(sub: &Path, name: &str, body: &[u8]) -> io::Result<()> {
    ensure_dir(sub)?;
    let tmp = sub.join(format!(".{name}.tmp"));
    let mut file = create_tmp(&tmp)?;
    let written = file.write_all(body).and_then(|()| file.flush());
    drop(file);
    let done = written.and_then(|()| fs::rename(&tmp, sub.join(format!("{name}.json"))));
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    done
}

/// Creates the temporary; an old plain file in the way is removed once.
fn create_tmp(tmp: &Path) -> io::Result<File> {
    match platform::create_private_file(tmp) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(tmp)?;
            let old = meta
                .modified()
                .ok()
                .and_then(|m| SystemTime::now().duration_since(m).ok())
                .is_some_and(|age| age > STALE_TMP);
            if meta.file_type().is_file() && old {
                fs::remove_file(tmp)?;
                platform::create_private_file(tmp)
            } else {
                Err(e)
            }
        }
        other => other,
    }
}

/// What a state file said, kept while the file does not change.
struct Cached {
    mtime: SystemTime,
    len: u64,
    state: Option<State>,
}

/// Reads the state files back as [`Reading`]s, parsing only those that changed.
pub struct TapReader {
    /// The limits directory.
    limits: PathBuf,
    /// The one in it that holds the files.
    dir: PathBuf,
    seen: HashMap<PathBuf, Cached>,
    #[cfg(test)]
    parses: usize,
}

impl TapReader {
    /// `dir` is the limits directory; the files are in its `claude` subdirectory.
    pub fn new(dir: &Path) -> TapReader {
        TapReader {
            limits: dir.to_path_buf(),
            dir: dir.join(SUBDIR),
            seen: HashMap::new(),
            #[cfg(test)]
            parses: 0,
        }
    }

    /// The figures of the files there now. Files whose figure is over a day old (or, for
    /// those that do not parse, whose mtime is) are removed. Anything that is not a plain
    /// file is left alone, and so is a directory that is not as the tap makes it: a link in its
    /// place would have files deleted that are none of the tap's.
    pub fn read(&mut self, now: DateTime<Utc>) -> Vec<Reading> {
        let entries = platform::is_private_dir(&self.limits)
            .and_then(|()| platform::is_private_dir(&self.dir))
            .and_then(|()| fs::read_dir(&self.dir));
        let Ok(entries) = entries else {
            self.seen.clear();
            return Vec::new();
        };
        let mut live = HashMap::new();
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with('.') || !name.ends_with(".json") {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let path = entry.path();
            let (mtime, len) = (meta.modified().unwrap_or(SystemTime::UNIX_EPOCH), meta.len());
            let cached = match self.seen.remove(&path) {
                Some(c) if c.mtime == mtime && c.len == len => c,
                _ => {
                    #[cfg(test)]
                    {
                        self.parses += 1;
                    }
                    Cached {
                        mtime,
                        len,
                        state: parse_state(&path, len),
                    }
                }
            };
            let observed = cached
                .state
                .as_ref()
                .and_then(|s| DateTime::from_timestamp(s.observed_at, 0));
            let expired = match observed {
                Some(at) => now - at > SWEEP_AFTER,
                None => {
                    let age = SystemTime::now().duration_since(mtime).unwrap_or_default();
                    age > SWEEP_AFTER.to_std().unwrap_or_default()
                }
            };
            if expired {
                let _ = fs::remove_file(&path);
                continue;
            }
            if let (Some(state), Some(at)) = (&cached.state, observed) {
                out.extend(readings(state, at.min(now)));
            }
            live.insert(path, cached);
        }
        self.seen = live;
        out
    }
}

/// The state in `path`, if it is a regular file, whole, small enough and of a version this
/// reads. It is read without following a symlink or blocking on a FIFO (spec §6.5.5).
fn parse_state(path: &Path, len: u64) -> Option<State> {
    if len > MAX_STATE {
        return None;
    }
    let bytes = platform::read_regular_capped(path, MAX_STATE).ok()??;
    let state: State = serde_json::from_slice(&bytes).ok()?;
    (state.v == VERSION).then_some(state)
}

fn readings(state: &State, observed_at: DateTime<Utc>) -> impl Iterator<Item = Reading> {
    [(Window::FiveHour, state.five_hour), (Window::Weekly, state.seven_day)]
        .into_iter()
        .filter_map(move |(window, win)| {
            let win = win?;
            Reading::new(
                LimitAgent::Claude,
                window,
                f64::from(win.used_pct),
                DateTime::from_timestamp(win.resets_at, 0),
                Source::StatusLine,
                observed_at,
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::testing::{TempDir, mode_of, set_mode, symlink};
    use chrono::TimeZone;
    use std::time::{Duration, SystemTime};

    const DOCS: &str = r#"{"session_id":"abc123-def","transcript_path":"/home/u/.claude/projects/x/t.jsonl","cwd":"/home/u/secret-project","version":"2.1.346","model":{"id":"claude-opus-4-1","display_name":"Opus"},"workspace":{"current_dir":"/home/u/secret-project","project_dir":"/home/u/secret-project"},"rate_limits":{"five_hour":{"used_percentage":23.5,"resets_at":1738425600},"seven_day":{"used_percentage":41.2,"resets_at":1738857600}}}"#;

    fn now() -> DateTime<Utc> {
        Utc.timestamp_opt(1_738_425_000, 0).unwrap()
    }

    fn cap(session: &str) -> Capture {
        Capture {
            session: session.into(),
            five_hour: Some(Win {
                used_pct: 23.5,
                resets_at: 1_738_425_600,
            }),
            seven_day: None,
        }
    }

    #[test]
    fn docs_example_payload_is_read() {
        let c = parse_payload(DOCS.as_bytes()).unwrap();
        assert_eq!(c.session, "abc123-def");
        assert_eq!(
            c.five_hour,
            Some(Win {
                used_pct: 23.5,
                resets_at: 1_738_425_600
            })
        );
        assert_eq!(
            c.seven_day,
            Some(Win {
                used_pct: 41.2,
                resets_at: 1_738_857_600
            })
        );
    }

    #[test]
    fn missing_rate_limits_gives_empty_windows() {
        let c = parse_payload(br#"{"session_id":"s1","cwd":"/x"}"#).unwrap();
        assert_eq!((c.five_hour, c.seven_day), (None, None));
        let c = parse_payload(br#"{"session_id":"s1","rate_limits":null}"#).unwrap();
        assert_eq!((c.five_hour, c.seven_day), (None, None));
    }

    #[test]
    fn one_window_may_be_missing() {
        let c = parse_payload(
            br#"{"session_id":"s1","rate_limits":{"seven_day":{"used_percentage":5,"resets_at":1738857600}}}"#,
        )
        .unwrap();
        assert_eq!(c.five_hour, None);
        assert_eq!(
            c.seven_day,
            Some(Win {
                used_pct: 5.0,
                resets_at: 1_738_857_600
            })
        );
    }

    #[test]
    fn out_of_range_percentage_is_clamped() {
        let c = parse_payload(
            br#"{"session_id":"s1","rate_limits":{"five_hour":{"used_percentage":140,"resets_at":1},"seven_day":{"used_percentage":-3,"resets_at":2}}}"#,
        )
        .unwrap();
        assert_eq!(c.five_hour.unwrap().used_pct, 100.0);
        assert_eq!(c.seven_day.unwrap().used_pct, 0.0);
    }

    #[test]
    fn non_numeric_window_is_dropped() {
        let c = parse_payload(
            br#"{"session_id":"s1","rate_limits":{"five_hour":{"used_percentage":"high","resets_at":1},"seven_day":{"used_percentage":5,"resets_at":"soon"}}}"#,
        )
        .unwrap();
        assert_eq!((c.five_hour, c.seven_day), (None, None));
        let c = parse_payload(br#"{"session_id":"s1","rate_limits":{"five_hour":7,"seven_day":[]}}"#).unwrap();
        assert_eq!((c.five_hour, c.seven_day), (None, None));
        let c = parse_payload(br#"{"session_id":"s1","rate_limits":"x"}"#).unwrap();
        assert_eq!((c.five_hour, c.seven_day), (None, None));
    }

    #[test]
    fn garbage_is_an_error() {
        for bad in [&b"not json"[..], b"[1,2]", b"", b"{}", b"null"] {
            assert!(parse_payload(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn oversized_input_is_refused() {
        let mut big = br#"{"session_id":"s1","pad":""#.to_vec();
        big.resize(MAX_PAYLOAD, b'a');
        big.extend_from_slice(b"\"}");
        assert_eq!(parse_payload(&big), Err(TapError::TooLarge));
        let read = read_payload(&mut &big[..]).unwrap();
        assert_eq!(read.len(), MAX_PAYLOAD + 1);
    }

    #[test]
    fn session_id_is_sanitised() {
        let id = |s: &str| format!(r#"{{"session_id":"{s}"}}"#);
        for bad in ["../x", "a/b", &"a".repeat(65), "", "caffè", "a b", "."] {
            assert!(parse_payload(id(bad).as_bytes()).is_err(), "{bad:?}");
        }
        assert!(parse_payload(id("abc123-def").as_bytes()).is_ok());
        assert!(parse_payload(id(&"a".repeat(64)).as_bytes()).is_ok());
        assert!(parse_payload(br#"{"session_id":7}"#).is_err());
    }

    #[test]
    fn nothing_else_is_kept() {
        let dir = TempDir::new("tap-keep");
        write_state(dir.path(), &parse_payload(DOCS.as_bytes()).unwrap(), now()).unwrap();
        let text = std::fs::read_to_string(dir.path().join("claude/abc123-def.json")).unwrap();
        for leak in [
            "secret-project",
            "/home/u",
            "transcript",
            "claude-opus",
            "Opus",
            "2.1.346",
            "cwd",
        ] {
            assert!(!text.contains(leak), "{leak}");
        }
        assert_eq!(
            text,
            r#"{"v":1,"session":"abc123-def","observed_at":1738425000,"five_hour":{"used_pct":23.5,"resets_at":1738425600},"seven_day":{"used_pct":41.2,"resets_at":1738857600}}"#
        );
    }

    #[test]
    fn state_file_is_0600_in_a_0700_dir() {
        let dir = TempDir::new("tap-modes");
        write_state(dir.path(), &cap("s1"), now()).unwrap();
        let (sub, file) = (dir.path().join("claude"), dir.path().join("claude/s1.json"));
        let Some(mode) = mode_of(&file) else { return };
        assert_eq!(mode, 0o600);
        assert_eq!(mode_of(&sub), Some(0o700));
        assert!(!dir.path().join("claude/.s1.tmp").exists());
    }

    #[test]
    fn a_symlinked_temporary_is_not_followed() {
        let dir = TempDir::new("tap-link");
        let sub = dir.path().join("claude");
        crate::runtime::ensure_dir(&sub).unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        symlink(&victim, &sub.join(".s1.tmp")).unwrap();
        assert!(write_state(dir.path(), &cap("s1"), now()).is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert!(
            std::fs::symlink_metadata(sub.join(".s1.tmp"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn an_old_temporary_is_removed_once_and_the_write_retried() {
        let dir = TempDir::new("tap-old");
        let sub = dir.path().join("claude");
        crate::runtime::ensure_dir(&sub).unwrap();
        let tmp = sub.join(".s1.tmp");
        std::fs::write(&tmp, "stale").unwrap();
        let old = SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_modified(old)
            .unwrap();
        write_state(dir.path(), &cap("s1"), now()).unwrap();
        assert!(!tmp.exists());
        assert!(std::fs::read_to_string(sub.join("s1.json")).unwrap().contains("23.5"));
    }

    #[test]
    fn a_fresh_temporary_fails_the_write_quietly() {
        let dir = TempDir::new("tap-fresh");
        let sub = dir.path().join("claude");
        crate::runtime::ensure_dir(&sub).unwrap();
        let tmp = sub.join(".s1.tmp");
        std::fs::write(&tmp, "mine").unwrap();
        let err = write_state(dir.path(), &cap("s1"), now()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&tmp).unwrap(), "mine");
        assert!(!sub.join("s1.json").exists());
    }

    #[test]
    fn a_file_replaces_the_previous_one() {
        let dir = TempDir::new("tap-replace");
        write_state(dir.path(), &cap("s1"), now()).unwrap();
        let mut second = cap("s1");
        second.five_hour = Some(Win {
            used_pct: 80.0,
            resets_at: 1_738_425_700,
        });
        write_state(dir.path(), &second, now()).unwrap();
        let text = std::fs::read_to_string(dir.path().join("claude/s1.json")).unwrap();
        assert!(text.contains("80") && !text.contains("23.5"));
    }

    /// A limits directory as the tap makes it, for this user only.
    fn limits(tag: &str) -> TempDir {
        let dir = TempDir::new(tag);
        set_mode(dir.path(), 0o700).unwrap();
        dir
    }

    fn put(dir: &TempDir, name: &str, body: &str) {
        let sub = dir.path().join("claude");
        crate::runtime::ensure_dir(&sub).unwrap();
        std::fs::write(sub.join(name), body).unwrap();
    }

    #[test]
    fn readings_carry_agent_source_and_time() {
        let dir = limits("tap-read");
        write_state(dir.path(), &parse_payload(DOCS.as_bytes()).unwrap(), now()).unwrap();
        let got = TapReader::new(dir.path()).read(now());
        assert_eq!(got.len(), 2);
        let five = got.iter().find(|r| r.window == Window::FiveHour).unwrap();
        assert_eq!((five.agent, five.source), (LimitAgent::Claude, Source::StatusLine));
        assert_eq!(five.used_pct, 23.5);
        assert_eq!(five.resets_at, Some(Utc.timestamp_opt(1_738_425_600, 0).unwrap()));
        assert_eq!(five.observed_at, now());
        assert!(got.iter().any(|r| r.window == Window::Weekly));
        // A file written "in the future" is read as now.
        let earlier = now() - chrono::TimeDelta::minutes(10);
        let got = TapReader::new(dir.path()).read(earlier);
        assert!(got.iter().all(|r| r.observed_at == earlier));
    }

    const OK: &str = r#"{"v":1,"session":"s1","observed_at":1738425000,"five_hour":{"used_pct":10,"resets_at":1738425600},"seven_day":null}"#;

    #[test]
    fn torn_and_dot_files_are_ignored() {
        let dir = limits("tap-torn");
        put(&dir, "torn.json", &OK[..40]);
        put(&dir, ".hidden.json", OK);
        put(&dir, ".s1.tmp", OK);
        put(&dir, "other.txt", OK);
        assert!(TapReader::new(dir.path()).read(now()).is_empty());
        put(&dir, "good.json", OK);
        assert_eq!(TapReader::new(dir.path()).read(now()).len(), 1);
    }

    #[test]
    fn an_unknown_version_is_ignored() {
        let dir = limits("tap-version");
        put(&dir, "s1.json", &OK.replace("\"v\":1", "\"v\":2"));
        assert!(TapReader::new(dir.path()).read(now()).is_empty());
    }

    #[test]
    fn an_oversized_file_is_ignored() {
        let dir = limits("tap-big");
        put(&dir, "s1.json", &format!("{OK}{}", " ".repeat(64 * 1024)));
        assert!(TapReader::new(dir.path()).read(now()).is_empty());
    }

    #[test]
    fn old_files_are_swept() {
        let dir = limits("tap-sweep");
        let sub = dir.path().join("claude");
        put(&dir, "old.json", &OK.replace("1738425000", "1738300000"));
        put(&dir, "junk.json", "not json");
        put(&dir, "fresh.json", OK);
        put(&dir, "junk-fresh.json", "not json");
        let old = SystemTime::now() - Duration::from_secs(48 * 3600);
        std::fs::File::options()
            .write(true)
            .open(sub.join("junk.json"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let victim = dir.path().join("victim.json");
        std::fs::write(&victim, OK.replace("1738425000", "1738300000")).unwrap();
        symlink(&victim, &sub.join("link.json")).unwrap();
        std::fs::create_dir(sub.join("dir.json")).unwrap();
        let got = TapReader::new(dir.path()).read(now());
        assert_eq!(got.len(), 1);
        assert!(!sub.join("old.json").exists());
        assert!(!sub.join("junk.json").exists());
        assert!(sub.join("fresh.json").exists());
        assert!(sub.join("junk-fresh.json").exists());
        assert!(victim.exists());
        assert!(std::fs::symlink_metadata(sub.join("link.json")).is_ok());
        assert!(sub.join("dir.json").is_dir());
    }

    const OLD: &str = r#"{"v":1,"session":"s1","observed_at":1738300000,"five_hour":null,"seven_day":null}"#;

    /// Old files are deleted there, and those in a folder of the user's own are not the tap's.
    #[test]
    fn a_link_in_place_of_the_folder_is_not_followed() {
        let (dir, elsewhere) = (limits("tap-linked"), limits("tap-elsewhere"));
        let mut reader = TapReader::new(dir.path());
        put(&dir, "s1.json", OK);
        assert_eq!(reader.read(now()).len(), 1);
        std::fs::remove_dir_all(dir.path().join("claude")).unwrap();
        for (name, body) in [("notes.json", OLD), ("s1.json", OK)] {
            std::fs::write(elsewhere.path().join(name), body).unwrap();
        }
        symlink(elsewhere.path(), &dir.path().join("claude")).unwrap();
        assert!(reader.read(now()).is_empty());
        assert!(reader.seen.is_empty(), "nor is it kept for later");
        assert!(elsewhere.path().join("notes.json").exists());
    }

    #[test]
    fn a_directory_that_others_can_enter_is_left_alone() {
        for wide in ["", "claude"] {
            let dir = limits("tap-wide");
            put(&dir, "old.json", OLD);
            put(&dir, "s1.json", OK);
            let wide = dir.path().join(wide);
            set_mode(&wide, 0o755).unwrap();
            if mode_of(&wide).is_none() {
                return;
            }
            let shown = wide.display();
            assert!(TapReader::new(dir.path()).read(now()).is_empty(), "{shown}");
            assert!(dir.path().join("claude/old.json").exists(), "{shown}");
        }
    }

    #[test]
    fn unchanged_files_are_not_reparsed() {
        let dir = limits("tap-cache");
        put(&dir, "s1.json", OK);
        let mut reader = TapReader::new(dir.path());
        assert_eq!(reader.read(now()).len(), 1);
        assert_eq!(reader.read(now()).len(), 1);
        assert_eq!(reader.parses, 1);
        put(&dir, "s1.json", &OK.replace("\"used_pct\":10", "\"used_pct\":11.5"));
        let got = reader.read(now());
        assert_eq!(got[0].used_pct, 11.5);
        assert_eq!(reader.parses, 2);
    }

    #[test]
    fn a_missing_directory_is_empty() {
        let dir = limits("tap-none");
        assert!(TapReader::new(&dir.path().join("nope")).read(now()).is_empty());
    }
}
