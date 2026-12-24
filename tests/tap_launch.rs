#![cfg(unix)]
//! The deck launches Claude with the limits tap (spec §6.5.5): the real binary on a pty, a
//! fake `claude` first on the `PATH` of that child only, which writes down its arguments and
//! exits. No Windows twin: the tap is off there until Task 2W.7, whose own test covers it. The
//! panes of a layout are started the same way, since only here can their arguments be seen.

mod common;

use common::{OnTerminal, Scene, wait_for, write_program};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

const DOCS: &str = r#"{"session_id":"abc123-def","model":{"display_name":"Opus"},
"workspace":{"current_dir":"/home/x/secret"},
"rate_limits":{"five_hour":{"used_percentage":23.5,"resets_at":1738425600},
"seven_day":{"used_percentage":41.2,"resets_at":1738857600}}}"#;

/// A scene with a fake `claude`, which writes its arguments to the file `args`.
fn scene(tag: &str) -> Scene {
    let scene = Scene::new(tag);
    for dir in ["bin", "work"] {
        std::fs::create_dir(scene.path(dir)).unwrap();
    }
    let body = format!(
        "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{0}.part'\nmv '{0}.part' '{0}'\n",
        scene.path("args").display()
    );
    write_program(&scene.path("bin/claude"), &body);
    scene
}

/// Starts the deck with `args`, and `home` as `--home`. It starts the daemon, which launches Claude.
fn start(scene: &Scene, home: &Path, args: &[&str]) -> OnTerminal {
    let mut cmd = scene.deck_at_home(home, args);
    cmd.cwd(scene.path("work"));
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::iter::once(scene.path("bin")).chain(std::env::split_paths(&path));
    cmd.env("PATH", std::env::join_paths(path).unwrap());
    scene.on_a_terminal(cmd)
}

/// Starts the deck with one Claude pane, `home` as `--home`, and waits for the fake's
/// arguments.
fn launch(scene: &Scene, home: &Path) -> (OnTerminal, Vec<String>) {
    let deck = start(scene, home, &["claude"]);
    let args_file = scene.path("args");
    wait_for("the fake claude to start", || args_file.exists());
    let args = std::fs::read_to_string(&args_file).unwrap();
    (deck, args.lines().map(String::from).collect())
}

#[test]
fn claude_gets_the_tap_and_the_tap_writes_the_state_file() {
    let scene = scene("tap-launch");
    let (deck, args) = launch(&scene, Path::new("/nonexistent"));
    drop(deck);
    let limits = scene.path("run/stalldeck/limits");
    let settings = limits.join("claude-settings.json");
    assert_eq!(args, ["--settings".to_string(), settings.display().to_string()]);

    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    let command = json["statusLine"]["command"].as_str().unwrap().to_string();
    assert!(command.contains("__statusline"), "{command}");

    let mut tap = Command::new("sh")
        .args(["-c", &command])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    tap.stdin.take().unwrap().write_all(DOCS.as_bytes()).unwrap();
    assert!(tap.wait().unwrap().success());
    let state = limits.join("claude/abc123-def.json");
    let text = std::fs::read_to_string(&state).unwrap();
    assert!(text.contains("\"used_pct\":23.5"), "{text}");
    assert!(!text.contains("secret"), "{text}");
}

#[test]
fn agy_gets_the_tap_and_the_tap_writes_its_quota() {
    let scene = scene("tap-launch-agy");
    let fake = std::fs::read_to_string(scene.path("bin/claude")).unwrap();
    write_program(&scene.path("bin/agy"), fake.trim_start_matches("#!/bin/sh\n"));
    let deck = start(&scene, Path::new("/nonexistent"), &["agy"]);
    let args_file = scene.path("args");
    wait_for("the fake agy to start", || args_file.exists());
    let args = std::fs::read_to_string(&args_file).unwrap();
    drop(deck);
    let limits = scene.path("run/stalldeck/limits");
    let settings = limits.join("agy-settings.json");
    assert_eq!(args, format!("--settings\n{}\n", settings.display()));

    let json: serde_json::Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    let command = json["statusLine"]["command"].as_str().unwrap().to_string();
    let mut tap = Command::new("sh")
        .args(["-c", &command])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let payload = br#"{"model":{"id":"claude-sonnet-4-6"},"quota":{"3p-weekly":{"remaining_fraction":0.9}}}"#;
    tap.stdin.take().unwrap().write_all(payload).unwrap();
    assert!(tap.wait().unwrap().success());
    let written: Vec<_> = std::fs::read_dir(limits.join("agy")).unwrap().flatten().collect();
    assert_eq!(written.len(), 1, "{written:?}");
    let text = std::fs::read_to_string(written[0].path()).unwrap();
    assert!(text.contains("\"weekly\":{\"used_pct\""), "{text}");
}

#[test]
fn a_user_status_line_is_left_alone() {
    let scene = scene("tap-launch-user");
    let home = scene.path("home");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(
        home.join(".claude/settings.json"),
        r#"{"statusLine":{"type":"command","command":"my-line"}}"#,
    )
    .unwrap();
    let (deck, args) = launch(&scene, &home);
    // The footer says why, as an alert.
    wait_for("the alert", || deck.shows("tap skipped"));
    drop(deck);
    assert!(args.is_empty(), "{args:?}");
    assert!(!scene.path("run/stalldeck/limits/claude-settings.json").exists());
}

/// The daemon raises it before anybody can see it. Who started the daemon is told, as v2 did; for who comes
/// later it is in the log.
#[test]
fn a_note_of_the_daemons_start_is_news_to_who_started_it() {
    let scene = scene("tap-launch-note");
    let mut cmd = scene.deck(&["shell"]);
    cmd.env("STALLDECK_CLAUDE_TAP", "sometimes");
    let first = OnTerminal::start(cmd);
    wait_for("the note", || first.shows("limits:"));
    let second = OnTerminal::start(scene.deck(&[]));
    wait_for("the last row", || second.shows("Alt+Q"));
    assert!(!second.shows("limits:") && !second.on_screen("1 alert"));
}

#[test]
fn a_layout_resumes_one_session_in_one_pane() {
    let scene = scene("tap-launch-layout");
    // One that stays, as Claude does, and writes to a file of its own.
    let seen = scene.path("seen");
    std::fs::create_dir(&seen).unwrap();
    let body = format!(
        "echo \"$3 $4\" > '{0}/.'$$\nmv '{0}/.'$$ '{0}/'$$\nread line\n",
        seen.display()
    );
    write_program(&scene.path("bin/claude"), &body);
    let layouts = scene.path("config/stalldeck/layouts");
    std::fs::create_dir_all(&layouts).unwrap();
    let pane = serde_json::json!({ "kind": "claude", "cwd": scene.path("work"), "name": null, "session": "abc" });
    let layout = serde_json::json!({ "version": 1, "panes": [pane, pane], "focus": 0, "grid": false, "sidebar": true });
    std::fs::write(layouts.join("work.json"), layout.to_string()).unwrap();

    let deck = start(&scene, Path::new("/nonexistent"), &["--layout", "work", "--resume"]);
    // What each one got after `--settings <file>`.
    let mut args = Vec::new();
    wait_for("both panes to start", || {
        let files = std::fs::read_dir(&seen).unwrap().map(|f| f.unwrap());
        args = files
            .filter(|f| !f.file_name().to_string_lossy().starts_with('.'))
            .map(|f| std::fs::read_to_string(f.path()).unwrap().trim().to_string())
            .collect();
        args.len() == 2
    });
    args.sort();
    assert_eq!(args, ["", "--resume abc"]);
    wait_for("the alert", || deck.shows("started fresh"));
    drop(deck);
}
