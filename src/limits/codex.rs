//! The Codex reader (spec §6.5.6): the limits Codex writes into its own session log. stalltop
//! reports a Codex limit only at 100 %, so the percentages are read here, with stalltop's
//! public pieces (`Roots`, `local_day`, `day_dir`, `JsonlTail`) and nothing of stalltop changed.

use super::snapshot::{Reading, Source, Window};
use crate::model::Agent;
use chrono::{DateTime, Utc};
use serde_json::Value;
use stalltop::providers::codex::day_dir;
use stalltop::providers::{Roots, local_day};
use stalltop::tail::JsonlTail;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What is known of one rollout file.
struct Tracked {
    tail: JsonlTail,
    /// The file's size and modification time at the last read: equal means nothing to read.
    stamp: Option<(u64, SystemTime)>,
    /// The figures of the last event that carried a `rate_limits` object.
    last: Vec<Figure>,
}

#[derive(Clone, Copy)]
struct Figure {
    window: Window,
    used_pct: f64,
    resets_at: Option<DateTime<Utc>>,
    /// The event's own time, if it had one.
    at: Option<DateTime<Utc>>,
}

/// Reads today's and yesterday's rollouts under every Codex sessions root.
pub struct CodexReader {
    sessions: Vec<PathBuf>,
    files: HashMap<PathBuf, Tracked>,
}

impl CodexReader {
    /// `roots.codex/sessions` and `<home or $HOME>/snap/codex/current/sessions`.
    pub fn new(roots: &Roots, home: Option<&Path>) -> CodexReader {
        let mut sessions = vec![roots.codex.join("sessions")];
        let home = home
            .map(Path::to_path_buf)
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from));
        if let Some(home) = home {
            let snap = home.join("snap/codex/current/sessions");
            if !sessions.contains(&snap) {
                sessions.push(snap);
            }
        }
        CodexReader {
            sessions,
            files: HashMap::new(),
        }
    }

    /// The readings of every rollout of the last two local days.
    pub fn read(&mut self, now: DateTime<Utc>) -> Vec<Reading> {
        let today = local_day(now);
        let mut found = Vec::new();
        for root in &self.sessions {
            for day in [Some(today), today.pred_opt()].into_iter().flatten() {
                rollouts_in(&day_dir(root, day), &mut found);
            }
        }
        found.sort();
        found.dedup();
        self.files.retain(|path, _| found.contains(path));
        let mut out = Vec::new();
        for path in found {
            let tracked = self.files.entry(path.clone()).or_insert_with(|| Tracked {
                tail: JsonlTail::new(&path),
                stamp: None,
                last: Vec::new(),
            });
            let mtime = refresh(tracked);
            let Some(mtime) = mtime else { continue };
            for fig in &tracked.last {
                let at = fig.at.unwrap_or_else(|| DateTime::<Utc>::from(mtime));
                out.extend(Reading::new(
                    Agent::Codex,
                    fig.window,
                    fig.used_pct,
                    fig.resets_at,
                    Source::Rollout,
                    at,
                ));
            }
        }
        out
    }
}

/// Reads what was appended, unless the file is as it was. The file's mtime, if it can be read.
fn refresh(t: &mut Tracked) -> Option<SystemTime> {
    let meta = std::fs::metadata(t.tail.path()).ok()?;
    let mtime = meta.modified().ok()?;
    let stamp = (meta.len(), mtime);
    if t.stamp == Some(stamp) {
        return Some(mtime);
    }
    let Ok(read) = t.tail.read_new() else {
        return Some(mtime);
    };
    if read.reset {
        t.last.clear();
    }
    for line in read.lines.iter().filter(|l| l.contains("rate_limits")) {
        if let Some(figures) = parse(line) {
            t.last = figures;
        }
    }
    t.stamp = Some(stamp);
    Some(mtime)
}

/// The figures of a `token_count` event whose `rate_limits` is an object; None for any other
/// line (a `null` or absent `rate_limits` does not replace an earlier figure).
fn parse(line: &str) -> Option<Vec<Figure>> {
    let v: Value = serde_json::from_str(line).ok()?;
    let payload = &v["payload"];
    if payload["type"] != "token_count" || !payload["rate_limits"].is_object() {
        return None;
    }
    let at = v["timestamp"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc));
    let mut figures = Vec::new();
    for key in ["primary", "secondary"] {
        let w = &payload["rate_limits"][key];
        let window = match w["window_minutes"].as_i64() {
            Some(300) => Window::FiveHour,
            Some(10_080) => Window::Weekly,
            _ => continue,
        };
        let Some(used_pct) = w["used_percent"].as_f64() else {
            continue;
        };
        let resets_at = w["resets_at"].as_i64().and_then(|s| DateTime::from_timestamp(s, 0));
        figures.push(Figure {
            window,
            used_pct,
            resets_at,
            at,
        });
    }
    Some(figures)
}

fn rollouts_in(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    out.extend(entries.flatten().map(|e| e.path()).filter(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::testing::TempDir;
    use chrono::{Local, TimeDelta, TimeZone};
    use std::fs::{File, OpenOptions};
    use std::io::Write;

    const BOTH: &str = r#"{"timestamp":"2026-09-26T11:45:00.000Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"primary":{"used_percent":100.0,"window_minutes":300,"resets_at":1790431200},"secondary":{"used_percent":61.0,"window_minutes":10080,"resets_at":1790900000}}}}"#;

    fn ev(ts: &str, rl: &str) -> String {
        format!(
            r#"{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"token_count","info":null,"rate_limits":{rl}}}}}"#
        )
    }

    fn reader(home: &Path) -> CodexReader {
        CodexReader::new(&Roots::resolve(Some(home)), Some(home))
    }

    /// `<sessions>/YYYY/MM/DD/rollout-<name>.jsonl` for the local day `days_ago` days before `now`.
    fn rollout(sessions: &Path, now: DateTime<Utc>, days_ago: i64, name: &str, body: &str) -> PathBuf {
        let day = local_day(now - TimeDelta::days(days_ago));
        let dir = day_dir(sessions, day);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("rollout-{name}.jsonl"));
        std::fs::write(&path, body).unwrap();
        path
    }

    fn codex(home: &Path) -> PathBuf {
        home.join(".codex/sessions")
    }

    fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, 0).unwrap()
    }

    #[test]
    fn both_windows_are_read_by_their_minutes() {
        let home = TempDir::new("codex-both");
        let now = Utc::now();
        rollout(&codex(home.path()), now, 0, "a", &format!("{BOTH}\n"));
        let got = reader(home.path()).read(now);
        assert_eq!(got.len(), 2);
        let five = got.iter().find(|r| r.window == Window::FiveHour).unwrap();
        let week = got.iter().find(|r| r.window == Window::Weekly).unwrap();
        assert_eq!((five.used_pct, five.resets_at), (100.0, Some(at(1_790_431_200))));
        assert_eq!((week.used_pct, week.resets_at), (61.0, Some(at(1_790_900_000))));
        assert!(
            got.iter()
                .all(|r| r.source == Source::Rollout && r.agent == Agent::Codex)
        );
    }

    #[test]
    fn windows_are_told_apart_by_minutes_not_by_name() {
        let home = TempDir::new("codex-minutes");
        let now = Utc::now();
        let line = ev(
            "2026-09-26T11:45:00.000Z",
            r#"{"primary":{"used_percent":7.0,"window_minutes":10080,"resets_at":1790900000}}"#,
        );
        rollout(&codex(home.path()), now, 0, "a", &format!("{line}\n"));
        let got = reader(home.path()).read(now);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].window, got[0].used_pct), (Window::Weekly, 7.0));
    }

    #[test]
    fn an_unknown_window_length_is_ignored() {
        let home = TempDir::new("codex-unknown");
        let now = Utc::now();
        let line = ev(
            "2026-09-26T11:45:00.000Z",
            r#"{"primary":{"used_percent":7.0,"window_minutes":60,"resets_at":1790900000},"secondary":{"used_percent":9.0,"resets_at":1790900000}}"#,
        );
        rollout(&codex(home.path()), now, 0, "a", &format!("{line}\n"));
        assert!(reader(home.path()).read(now).is_empty());
    }

    #[test]
    fn null_windows_give_nothing() {
        let home = TempDir::new("codex-null");
        let now = Utc::now();
        let nulls = ev("2026-09-26T11:45:00.000Z", r#"{"primary":null,"secondary":null}"#);
        rollout(&codex(home.path()), now, 0, "a", &format!("{nulls}\n"));
        let absent = r#"{"timestamp":"2026-09-26T11:45:00.000Z","type":"event_msg","payload":{"type":"token_count","info":null}}"#;
        rollout(&codex(home.path()), now, 0, "b", &format!("{absent}\n"));
        assert!(reader(home.path()).read(now).is_empty());
    }

    #[test]
    fn only_the_latest_event_of_a_file_counts() {
        let home = TempDir::new("codex-latest");
        let now = Utc::now();
        let old = ev(
            "2026-09-26T11:00:00.000Z",
            r#"{"primary":{"used_percent":10.0,"window_minutes":300,"resets_at":1790431200},"secondary":{"used_percent":5.0,"window_minutes":10080,"resets_at":1790900000}}"#,
        );
        let new = ev(
            "2026-09-26T12:00:00.000Z",
            r#"{"primary":{"used_percent":20.0,"window_minutes":300,"resets_at":1790431200}}"#,
        );
        // A later event without figures does not take the last one back.
        let none = r#"{"timestamp":"2026-09-26T12:30:00.000Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":null}}"#;
        rollout(&codex(home.path()), now, 0, "a", &format!("{old}\n{new}\n{none}\n"));
        let got = reader(home.path()).read(now);
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].window, got[0].used_pct), (Window::FiveHour, 20.0));
    }

    #[test]
    fn observed_at_is_the_events_timestamp_else_the_mtime() {
        let home = TempDir::new("codex-observed");
        let now = Utc::now();
        let win = r#"{"primary":{"used_percent":20.0,"window_minutes":300,"resets_at":1790431200}}"#;
        let stamped = ev("2026-09-26T12:00:00.000Z", win);
        rollout(&codex(home.path()), now, 0, "a", &format!("{stamped}\n"));
        let got = reader(home.path()).read(now);
        assert_eq!(got[0].observed_at, Utc.with_ymd_and_hms(2026, 9, 26, 12, 0, 0).unwrap());

        let home = TempDir::new("codex-observed2");
        let bare =
            format!(r#"{{"type":"event_msg","payload":{{"type":"token_count","info":null,"rate_limits":{win}}}}}"#);
        let path = rollout(&codex(home.path()), now, 0, "a", &format!("{bare}\n"));
        let mtime = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_790_000_000);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let got = reader(home.path()).read(now);
        assert_eq!(got[0].observed_at, at(1_790_000_000));
    }

    #[test]
    fn the_snap_root_is_read() {
        let home = TempDir::new("codex-snap");
        let now = Utc::now();
        let snap = home.path().join("snap/codex/current/sessions");
        rollout(&snap, now, 0, "a", &format!("{BOTH}\n"));
        assert_eq!(reader(home.path()).read(now).len(), 2);
    }

    #[test]
    fn yesterdays_file_is_read_and_older_ones_are_not() {
        let home = TempDir::new("codex-days");
        let now = Utc::now();
        let sessions = codex(home.path());
        rollout(&sessions, now, 1, "yesterday", &format!("{BOTH}\n"));
        assert_eq!(reader(home.path()).read(now).len(), 2);

        let home = TempDir::new("codex-days2");
        let sessions = codex(home.path());
        rollout(&sessions, now, 2, "older", &format!("{BOTH}\n"));
        assert!(reader(home.path()).read(now).is_empty());
        // The day is the local one.
        assert_eq!(local_day(now), now.with_timezone(&Local).date_naive());
    }

    #[test]
    fn a_missing_sessions_directory_is_empty() {
        let home = TempDir::new("codex-missing");
        assert!(reader(&home.path().join("nope")).read(Utc::now()).is_empty());
        assert!(reader(home.path()).read(Utc::now()).is_empty());
    }

    #[test]
    fn a_half_written_last_line_waits_for_the_next_read() {
        let home = TempDir::new("codex-half");
        let now = Utc::now();
        let line = format!("{BOTH}\n");
        let (head, tail) = line.split_at(line.len() / 2);
        let path = rollout(&codex(home.path()), now, 0, "a", head);
        let mut r = reader(home.path());
        assert!(r.read(now).is_empty());
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(tail.as_bytes())
            .unwrap();
        assert_eq!(r.read(now).len(), 2);
    }

    #[test]
    fn an_unchanged_file_is_not_reread() {
        let home = TempDir::new("codex-unchanged");
        let now = Utc::now();
        let path = rollout(&codex(home.path()), now, 0, "a", &format!("{BOTH}\n"));
        let mut r = reader(home.path());
        assert_eq!(r.read(now).len(), 2);
        // Another content of the same size and mtime: only a reread would see it.
        let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
        let other = BOTH.replace("61.0", "62.0");
        std::fs::write(&path, format!("{other}\n")).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let got = r.read(now);
        assert_eq!(got.iter().find(|x| x.window == Window::Weekly).unwrap().used_pct, 61.0);
        // A changed file is read again.
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        assert_eq!(r.read(now).len(), 2);
    }
}
