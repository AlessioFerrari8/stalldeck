#![cfg(unix)]
//! `stalldeck __statusline`, the hidden command Claude's status line runs (spec §6.5): it
//! writes a state file and says nothing, whatever it is given. The Windows twin is
//! `tests/windows.rs::the_tap_writes_where_told`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const DOCS: &str = r#"{"session_id":"abc123-def","model":{"display_name":"Opus"},
"workspace":{"current_dir":"/home/x/secret"},
"rate_limits":{"five_hour":{"used_percentage":23.5,"resets_at":1738425600},
"seven_day":{"used_percentage":41.2,"resets_at":1738857600}}}"#;

/// A fresh empty directory in the temp directory, made with `mkdir -m` so that no test names
/// a platform item.
fn scratch(name: &str, mode: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("stalldeck-statusline-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let made = Command::new("mkdir").args(["-m", mode]).arg(&dir).status().unwrap();
    assert!(made.success());
    dir
}

/// Runs the tap with `input` on stdin; `setup` adjusts the child's command (env only there).
/// A `BrokenPipe` while writing is ignored: the tap may stop reading.
fn tap(input: &[u8], setup: impl FnOnce(&mut Command)) -> (Output, Duration) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_stalldeck"));
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    setup(&mut cmd);
    let start = Instant::now();
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let data = input.to_vec();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    });
    let out = child.wait_with_output().unwrap();
    let _ = writer.join();
    (out, start.elapsed())
}

fn with_dir(input: &[u8], dir: &Path) -> (Output, Duration) {
    tap(input, |c| {
        c.arg("__statusline").arg(dir);
    })
}

fn silent(out: &Output) {
    assert!(out.status.success(), "{:?}", out.status);
    assert!(
        out.stdout.is_empty(),
        "stdout: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.stderr.is_empty(),
        "stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn files(dir: &Path) -> Vec<PathBuf> {
    match std::fs::read_dir(dir.join("claude")) {
        Ok(rd) => rd.map(|e| e.unwrap().path()).collect(),
        Err(_) => Vec::new(),
    }
}

#[test]
fn payload_becomes_a_state_file() {
    let dir = scratch("payload", "700");
    let (out, _) = with_dir(DOCS.as_bytes(), &dir);
    silent(&out);
    let file = dir.join("claude/abc123-def.json");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("\"v\":1"), "{text}");
    assert!(text.contains("23.5") && text.contains("41.2"), "{text}");
    assert!(!text.contains("secret") && !text.contains("Opus"), "{text}");
    assert_eq!(files(&dir).len(), 1);
}

#[test]
fn no_rate_limits_still_writes_the_file() {
    let dir = scratch("nolimits", "700");
    let (out, _) = with_dir(br#"{"session_id":"abc123-def","rate_limits":null}"#, &dir);
    silent(&out);
    let text = std::fs::read_to_string(dir.join("claude/abc123-def.json")).unwrap();
    assert!(
        text.contains("\"five_hour\":null") && text.contains("\"seven_day\":null"),
        "{text}"
    );
}

#[test]
fn garbage_exits_zero_and_writes_nothing() {
    let dir = scratch("garbage", "700");
    for input in [&b"not json"[..], b"", b"[1,2]", b"{\"x\":1}"] {
        let (out, _) = with_dir(input, &dir);
        silent(&out);
    }
    assert!(files(&dir).is_empty());
}

#[test]
fn a_bad_session_id_writes_nothing() {
    let dir = scratch("badid", "700");
    let (out, _) = with_dir(br#"{"session_id":"../../etc/x","rate_limits":null}"#, &dir);
    silent(&out);
    assert!(files(&dir).is_empty());
}

#[test]
fn oversized_stdin_is_tolerated() {
    let dir = scratch("big", "700");
    let mut input = br#"{"session_id":"abc123-def","pad":""#.to_vec();
    input.resize(3 << 20, b'a');
    input.extend_from_slice(b"\"}");
    let (out, took) = with_dir(&input, &dir);
    silent(&out);
    assert!(took < Duration::from_secs(5), "took {took:?}");
    assert!(files(&dir).is_empty(), "too large: nothing written");
}

#[test]
fn a_wide_limits_dir_is_not_used() {
    let dir = scratch("wide", "755");
    let (out, _) = with_dir(DOCS.as_bytes(), &dir);
    silent(&out);
    assert!(files(&dir).is_empty());
    assert!(!dir.join("claude").exists());
}

#[test]
fn without_an_argument_the_environment_decides() {
    // STALLDECK_LIMITS_DIR first.
    let dir = scratch("env", "700");
    let (out, _) = tap(DOCS.as_bytes(), |c| {
        c.arg("__statusline").env("STALLDECK_LIMITS_DIR", &dir);
    });
    silent(&out);
    assert!(dir.join("claude/abc123-def.json").exists());

    // Else `<runtime dir>/limits`, the runtime dir from XDG_RUNTIME_DIR.
    let xdg = scratch("xdg", "700");
    let (out, _) = tap(DOCS.as_bytes(), |c| {
        c.arg("__statusline")
            .env_remove("STALLDECK_LIMITS_DIR")
            .env("XDG_RUNTIME_DIR", &xdg);
    });
    silent(&out);
    let found = std::fs::read_dir(&xdg).unwrap().count() > 0;
    assert!(found, "something was written under the runtime dir");
    assert!(
        xdg.join("stalldeck/limits/claude/abc123-def.json").exists()
            || xdg.join("limits/claude/abc123-def.json").exists()
            || walk(&xdg).iter().any(|p| p.ends_with("limits/claude/abc123-def.json")),
        "{:?}",
        walk(&xdg)
    );
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut all = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            all.push(e.path());
            all.extend(walk(&e.path()));
        }
    }
    all
}
