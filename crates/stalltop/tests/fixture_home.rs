//! End-to-end: the fixture home (tests/fixtures/home) read through the real providers,
//! with the process table faked by tests/fixtures/procs.json.

use chrono::{DateTime, Utc};
use stalltop::model::{Agent, Snapshot, Status};
use stalltop::procfs::FakeProcs;
use stalltop::providers::{Roots, collect, default_providers};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const NOW: &str = "2026-09-26T12:00:00Z";

fn utc(s: &str) -> DateTime<Utc> {
    s.parse().unwrap()
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Copies the fixture home and pins every mtime, because "today" and Gemini
/// liveness are computed from mtimes.
fn home() -> tempfile::TempDir {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap().flatten() {
            let dest = to.join(e.file_name());
            if e.path().is_dir() {
                copy(&e.path(), &dest);
            } else {
                std::fs::copy(e.path(), &dest).unwrap();
                let at = if dest.extension().is_some_and(|x| x == "json") && dest.to_string_lossy().contains("chats") {
                    utc("2026-09-26T11:50:00Z")
                } else {
                    utc("2026-09-26T11:59:58Z")
                };
                let f = std::fs::File::options().write(true).open(&dest).unwrap();
                f.set_modified(SystemTime::from(at)).unwrap();
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    copy(&fixtures().join("home"), dir.path());
    dir
}

fn snapshot(home: &Path) -> Snapshot {
    let procs = FakeProcs::load(&fixtures().join("procs.json")).unwrap();
    let mut providers = default_providers(&Roots::resolve(Some(home)));
    collect(&mut providers, &procs, utc(NOW))
}

#[test]
fn every_state_is_detected() {
    let h = home();
    let snap = snapshot(h.path());
    let rows: Vec<(&str, &str, &str)> = snap
        .sessions
        .iter()
        .map(|s| (s.agent.label(), s.project.as_str(), s.status.label()))
        .collect();
    assert_eq!(
        rows,
        [
            ("claude", "pokemon", "needs you"),
            ("codex", "museum", "limited"),
            ("claude", "vinylbot", "limited"),
            ("claude", "crm", "working"),
            ("gemini", "synth", "working"),
            ("gemini", "oscilla", "idle"),
            ("claude", "gone", "ended"),
            ("claude", "reused", "ended"),
        ]
    );

    let pokemon = &snap.sessions[0];
    assert_eq!(
        pokemon.status,
        Status::NeedsYou {
            what: "permission: Bash(npm run build)".into(),
            since: utc("2026-09-26T11:57:46Z")
        }
    );
    assert_eq!(pokemon.title.as_deref(), Some("Mobile redesign"));

    let vinyl = &snap.sessions[2];
    // 3pm Europe/Rome in September is 13:00 UTC.
    assert_eq!(
        vinyl.status,
        Status::RateLimited {
            kind: "session".into(),
            reset_at: Some(utc("2026-09-26T13:00:00Z"))
        }
    );
    assert!(
        vinyl
            .files_touched
            .contains(Path::new("/demo/vinylbot/src/commands/leaderboard.ts"))
    );
}

#[test]
fn tokens_are_deduplicated_and_partial_lines_wait() {
    let h = home();
    let snap = snapshot(h.path());
    let crm = snap.sessions.iter().find(|s| s.project == "crm").unwrap();
    // msg_c1 is written twice and billed once; the unterminated last line is not read yet.
    assert_eq!(crm.tokens.input, 15);
    assert_eq!(crm.tokens.output, 1200);
    assert_eq!(crm.tokens.cache_write_1h, 21_500);
    assert_eq!(crm.tokens.cache_read, 320_000);
    assert_eq!(crm.last_tool.as_deref(), Some("Bash ./mvnw test -q"));
    assert_eq!(crm.status, Status::Working { quiet_secs: 10 });
    let claude = snap.providers.iter().find(|p| p.name == "claude").unwrap();
    assert_eq!(claude.skipped_lines, 1);
}

#[test]
fn gemini_child_processes_and_lookalikes_are_ignored() {
    let h = home();
    let snap = snapshot(h.path());
    let gemini: Vec<_> = snap.sessions.iter().filter(|s| s.agent == Agent::Gemini).collect();
    // One row per project: the helper child 2002 and `grep gemini` are not sessions.
    let pids: Vec<Option<u32>> = gemini.iter().map(|s| s.pid).collect();
    assert_eq!(pids, [Some(2003), Some(2001)]);
    let oscilla = gemini[1];
    assert_eq!(oscilla.tokens.input, 30_000);
    assert_eq!(oscilla.tokens.cache_read, 60_000);
    assert_eq!(oscilla.tokens.output, 6_000);
}

#[test]
fn gemini_060_chat_is_found_through_projects_json() {
    let h = home();
    let snap = snapshot(h.path());
    let synth = snap.sessions.iter().find(|s| s.project == "synth").unwrap();
    assert_eq!(synth.id, "7c9e1a2b-4d5f-4a6b-9c8d-0e1f2a3b4c5d");
    assert_eq!(synth.started_at, utc("2026-09-26T11:52:00Z"));
    assert_eq!(synth.model.as_deref(), Some("gemini-2.5-flash"));
    // s-m1 is written three times (without tokens, with tokens, with a tool call): billed once.
    assert_eq!(synth.tokens.input, 10_000);
    assert_eq!(synth.tokens.cache_read, 30_000);
    assert_eq!(synth.tokens.output, 2_000);
    assert_eq!(synth.tool_counts["replace"], 1);
    assert_eq!(synth.last_tool.as_deref(), Some("replace voice.rs"));
    assert!(synth.files_touched.contains(Path::new("/demo/synth/src/voice.rs")));
    // Written 2 s ago.
    assert_eq!(synth.status, Status::Working { quiet_secs: 0 });
}

#[test]
fn gemini_060_chat_grows_incrementally() {
    use std::io::Write;
    let h = home();
    let procs = FakeProcs::load(&fixtures().join("procs.json")).unwrap();
    let mut providers = default_providers(&Roots::resolve(Some(h.path())));
    collect(&mut providers, &procs, utc(NOW));
    let chat = h
        .path()
        .join(".gemini/tmp/synth/chats/session-2026-09-26T11-52-7c9e1a2b.jsonl");
    let mut f = std::fs::OpenOptions::new().append(true).open(chat).unwrap();
    writeln!(f, r#"{{"id":"s-m2","timestamp":"2026-09-26T12:00:03.000Z","type":"gemini","content":"Added the filter.","thoughts":[],"tokens":{{"input":50000,"output":100,"cached":45000,"thoughts":0,"tool":0,"total":50100}},"model":"gemini-2.5-flash"}}"#).unwrap();
    let snap = collect(&mut providers, &procs, utc("2026-09-26T12:00:05Z"));
    let synth = snap.sessions.iter().find(|s| s.project == "synth").unwrap();
    assert_eq!(synth.tokens.input, 15_000);
    assert_eq!(synth.tokens.output, 2_100);
    assert_eq!(synth.recent_events.last().unwrap().text, "Added the filter.");
}

#[test]
fn codex_rollout_is_read_and_its_limit_detected() {
    let h = home();
    let snap = snapshot(h.path());
    let codex: Vec<_> = snap.sessions.iter().filter(|s| s.agent == Agent::Codex).collect();
    // The native child of the npm wrapper and `codex login` are not sessions.
    assert_eq!(codex.len(), 1);
    let museum = codex[0];
    assert_eq!(museum.pid, Some(4001));
    assert_eq!(museum.id, "0199a1b2-0000-7000-8000-00000000c0de");
    assert_eq!(museum.started_at, utc("2026-09-26T11:30:00Z"));
    assert_eq!(museum.model.as_deref(), Some("gpt-5.4"));
    // The same usage as token_count and token_usage_record: billed once.
    assert_eq!(museum.tokens.input, 20_000);
    assert_eq!(museum.tokens.cache_read, 60_000);
    assert_eq!(museum.tokens.output, 3_000);
    assert!((museum.cost_usd.unwrap() - 0.11).abs() < 1e-9);
    assert_eq!(museum.last_tool.as_deref(), Some("apply_patch legend.ts"));
    assert!(
        museum
            .files_touched
            .contains(Path::new("/demo/museum/src/app/map/legend.ts"))
    );
    assert_eq!(
        museum.status,
        Status::RateLimited {
            kind: "5-hour".into(),
            reset_at: Some(utc("2026-09-26T16:00:00Z"))
        }
    );
}

#[test]
fn today_includes_ended_sessions() {
    let h = home();
    let snap = snapshot(h.path());
    // old-9999 has no session file but was active today (haiku, 1000 in + 1000 out).
    let listed: u64 = snap.sessions.iter().map(|s| s.tokens.total()).sum();
    assert_eq!(snap.today.tokens.total(), listed + 2_000);
    assert_eq!(snap.today.unpriced_messages, 0);
}

#[test]
fn missing_agent_directories_are_reported_not_fatal() {
    let empty = tempfile::tempdir().unwrap();
    let snap = snapshot(empty.path());
    // Gemini processes exist in the fake table, but without ~/.gemini nothing is listed.
    assert!(snap.sessions.is_empty());
    assert!(snap.providers.iter().all(|p| !p.found));
}

#[test]
fn live_transitions_raise_alerts_once() {
    use stalltop::alerts::{Alert, Alerter};
    use std::io::Write;
    let h = home();
    let procs = FakeProcs::load(&fixtures().join("procs.json")).unwrap();
    let mut providers = default_providers(&Roots::resolve(Some(h.path())));
    let mut alerter = Alerter::default();

    let snap = collect(&mut providers, &procs, utc(NOW));
    assert!(
        alerter.update(&snap.sessions, utc(NOW)).is_empty(),
        "already-stuck sessions must not alert at start-up"
    );

    // crm asks for a permission and hits a limit in the same second.
    let session_file = h.path().join(".claude/sessions/1001.json");
    let json = std::fs::read_to_string(&session_file).unwrap().replace(
        r#""status":"busy""#,
        r#""status":"waiting","waitingFor":"permission: Bash(rm -rf target)""#,
    );
    std::fs::write(&session_file, json).unwrap();
    let t2 = utc("2026-09-26T12:00:05Z");
    let snap = collect(&mut providers, &procs, t2);
    assert_eq!(
        alerter.update(&snap.sessions, t2),
        vec![Alert::NeedsYou {
            session: "claude:crm-0001".into(),
            project: "crm".into(),
            what: "permission: Bash(rm -rf target)".into()
        }]
    );

    // vinylbot's limit resets at 13:00 UTC.
    let t3 = utc("2026-09-26T13:00:01Z");
    let snap = collect(&mut providers, &procs, t3);
    assert!(alerter.update(&snap.sessions, t3).contains(&Alert::CanResume {
        session: "claude:vinylbot-0003".into(),
        project: "vinylbot".into()
    }));

    // A new reply in vinylbot's transcript clears the limit.
    let transcript = h.path().join(".claude/projects/-demo-vinylbot/vinylbot-0003.jsonl");
    let mut f = std::fs::OpenOptions::new().append(true).open(transcript).unwrap();
    writeln!(f, r#"{{"type":"assistant","timestamp":"2026-09-26T13:01:00Z","requestId":"req_v3","message":{{"id":"msg_v3","model":"claude-opus-5-5","usage":{{"input_tokens":1,"output_tokens":1}},"content":[{{"type":"text","text":"Resuming."}}]}}}}"#).unwrap();
    let t4 = utc("2026-09-26T13:01:01Z");
    let snap = collect(&mut providers, &procs, t4);
    let vinyl = snap.sessions.iter().find(|s| s.project == "vinylbot").unwrap();
    assert_eq!(vinyl.status, Status::Idle);
}

#[test]
fn subagent_usage_counts_for_the_parent_session() {
    let h = home();
    let snap = snapshot(h.path());
    let pokemon = snap.sessions.iter().find(|s| s.project == "pokemon").unwrap();
    // main: 5 in / 300 out; subagent: 100 in / 200 out.
    assert_eq!(pokemon.tokens.input, 105);
    assert_eq!(pokemon.tokens.output, 500);
    assert_eq!(pokemon.last_activity, utc("2026-09-26T11:58:30Z"));
    // What the subagent did is not the parent's last tool.
    assert_eq!(pokemon.last_tool.as_deref(), Some("Bash npm run build"));
}

#[test]
fn busy_session_running_a_subagent_is_not_quiet() {
    use std::io::Write;
    let h = home();
    let procs = FakeProcs::load(&fixtures().join("procs.json")).unwrap();
    let mut providers = default_providers(&Roots::resolve(Some(h.path())));
    let later = utc("2026-09-26T12:10:00Z");
    let crm = |snap: &Snapshot| {
        snap.sessions
            .iter()
            .find(|s| s.project == "crm")
            .unwrap()
            .status
            .clone()
    };
    assert!(crm(&collect(&mut providers, &procs, later)).is_quiet());

    let dir = h.path().join(".claude/projects/-demo-crm/crm-0001/subagents");
    std::fs::create_dir_all(&dir).unwrap();
    let mut f = std::fs::File::create(dir.join("agent-b0002.jsonl")).unwrap();
    writeln!(f, r#"{{"isSidechain":true,"type":"assistant","timestamp":"2026-09-26T12:09:50Z","requestId":"req_s2","message":{{"id":"msg_s2","model":"claude-haiku-4-5","usage":{{"input_tokens":1,"output_tokens":1}},"content":[{{"type":"text","text":"Searching."}}]}}}}"#).unwrap();
    assert_eq!(
        crm(&collect(&mut providers, &procs, later)),
        Status::Working { quiet_secs: 10 }
    );
}

#[test]
fn workflow_subagents_count_for_the_parent_session() {
    use std::io::Write;
    let h = home();
    let procs = FakeProcs::load(&fixtures().join("procs.json")).unwrap();
    let mut providers = default_providers(&Roots::resolve(Some(h.path())));
    let later = utc("2026-09-26T12:10:00Z");
    let before = collect(&mut providers, &procs, later);
    let crm = |snap: &Snapshot| snap.sessions.iter().find(|s| s.project == "crm").unwrap().clone();
    assert!(crm(&before).status.is_quiet());

    let dir = h
        .path()
        .join(".claude/projects/-demo-crm/crm-0001/subagents/workflows/wf_1");
    std::fs::create_dir_all(&dir).unwrap();
    let mut f = std::fs::File::create(dir.join("agent-c0003.jsonl")).unwrap();
    writeln!(f, r#"{{"isSidechain":true,"type":"assistant","timestamp":"2026-09-26T12:09:50Z","requestId":"req_w1","message":{{"id":"msg_w1","model":"claude-haiku-4-5","usage":{{"input_tokens":7,"output_tokens":1}},"content":[{{"type":"text","text":"Auditing."}}]}}}}"#).unwrap();
    let after = collect(&mut providers, &procs, later);
    assert_eq!(crm(&after).status, Status::Working { quiet_secs: 10 });
    assert_eq!(crm(&after).tokens.input, crm(&before).tokens.input + 7);
}

#[test]
fn leftover_session_files_stay_hidden_after_expiry() {
    let h = home();
    let procs = FakeProcs::load(&fixtures().join("procs.json")).unwrap();
    let mut providers = default_providers(&Roots::resolve(Some(h.path())));
    let ended = |at: &str, providers: &mut Vec<Box<dyn stalltop::providers::Provider>>| -> Vec<String> {
        collect(providers, &procs, utc(at))
            .sessions
            .iter()
            .filter(|s| matches!(s.status, Status::Dead { .. }))
            .map(|s| s.project.clone())
            .collect()
    };
    assert_eq!(ended(NOW, &mut providers), ["gone", "reused"]);
    // "gone" and "reused" have no live process but their session files stay on disk.
    assert!(ended("2026-09-26T12:05:01Z", &mut providers).is_empty());
    assert!(ended("2026-09-26T12:05:02Z", &mut providers).is_empty());
    assert!(ended("2026-09-26T12:30:00Z", &mut providers).is_empty());
}
