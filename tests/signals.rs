#![cfg(unix)]
//! A signal that ends the deck must still hand the terminal back, not only a normal quit.

use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BRACKETED_PASTE_ON: &[u8] = b"\x1b[?2004h";
const BRACKETED_PASTE_OFF: &[u8] = b"\x1b[?2004l";
const MOUSE_OFF: &[u8] = b"\x1b[?1000l";
const MAIN_SCREEN: &[u8] = b"\x1b[?1049l";

fn has(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Runs the deck on a pty, sends it `signal` once it is drawing and returns what it printed.
fn printed_until_killed_by(signal: &str) -> Vec<u8> {
    printed_with_env_until_killed_by(&[], signal)
}

fn printed_with_env_until_killed_by(env: &[(&str, &str)], signal: &str) -> Vec<u8> {
    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_stalldeck"));
    cmd.args(["--no-notify", "--no-bell", "--home", "/nonexistent"]);
    cmd.env("TERM", "xterm-256color");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = pty.slave.spawn_command(cmd).unwrap();
    drop(pty.slave);

    let printed = Arc::new(Mutex::new(Vec::new()));
    let mut reader = pty.master.try_clone_reader().unwrap();
    let sink = printed.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            sink.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });

    // Bracketed paste is the last mode the deck switches on.
    wait_for("the deck to start drawing", || {
        has(&printed.lock().unwrap(), BRACKETED_PASTE_ON)
    });
    let pid = child.process_id().unwrap();
    let sent = Command::new("sh")
        .args(["-c", &format!("kill -{signal} {pid}")])
        .status()
        .unwrap();
    assert!(sent.success());

    let mut exited = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !exited && Instant::now() < deadline {
        exited = child.try_wait().unwrap().is_some();
        std::thread::sleep(Duration::from_millis(20));
    }
    if !exited {
        let _ = child.kill();
    }
    assert!(exited, "the deck is still running after {signal}");
    // Whatever it wrote last may still be on its way through the pty.
    std::thread::sleep(Duration::from_millis(200));
    printed.lock().unwrap().clone()
}

fn assert_terminal_restored(signal: &str) {
    let out = printed_until_killed_by(signal);
    let text = String::from_utf8_lossy(&out);
    assert!(
        has(&out, BRACKETED_PASTE_OFF),
        "bracketed paste left on after {signal}: {text:?}"
    );
    assert!(has(&out, MOUSE_OFF), "mouse reporting left on after {signal}: {text:?}");
    assert!(
        has(&out, MAIN_SCREEN),
        "alternate screen left on after {signal}: {text:?}"
    );
}

#[test]
fn sigterm_restores_the_terminal() {
    assert_terminal_restored("TERM");
}

#[test]
fn sighup_restores_the_terminal() {
    assert_terminal_restored("HUP");
}

#[test]
fn sigint_restores_the_terminal() {
    assert_terminal_restored("INT");
}

/// With colours switched off by crossterm, a colour change would still print an empty SGR
/// (`ESC [ m`), which resets every attribute, so the reverse-video chips of the mono theme
/// would lose their reverse.
#[test]
fn no_color_keeps_reverse_video() {
    let out = printed_with_env_until_killed_by(&[("NO_COLOR", "1")], "TERM");
    let text = String::from_utf8_lossy(&out);
    assert!(has(&out, b"\x1b[7m"), "no reverse video: {text:?}");
    assert!(!has(&out, b"\x1b[m"), "an empty SGR resets the attributes: {text:?}");
    assert!(!has(&out, b"\x1b[;m"), "an empty SGR resets the attributes: {text:?}");
}

/// The terminal goes away under the deck (a closed window, `tmux kill-server`): the deck must
/// end instead of spinning, and still write the `last` layout of the panes it had.
#[test]
fn a_closed_terminal_ends_the_deck() {
    let config = std::env::temp_dir().join(format!("stalldeck-hangup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&config);
    let pty = native_pty_system()
        .openpty(PtySize {
            rows: 30,
            cols: 100,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_stalldeck"));
    cmd.args(["--no-notify", "--no-bell", "--home", "/nonexistent", "shell:/tmp"]);
    cmd.env("TERM", "xterm-256color");
    cmd.env("SHELL", "/bin/sh");
    cmd.env("XDG_CONFIG_HOME", &config);
    let mut child = pty.slave.spawn_command(cmd).unwrap();
    drop(pty.slave);
    // The reader is a second handle on the master: the terminal only hangs up once both are
    // closed, so it reads just until the deck draws, then goes.
    let started = Arc::new(Mutex::new(false));
    let mut reader = pty.master.try_clone_reader().unwrap();
    let flag = started.clone();
    let drain = std::thread::spawn(move || {
        let mut seen = Vec::new();
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            seen.extend_from_slice(&buf[..n]);
            if n == 0 || has(&seen, BRACKETED_PASTE_ON) {
                break;
            }
        }
        *flag.lock().unwrap() = true;
    });
    wait_for("the deck to start drawing", || *started.lock().unwrap());
    drain.join().unwrap();
    // Let the shell start and the deck settle into waiting for keys.
    std::thread::sleep(Duration::from_millis(300));
    drop(pty.master);

    let mut exited = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !exited && Instant::now() < deadline {
        exited = child.try_wait().unwrap().is_some();
        std::thread::sleep(Duration::from_millis(20));
    }
    if !exited {
        let _ = child.kill();
    }
    let saved = config.join("stalldeck/layouts/last.json").is_file();
    let _ = std::fs::remove_dir_all(&config);
    assert!(exited, "the deck is still running with its terminal gone");
    assert!(saved, "the last layout was not written");
}

/// A resize wakes the deck with a signal while crossterm also learns of it. If crossterm is
/// left to find the resize together with the next keys, it reports the resize and loses the
/// keys' wake-up: they stay unread until another key comes, and the loop spins meanwhile.
#[test]
fn keys_typed_after_a_resize_reach_the_pane() {
    let config = std::env::temp_dir().join(format!("stalldeck-resize-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&config);
    let size = |cols| PtySize {
        rows: 30,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    };
    let pty = native_pty_system().openpty(size(100)).unwrap();
    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_stalldeck"));
    cmd.args(["--no-notify", "--no-bell", "--home", "/nonexistent", "shell:/tmp"]);
    cmd.env("TERM", "xterm-256color");
    cmd.env("SHELL", "/bin/sh");
    cmd.env("XDG_CONFIG_HOME", &config);
    let mut child = pty.slave.spawn_command(cmd).unwrap();
    drop(pty.slave);
    let printed = Arc::new(Mutex::new(Vec::new()));
    let mut reader = pty.master.try_clone_reader().unwrap();
    let sink = printed.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            sink.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    let mut keys = pty.master.take_writer().unwrap();
    wait_for("the deck to start drawing", || {
        has(&printed.lock().unwrap(), BRACKETED_PASTE_ON)
    });
    // Let the shell start and the deck settle into waiting for keys.
    std::thread::sleep(Duration::from_millis(500));

    let mut missed = Vec::new();
    for round in 1..=3u16 {
        pty.master.resize(size(100 + round)).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        keys.write_all(format!("echo RR$((6*7)){round}\r").as_bytes()).unwrap();
        // The command line shows `RR$((6*7))`; only the shell's answer has `RR42`.
        let answer = format!("RR42{round}");
        let deadline = Instant::now() + Duration::from_millis(1500);
        while !has(&printed.lock().unwrap(), answer.as_bytes()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        if !has(&printed.lock().unwrap(), answer.as_bytes()) {
            missed.push(round);
            // Another key brings the stuck ones in; the next round starts clean.
            keys.write_all(b"\r").unwrap();
            std::thread::sleep(Duration::from_millis(300));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&config);
    assert!(missed.is_empty(), "keys stuck after the resize of rounds {missed:?}");
}
