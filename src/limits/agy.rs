//! agy's status line (spec §6.5.14): what it hands to `stalldeck __statusline --agy` about its quota,
//! and the files, one for each conversation, that carry the figures from there to the daemon. Nothing else of the payload,
//! which also names the account's address, the conversation's title and paths, leaves this module.

use super::LimitAgent;
use super::snapshot::{Reading, Source, Window};
use super::tap::{MAX_PAYLOAD, MAX_STATE, write_replacing};
use crate::platform;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

/// The directory under the limits directory that holds agy's files.
const SUBDIR: &str = "agy";
/// What the names of the two groups of models that agy counts apart start with.
const GROUPS: [&str; 2] = ["gemini", "3p"];
/// A file that no pane has written for this long is removed: longer than the longest window, so that
/// what a figure was first seen is remembered for as long as it can be told again.
const SWEEP_AFTER: Duration = Duration::from_secs(8 * 24 * 3600);
/// The state file format.
const VERSION: u32 = 1;

/// One window of the quota.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Win {
    pub used_pct: f32,
    /// Unix seconds.
    pub resets_at: Option<i64>,
}

/// The windows of one group of models. One that agy says nothing usable of is None.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Figures {
    pub five_hour: Option<Win>,
    pub weekly: Option<Win>,
}

/// What one pane knows of the quota.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Quota {
    /// Tells one conversation from another without saying which it is; None before the first one.
    pub conversation: Option<u64>,
    /// The group of the pane's model, as an index of `groups`; None when that cannot be told.
    pub in_use: Option<usize>,
    /// Gemini's models, then Claude's and GPT's.
    pub groups: [Figures; 2],
}

/// What a status line payload says of the quota; None when it says nothing of one, so that what an
/// earlier payload said stands.
///
/// agy counts two groups of models apart, and its buckets are named after them: `3p` for Claude and GPT
/// models, `gemini` for Gemini's. Both are taken, so that a change of model does not make an old figure
/// of the other group look like news, together with which of them the pane is using.
pub fn parse_quota(bytes: &[u8]) -> Option<Quota> {
    if bytes.len() > MAX_PAYLOAD {
        return None;
    }
    let payload: Value = serde_json::from_slice(bytes).ok()?;
    let buckets = payload.get("quota")?.as_object().filter(|q| !q.is_empty())?;
    let id = payload["session_id"].as_str().filter(|id| !id.is_empty());
    Some(Quota {
        conversation: id.map(hash),
        in_use: in_use(&payload["model"]),
        groups: GROUPS.map(|group| Figures {
            five_hour: window(buckets, group, "-5h"),
            weekly: window(buckets, group, "-weekly"),
        }),
    })
}

fn hash(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

/// The group of the model the payload names, by its id or, as older versions wrote it, its display name.
fn in_use(model: &Value) -> Option<usize> {
    let names = ["id", "display_name"].map(|key| model[key].as_str().unwrap_or_default());
    let names = names.join(" ").to_ascii_lowercase();
    if names.contains("claude") || names.contains("gpt") {
        Some(1)
    } else if names.contains("gemini") {
        Some(0)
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

/// The state file's content: what one conversation last said.
#[derive(Serialize, Deserialize)]
struct State {
    v: u32,
    in_use: Option<usize>,
    groups: [Seen; 2],
}

/// The figures of a group and since when the pane has been saying them.
#[derive(Clone, Copy, Serialize, Deserialize)]
struct Seen {
    observed_at: i64,
    figures: Figures,
}

/// Writes the pane's file under `<dir>/agy` in place of what was there.
///
/// A status line runs on any change of the pane, and sends the quota agy had cached: the figures are
/// news only when they differ from what this conversation said before. A conversation that is new takes
/// the time of whoever told the same figures first, and one that has no id yet is told by its figures.
pub fn write_quota(dir: &Path, quota: &Quota, now: DateTime<Utc>) -> io::Result<()> {
    let name = match quota.conversation {
        Some(conversation) => format!("c{conversation:016x}"),
        None => {
            let windows = quota.groups.iter().flat_map(|f| [f.five_hour, f.weekly]);
            let bits: Vec<_> = windows
                .map(|w| w.map(|w| (w.used_pct.to_bits(), w.resets_at)))
                .collect();
            format!("f{:016x}", hash((quota.in_use, bits)))
        }
    };
    let states = states(dir);
    let own = states.iter().find(|(of, _)| *of == name);
    let groups = [0, 1].map(|group| {
        let figures = quota.groups[group];
        let same = |(_, state): &(String, State)| {
            let seen = state.groups[group];
            (seen.figures == figures).then_some(seen.observed_at)
        };
        let since = match own {
            Some(own) => same(own),
            None => states.iter().filter_map(same).max(),
        };
        Seen {
            observed_at: since.unwrap_or(now.timestamp()),
            figures,
        }
    });
    let state = State {
        v: VERSION,
        in_use: quota.in_use,
        groups,
    };
    let body = serde_json::to_vec(&state).map_err(io::Error::other)?;
    write_replacing(&dir.join(SUBDIR), &name, &body)
}

/// The state files under `dir`, by name, read with the care the tap's files are, and the ones no pane
/// has written for long removed.
fn states(dir: &Path) -> Vec<(String, State)> {
    let sub = dir.join(SUBDIR);
    let entries = platform::is_private_dir(dir)
        .and_then(|()| platform::is_private_dir(&sub))
        .and_then(|()| fs::read_dir(&sub));
    let Ok(entries) = entries else {
        return Vec::new();
    };
    let state = |entry: fs::DirEntry| {
        let name = entry.file_name().into_string().ok()?;
        let name = name.strip_suffix(".json").filter(|n| !n.starts_with('.'))?;
        if !entry.file_type().ok()?.is_file() {
            return None;
        }
        let written = entry.metadata().ok()?.modified().ok()?;
        if SystemTime::now()
            .duration_since(written)
            .is_ok_and(|age| age > SWEEP_AFTER)
        {
            let _ = fs::remove_file(entry.path());
            return None;
        }
        let bytes = platform::read_regular_capped(&entry.path(), MAX_STATE).ok()??;
        let state: State = serde_json::from_slice(&bytes).ok()?;
        (state.v == VERSION).then(|| (name.to_string(), state))
    };
    entries.flatten().filter_map(state).collect()
}

/// The figures under `dir`, one for each window at most: of each group that a pane has in use, the one
/// that changed last, and of the two groups the more used one.
pub fn read_quota(dir: &Path, now: DateTime<Utc>) -> Vec<Reading> {
    let states = states(dir);
    let of_window = |window: Window| {
        let of_group = |group: usize| {
            if !states.iter().any(|(_, s)| s.in_use == Some(group)) {
                return None;
            }
            let readings = states.iter().filter_map(|(_, state)| {
                let seen = state.groups[group];
                let win = match window {
                    Window::FiveHour => seen.figures.five_hour,
                    _ => seen.figures.weekly,
                }?;
                let resets_at = win.resets_at.and_then(|s| DateTime::from_timestamp(s, 0));
                let at = DateTime::from_timestamp(seen.observed_at, 0)?.min(now);
                let used = f64::from(win.used_pct);
                Reading::new(LimitAgent::Agy, window, used, resets_at, Source::StatusLine, at)
            });
            readings.filter(|r| r.survives(now)).max_by(|a, b| {
                a.observed_at
                    .cmp(&b.observed_at)
                    .then(a.used_pct.total_cmp(&b.used_pct))
            })
        };
        (0..GROUPS.len())
            .filter_map(of_group)
            .max_by(|a, b| a.used_pct.total_cmp(&b.used_pct))
    };
    [Window::FiveHour, Window::Weekly]
        .into_iter()
        .filter_map(of_window)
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

    /// The figures of the group the pane is using.
    fn current(quota: Quota) -> Figures {
        quota.in_use.map(|group| quota.groups[group]).unwrap_or_default()
    }

    fn used(quota: Quota) -> (Option<f32>, Option<f32>) {
        let figures = current(quota);
        (
            figures.five_hour.map(|w| w.used_pct),
            figures.weekly.map(|w| w.used_pct),
        )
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
        assert_eq!(current(quota).five_hour.unwrap().resets_at, Some(noon.timestamp()));
    }

    fn five_hour(bucket: &str) -> Option<Win> {
        let text = format!(r#"{{"model":{GEMINI},"quota":{{"gemini-5h":{bucket}}}}}"#);
        current(parse_quota(text.as_bytes()).unwrap()).five_hour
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

    /// A payload of the pane in `session`, with what it has left of the five hours of each group.
    fn pane(session: &str, model: &str, gemini: f32, third: f32) -> String {
        let resets = (now() + TimeDelta::hours(1)).to_rfc3339();
        format!(
            r#"{{"session_id":"{session}","model":{{"id":"{model}"}},"quota":{{
              "gemini-5h":{{"remaining_fraction":{gemini},"reset_time":"{resets}"}},
              "3p-5h":{{"remaining_fraction":{third},"reset_time":"{resets}"}}}}}}"#
        )
    }

    /// The one figure of the five hours, rounded, and when it was seen.
    fn shown(dir: &Path) -> (f32, DateTime<Utc>) {
        let got = read_quota(dir, now());
        assert_eq!(got.len(), 1, "{got:?}");
        (got[0].used_pct.round(), got[0].observed_at)
    }

    #[test]
    fn an_idle_pane_that_sends_its_old_figures_again_does_not_undo_a_newer_one() {
        let (_base, dir) = limits("agy-idle");
        let idle = pane("s-1", "gemini-3-pro", 0.8, 1.0);
        let (hours, minute) = (now() - TimeDelta::hours(2), now() - TimeDelta::minutes(1));
        write(&dir, &idle, hours);
        write(&dir, &pane("s-2", "gemini-3-pro", 0.05, 1.0), minute);
        write(&dir, &idle, now());
        assert_eq!(shown(&dir), (95.0, minute));
    }

    #[test]
    fn a_conversation_begun_with_figures_already_told_does_not_date_them_anew() {
        let (_base, dir) = limits("agy-new-talk");
        let (hours, minute) = (now() - TimeDelta::hours(2), now() - TimeDelta::minutes(1));
        write(&dir, &pane("s-1", "gemini-3-pro", 0.8, 1.0), hours);
        write(&dir, &pane("s-2", "gemini-3-pro", 0.05, 1.0), minute);
        write(&dir, &pane("s-3", "gemini-3-pro", 0.8, 1.0), now());
        assert_eq!(shown(&dir), (95.0, minute));
    }

    #[test]
    fn before_their_first_conversation_panes_do_not_date_each_others_figures_anew() {
        let (_base, dir) = limits("agy-no-talk");
        let idle = pane("", "gemini-3-pro", 0.8, 1.0);
        let (hours, minute) = (now() - TimeDelta::hours(2), now() - TimeDelta::minutes(1));
        write(&dir, &idle, hours);
        write(&dir, &pane("", "gemini-3-pro", 0.05, 1.0), minute);
        write(&dir, &idle, now());
        assert_eq!(shown(&dir), (95.0, minute));
    }

    #[test]
    fn a_change_of_model_does_not_date_the_other_groups_old_figure_anew() {
        let (_base, dir) = limits("agy-switch");
        let (hours, minute) = (now() - TimeDelta::hours(2), now() - TimeDelta::minutes(1));
        write(&dir, &pane("s-1", "gemini-3-pro", 0.8, 0.9), hours);
        write(&dir, &pane("s-2", "claude-sonnet-4-6", 0.8, 0.05), minute);
        write(&dir, &pane("s-1", "claude-sonnet-4-6", 0.8, 0.9), now());
        assert_eq!(shown(&dir), (95.0, minute));
    }

    #[test]
    fn of_two_groups_in_use_the_more_used_one_is_shown() {
        let claude = pane("s-1", "claude-sonnet-4-6", 0.8, 0.0);
        let gemini = pane("s-2", "gemini-3-pro", 0.8, 0.0);
        for (tag, first, last) in [("agy-groups-a", &claude, &gemini), ("agy-groups-b", &gemini, &claude)] {
            let (_base, dir) = limits(tag);
            write(&dir, first, now() - TimeDelta::minutes(1));
            write(&dir, last, now());
            assert_eq!(shown(&dir).0, 100.0, "{tag}");
        }
        // A group no pane has in use is not counted.
        let (_base, dir) = limits("agy-groups-unused");
        write(&dir, &gemini, now());
        assert_eq!(shown(&dir).0, 20.0);
    }

    #[test]
    fn a_window_that_is_over_in_one_group_does_not_hide_a_live_one() {
        let (_base, dir) = limits("agy-over");
        let over = (now() - TimeDelta::minutes(1)).to_rfc3339();
        let claude = format!(
            r#"{{"session_id":"s-1","model":{{"id":"claude-sonnet-4-6"}},
              "quota":{{"3p-5h":{{"remaining_fraction":0,"reset_time":"{over}"}}}}}}"#
        );
        write(&dir, &claude, now() - TimeDelta::hours(1));
        write(&dir, &pane("s-2", "gemini-3-pro", 0.8, 1.0), now());
        assert_eq!(shown(&dir).0, 20.0);
    }

    #[test]
    fn a_model_of_neither_group_takes_nothing_from_the_others() {
        let (_base, dir) = limits("agy-neither");
        write(
            &dir,
            &pane("s-1", "gemini-3-pro", 0.8, 1.0),
            now() - TimeDelta::minutes(1),
        );
        write(&dir, &pane("s-2", "MODEL_PLACEHOLDER_M35", 0.8, 1.0), now());
        assert_eq!(shown(&dir).0, 20.0);
    }

    #[test]
    fn a_file_no_pane_has_written_for_eight_days_is_removed() {
        let (_base, dir) = limits("agy-swept");
        write(&dir, &payload(GEMINI), now());
        let file = only_file(&dir);
        let age = |days: u64| {
            let then = SystemTime::now() - Duration::from_secs(days * 24 * 3600);
            let open = std::fs::File::options().write(true).open(&file).unwrap();
            open.set_modified(then).unwrap();
        };
        age(7);
        assert_eq!(read_quota(&dir, now()).len(), 2);
        age(9);
        assert!(read_quota(&dir, now()).is_empty());
        assert!(!file.exists());
    }

    #[test]
    fn nothing_but_the_figures_is_stored() {
        let (_base, dir) = limits("agy-stored");
        write(&dir, &payload(GEMINI), now());
        let file = only_file(&dir);
        assert_eq!(mode_of(&file).unwrap(), 0o600);
        let text = std::fs::read_to_string(&file).unwrap();
        for kept_out in ["example.com", "secret", "s-1", "gemini", "model"] {
            assert!(!text.contains(kept_out), "{kept_out}: {text}");
        }
    }

    /// The one file of agy's, and no temporary beside it.
    fn only_file(dir: &Path) -> std::path::PathBuf {
        let files: Vec<_> = std::fs::read_dir(dir.join("agy")).unwrap().flatten().collect();
        assert_eq!(files.len(), 1, "{files:?}");
        files[0].path()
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
        let file = only_file(&dir);
        let elsewhere = base.path().join("elsewhere.json");
        std::fs::rename(&file, &elsewhere).unwrap();
        symlink(&elsewhere, &file).unwrap();
        assert!(read_quota(&dir, now()).is_empty(), "a link");
        std::fs::remove_file(&file).unwrap();
        for other in [
            "{}",
            r#"{"v":2,"in_use":0,"groups":[{"observed_at":1,"figures":{"five_hour":null,"weekly":null}},{"observed_at":1,"figures":{"five_hour":null,"weekly":null}}]}"#,
            "torn",
        ] {
            std::fs::write(&file, other).unwrap();
            assert!(read_quota(&dir, now()).is_empty(), "{other}");
        }
    }
}
