#![cfg(unix)]
//! `stalldeck __statusline`, the hidden command Claude's status line runs (spec §6.5): it
//! writes a state file and says nothing, whatever it is given. The Windows twin is
//! `tests/windows.rs::the_tap_writes_where_told`.

mod common;

use common::TempDir;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

const DOCS: &str = r#"{"session_id":"abc123-def","model":{"display_name":"Opus"},
"workspace":{"current_dir":"/home/x/secret"},
"rate_limits":{"five_hour":{"used_percentage":23.5,"resets_at":1738425600},
"seven_day":{"used_percentage":41.2,"resets_at":1738857600}}}"#;

/// A fresh empty directory, made with `mkdir -m` so that no test names a platform item. It goes
/// with what is in it when the first value is dropped.
fn scratch(name: &str, mode: &str) -> (TempDir, PathBuf) {
    let temp = TempDir::new(&format!("statusline-{name}"));
    let dir = temp.path().join("d");
    let made = Command::new("mkdir").args(["-m", mode]).arg(&dir).status().unwrap();
    assert!(made.success());
    (temp, dir)
}

/// Runs the tap with `input` on stdin; `setup` adjusts the child's command (env only there).
/// A `BrokenPipe` while writing is ignored: the tap may stop reading. With `hold_open` stdin
/// gets no EOF until the child has exited, so a child that waits for one hangs; it is killed
/// after 10 s and the exit status then fails the test.
fn run(input: &[u8], hold_open: bool, setup: impl FnOnce(&mut Command)) -> (Output, Duration) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_stalldeck"));
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    setup(&mut cmd);
    let start = Instant::now();
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let data = input.to_vec();
    let (done, wait) = std::sync::mpsc::channel::<()>();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
        if hold_open {
            let _ = wait.recv();
        }
    });
    let deadline = start + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            break child.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let took = start.elapsed();
    let _ = done.send(());
    let _ = writer.join();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let _ = child.stdout.take().unwrap().read_to_end(&mut stdout);
    let _ = child.stderr.take().unwrap().read_to_end(&mut stderr);
    (Output { status, stdout, stderr }, took)
}

fn tap(input: &[u8], setup: impl FnOnce(&mut Command)) -> (Output, Duration) {
    run(input, false, setup)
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
fn agys_payload_becomes_its_quota_file() {
    let (_base, dir) = scratch("statusline-agy", "700");
    let input = br#"{"model":{"id":"gemini-3-pro"},"email":"who@example.com",
        "quota":{"gemini-5h":{"remaining_fraction":0.4}}}"#;
    let (out, _) = tap(input, |cmd| {
        cmd.args(["__statusline", "--agy"]).arg(&dir);
    });
    silent(&out);
    let written: Vec<_> = std::fs::read_dir(dir.join("agy")).unwrap().flatten().collect();
    assert_eq!(written.len(), 1, "{written:?}");
    let text = std::fs::read_to_string(written[0].path()).unwrap();
    assert!(text.contains("\"used_pct\":60.0"), "{text}");
    assert!(!text.contains("example"), "{text}");
    assert!(files(&dir).is_empty(), "nothing of Claude's");
}

#[test]
fn payload_becomes_a_state_file() {
    let (_dir_temp, dir) = scratch("payload", "700");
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
    let (_dir_temp, dir) = scratch("nolimits", "700");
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
    let (_dir_temp, dir) = scratch("garbage", "700");
    for input in [&b"not json"[..], b"", b"[1,2]", b"{\"x\":1}"] {
        let (out, _) = with_dir(input, &dir);
        silent(&out);
    }
    assert!(files(&dir).is_empty());
}

#[test]
fn a_bad_session_id_writes_nothing() {
    let (_dir_temp, dir) = scratch("badid", "700");
    let (out, _) = with_dir(br#"{"session_id":"../../etc/x","rate_limits":null}"#, &dir);
    silent(&out);
    assert!(files(&dir).is_empty());
}

#[test]
fn oversized_stdin_is_tolerated() {
    let (_dir_temp, dir) = scratch("big", "700");
    let mut input = br#"{"session_id":"abc123-def","pad":""#.to_vec();
    input.resize(3 << 20, b'a');
    input.extend_from_slice(b"\"}");
    // No EOF while the child runs: it must stop reading on its own, after 1 MiB.
    let (out, took) = run(&input, true, |c| {
        c.arg("__statusline").arg(&dir);
    });
    silent(&out);
    assert!(took < Duration::from_secs(5), "took {took:?}");
    assert!(files(&dir).is_empty(), "too large: nothing written");
}

#[test]
fn a_wide_limits_dir_is_not_used() {
    let (_dir_temp, dir) = scratch("wide", "755");
    let (out, _) = with_dir(DOCS.as_bytes(), &dir);
    silent(&out);
    assert!(files(&dir).is_empty());
    assert!(!dir.join("claude").exists());
}

#[test]
fn without_an_argument_the_environment_decides() {
    // STALLDECK_LIMITS_DIR first.
    let (_dir_temp, dir) = scratch("env", "700");
    let (out, _) = tap(DOCS.as_bytes(), |c| {
        c.arg("__statusline").env("STALLDECK_LIMITS_DIR", &dir);
    });
    silent(&out);
    assert!(dir.join("claude/abc123-def.json").exists());

    // Else `<runtime dir>/limits`, the runtime dir from XDG_RUNTIME_DIR.
    let (_xdg_temp, xdg) = scratch("xdg", "700");
    let (out, _) = tap(DOCS.as_bytes(), |c| {
        c.arg("__statusline")
            .env_remove("STALLDECK_LIMITS_DIR")
            .env("XDG_RUNTIME_DIR", &xdg);
    });
    silent(&out);
    let want = xdg.join("stalldeck/limits/claude/abc123-def.json");
    assert!(want.exists(), "{:?}", walk(&xdg));
}

#[test]
fn an_empty_environment_variable_falls_back_to_the_runtime_dir() {
    let (_xdg_temp, xdg) = scratch("empty", "700");
    let (out, _) = tap(DOCS.as_bytes(), |c| {
        c.arg("__statusline")
            .env("STALLDECK_LIMITS_DIR", "")
            .env("XDG_RUNTIME_DIR", &xdg);
    });
    silent(&out);
    assert!(xdg.join("stalldeck/limits/claude/abc123-def.json").exists());
}

#[test]
fn the_argument_beats_the_environment() {
    let (_arg_temp, arg) = scratch("arg", "700");
    let (_env_temp, env) = scratch("argenv", "700");
    let (out, _) = tap(DOCS.as_bytes(), |c| {
        c.arg("__statusline").arg(&arg).env("STALLDECK_LIMITS_DIR", &env);
    });
    silent(&out);
    assert!(arg.join("claude/abc123-def.json").exists());
    assert!(files(&env).is_empty());
}

/// The hook that makes `run_statusline` panic exists in debug builds only.
#[cfg(debug_assertions)]
#[test]
fn a_panic_is_silent_and_exits_zero() {
    let (_dir_temp, dir) = scratch("panic", "700");
    let (out, _) = tap(DOCS.as_bytes(), |c| {
        c.arg("__statusline").arg(&dir).env("STALLDECK_TEST_PANIC", "1");
    });
    silent(&out);
    assert!(files(&dir).is_empty(), "it panicked before writing");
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
