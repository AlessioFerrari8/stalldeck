//! agy's status line (spec §6.5.14): what it hands to `stalldeck __statusline --agy` about its quota,
//! and the one file that carries the figures from there to the daemon. Nothing else of the payload,
//! which also names the account's address, the conversation's title and paths, leaves this module.

use super::LimitAgent;
use super::snapshot::{Reading, Source, Window};
use super::tap::{MAX_PAYLOAD, MAX_STATE, write_replacing};
use crate::platform;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::io;
use std::path::Path;

/// The directory under the limits directory that holds agy's file.
const SUBDIR: &str = "agy";
/// One file for every pane: the quota belongs to the account, and the newest word on it wins, since a
/// use that agy reports can go down.
const FILE: &str = "quota";
/// The state file format.
const VERSION: u32 = 1;

/// One window of the quota.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Win {
    pub used_pct: f32,
    /// Unix seconds.
    pub resets_at: Option<i64>,
}

/// The quota of the models a pane is using. A window that agy says nothing usable of is None.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Quota {
    pub five_hour: Option<Win>,
    pub weekly: Option<Win>,
}

/// What a status line payload says of the quota; None when it says nothing of one, so that what an
/// earlier payload said stands.
///
/// agy counts two groups of models apart, and its buckets are named after them: `3p` for Claude and GPT
/// models, `gemini` for Gemini's. Only the group of the model in use is taken, and no figure when that
/// cannot be told.
pub fn parse_quota(bytes: &[u8]) -> Option<Quota> {
    if bytes.len() > MAX_PAYLOAD {
        return None;
    }
    let payload: Value = serde_json::from_slice(bytes).ok()?;
    let buckets = payload.get("quota")?.as_object().filter(|q| !q.is_empty())?;
    let Some(group) = group(&payload["model"]) else {
        return Some(Quota::default());
    };
    Some(Quota {
        five_hour: window(buckets, group, "-5h"),
        weekly: window(buckets, group, "-weekly"),
    })
}

/// The group of the model the payload names, by its id or, as older versions wrote it, its display name.
fn group(model: &Value) -> Option<&'static str> {
    let names = ["id", "display_name"].map(|key| model[key].as_str().unwrap_or_default());
    let names = names.join(" ").to_ascii_lowercase();
    if names.contains("claude") || names.contains("gpt") {
        Some("3p")
    } else if names.contains("gemini") {
        Some("gemini")
    } else {
        None
    }
}

/// The most used of `group`'s buckets whose name ends in `suffix`.
fn window(buckets: &Map<String, Value>, group: &str, suffix: &str) -> Option<Win> {
    let of_group = buckets.iter().filter(|(name, _)| {
        let rest = name.strip_prefix(group);
        rest.is_some_and(|rest| rest.starts_with('-') && rest.ends_with(suffix))
    });
    of_group
        .filter_map(|(_, bucket)| win(bucket))
        .max_by(|a, b| a.used_pct.total_cmp(&b.used_pct))
}

/// A bucket's figure. It states the part that is left; a bucket that does not (agy leaves out what it
/// does not know, and may count an amount instead) has none, and neither has one that is disabled or
/// whose reset time cannot be read.
fn win(bucket: &Value) -> Option<Win> {
    if bucket["disabled"].as_bool() == Some(true) {
        return None;
    }
    let left = bucket["remaining_fraction"]
        .as_f64()
        .filter(|f| (0.0..=1.0).contains(f))?;
    let resets_at = match &bucket["reset_time"] {
        Value::Null => None,
        time => Some(DateTime::parse_from_rfc3339(time.as_str()?).ok()?.timestamp()),
    };
    Some(Win {
        used_pct: ((1.0 - left) * 100.0) as f32,
        resets_at,
    })
}

/// The state file's content.
#[derive(Serialize, Deserialize)]
struct State {
    v: u32,
    observed_at: i64,
    five_hour: Option<Win>,
    weekly: Option<Win>,
}

/// Writes `<dir>/agy/quota.json` in place of what was there.
pub fn write_quota(dir: &Path, quota: &Quota, now: DateTime<Utc>) -> io::Result<()> {
    let state = State {
        v: VERSION,
        observed_at: now.timestamp(),
        five_hour: quota.five_hour,
        weekly: quota.weekly,
    };
    let body = serde_json::to_vec(&state).map_err(io::Error::other)?;
    write_replacing(&dir.join(SUBDIR), FILE, &body)
}

/// The figures of the file under `dir`, read with the care the tap's files are.
pub fn read_quota(dir: &Path, now: DateTime<Utc>) -> Vec<Reading> {
    let sub = dir.join(SUBDIR);
    let private = platform::is_private_dir(dir).and_then(|()| platform::is_private_dir(&sub));
    let read = private.and_then(|()| platform::read_regular_capped(&sub.join(format!("{FILE}.json")), MAX_STATE));
    let Ok(Some(bytes)) = read else {
        return Vec::new();
    };
    let Ok(state) = serde_json::from_slice::<State>(&bytes) else {
        return Vec::new();
    };
    let at = DateTime::from_timestamp(state.observed_at, 0).filter(|_| state.v == VERSION);
    let Some(at) = at else {
        return Vec::new();
    };
    [(Window::FiveHour, state.five_hour), (Window::Weekly, state.weekly)]
        .into_iter()
        .filter_map(|(window, win)| {
            let win = win?;
            let resets_at = win.resets_at.and_then(|s| DateTime::from_timestamp(s, 0));
            let used = f64::from(win.used_pct);
            Reading::new(
                LimitAgent::Agy,
                window,
                used,
                resets_at,
                Source::StatusLine,
                at.min(now),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::testing::{TempDir, mode_of, symlink};
    use chrono::{TimeDelta, TimeZone};

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 24, 10, 0, 0).unwrap()
    }

    /// A payload as agy's documentation shows it, with both groups and what must not be kept.
    fn payload(model: &str) -> String {
        format!(
            r#"{{"session_id":"s-1","conversation_id":"s-1","email":"who@example.com","title":"secret plan",
            "cwd":"/home/u/secret","transcript_path":"/home/u/secret/t.jsonl","model":{model},
            "quota":{{
              "gemini-5h":{{"remaining_fraction":0.75,"reset_time":"2026-12-24T12:00:00Z","reset_in_seconds":7200}},
              "gemini-weekly":{{"remaining_fraction":0.5,"reset_time":"2026-12-28T12:00:00Z"}},
              "3p-5h":{{"remaining_fraction":0.1,"reset_time":"2026-12-24T11:00:00Z"}},
              "3p-weekly":{{"remaining_fraction":1,"reset_time":"2026-12-29T12:00:00Z"}}}}}}"#
        )
    }

    const GEMINI: &str = r#"{"id":"gemini-3-pro","display_name":"Gemini 3 Pro"}"#;

    fn used(quota: Quota) -> (Option<f32>, Option<f32>) {
        (quota.five_hour.map(|w| w.used_pct), quota.weekly.map(|w| w.used_pct))
    }

    fn of(model: &str) -> (Option<f32>, Option<f32>) {
        used(parse_quota(payload(model).as_bytes()).unwrap())
    }

    #[test]
    fn the_group_of_the_model_in_use_is_taken() {
        assert_eq!(of(GEMINI), (Some(25.0), Some(50.0)));
        for third in [
            r#"{"id":"claude-sonnet-4-6"}"#,
            r#"{"id":"gpt-oss-120b-medium"}"#,
            // Before 1.6.4 the id was the label.
            r#"{"id":"Claude Opus 4.6 (Thinking)"}"#,
            r#"{"id":"MODEL_PLACEHOLDER_M35","display_name":"Claude Sonnet 4.6"}"#,
        ] {
            assert_eq!(of(third), (Some(90.0), Some(0.0)), "{third}");
        }
        // Which group a model that says neither counts in is not known.
        for unknown in [r#"{"id":"MODEL_PLACEHOLDER_M35"}"#, "{}", "null", r#""gemini""#] {
            assert_eq!(of(unknown), (None, None), "{unknown}");
        }
    }

    #[test]
    fn the_reset_time_is_read_as_utc() {
        let quota = parse_quota(payload(GEMINI).as_bytes()).unwrap();
        let noon = Utc.with_ymd_and_hms(2026, 12, 24, 12, 0, 0).unwrap();
        assert_eq!(quota.five_hour.unwrap().resets_at, Some(noon.timestamp()));
    }

    fn five_hour(bucket: &str) -> Option<Win> {
        let text = format!(r#"{{"model":{GEMINI},"quota":{{"gemini-5h":{bucket}}}}}"#);
        parse_quota(text.as_bytes()).unwrap().five_hour
    }

    #[test]
    fn a_bucket_that_does_not_say_what_is_left_has_no_figure() {
        for bucket in [
            r#"{"reset_time":"2026-12-24T12:00:00Z"}"#,
            r#"{"remaining_amount":12}"#,
            r#"{"remaining_fraction":1.5}"#,
            r#"{"remaining_fraction":-0.1}"#,
            r#"{"remaining_fraction":"0.5"}"#,
            r#"{"remaining_fraction":0.5,"disabled":true}"#,
            r#"{"remaining_fraction":0.5,"reset_time":"soon"}"#,
            r#"{"remaining_fraction":0.5,"reset_time":1798000000}"#,
            "null",
            "[]",
        ] {
            assert_eq!(five_hour(bucket), None, "{bucket}");
        }
        assert_eq!(five_hour(r#"{"remaining_fraction":0}"#).unwrap().used_pct, 100.0);
        assert_eq!(five_hour(r#"{"remaining_fraction":0.5}"#).unwrap().resets_at, None);
    }

    #[test]
    fn a_bucket_is_told_by_its_group_and_its_end() {
        let text = format!(
            r#"{{"model":{GEMINI},"quota":{{"geminix-5h":{{"remaining_fraction":0}},"gemini-daily":{{"remaining_fraction":0}},
            "gemini-flash-5h":{{"remaining_fraction":0.8}},"gemini-pro-5h":{{"remaining_fraction":0.4}},"weekly":{{"remaining_fraction":0}}}}}}"#
        );
        let (five_hour, weekly) = used(parse_quota(text.as_bytes()).unwrap());
        assert_eq!((five_hour.map(f32::round), weekly), (Some(60.0), None));
    }

    #[test]
    fn a_payload_without_a_quota_says_nothing_of_it() {
        for text in [
            r#"{"model":{"id":"gemini-3-pro"}}"#,
            r#"{"model":{"id":"gemini-3-pro"},"quota":{}}"#,
            r#"{"quota":null}"#,
            r#"{"quota":[1]}"#,
            "[]",
            "not json",
        ] {
            assert_eq!(parse_quota(text.as_bytes()), None, "{text}");
        }
        let large = format!("{}{}", payload(GEMINI), " ".repeat(MAX_PAYLOAD));
        assert_eq!(parse_quota(large.as_bytes()), None);
    }

    /// A limits directory in a temporary one, as the tap makes it.
    fn limits(tag: &str) -> (TempDir, std::path::PathBuf) {
        let base = TempDir::new(tag);
        let dir = base.path().join("limits");
        crate::runtime::ensure_dir(&dir).unwrap();
        (base, dir)
    }

    fn write(dir: &Path, text: &str, at: DateTime<Utc>) {
        write_quota(dir, &parse_quota(text.as_bytes()).unwrap(), at).unwrap();
    }

    #[test]
    fn nothing_but_the_figures_is_stored() {
        let (_base, dir) = limits("agy-stored");
        write(&dir, &payload(GEMINI), now());
        let file = dir.join("agy/quota.json");
        assert_eq!(mode_of(&file).unwrap(), 0o600);
        let text = std::fs::read_to_string(&file).unwrap();
        for kept_out in ["example.com", "secret", "s-1", "gemini", "model"] {
            assert!(!text.contains(kept_out), "{kept_out}: {text}");
        }
        let names: Vec<_> = std::fs::read_dir(dir.join("agy")).unwrap().flatten().collect();
        assert_eq!(names.len(), 1, "no temporary is left: {names:?}");
    }

    #[test]
    fn the_newest_word_wins_even_when_the_use_went_down() {
        let (_base, dir) = limits("agy-newest");
        let resets = (now() + TimeDelta::hours(1)).to_rfc3339();
        let with = |left: f32| {
            format!(
                r#"{{"model":{GEMINI},"quota":{{"gemini-5h":{{"remaining_fraction":{left},"reset_time":"{resets}"}}}}}}"#
            )
        };
        write(&dir, &with(0.25), now() - TimeDelta::minutes(2));
        write(&dir, &with(0.5), now());
        let got = read_quota(&dir, now());
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].agent, got[0].window), (LimitAgent::Agy, Window::FiveHour));
        assert_eq!((got[0].used_pct, got[0].source), (50.0, Source::StatusLine));
        assert_eq!(got[0].observed_at, now());
    }

    #[test]
    fn a_file_that_is_not_the_taps_own_is_not_read() {
        let (base, dir) = limits("agy-foreign");
        assert!(read_quota(&dir, now()).is_empty(), "no file");
        write(&dir, &payload(GEMINI), now());
        assert_eq!(read_quota(&dir, now()).len(), 2);
        let file = dir.join("agy/quota.json");
        let elsewhere = base.path().join("elsewhere.json");
        std::fs::rename(&file, &elsewhere).unwrap();
        symlink(&elsewhere, &file).unwrap();
        assert!(read_quota(&dir, now()).is_empty(), "a link");
        std::fs::remove_file(&file).unwrap();
        for other in [
            "{}",
            r#"{"v":2,"observed_at":1,"five_hour":null,"weekly":null}"#,
            "torn",
        ] {
            std::fs::write(&file, other).unwrap();
            assert!(read_quota(&dir, now()).is_empty(), "{other}");
        }
    }
}
