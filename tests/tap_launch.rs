#![cfg(unix)]
//! The deck launches Claude with the limits tap (spec §6.5.5): the real binary on a pty, a
//! fake `claude` first on the `PATH` of that child only, which writes down its arguments and
//! exits. No Windows twin: the tap is off there until Task 2W.7, whose own test covers it. The
//! panes of a layout are started the same way, since only here can their arguments be seen.

mod common;

use common::TempDir;
use portable_pty::{Child, CommandBuilder, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DOCS: &str = r#"{"session_id":"abc123-def","model":{"display_name":"Opus"},
"workspace":{"current_dir":"/home/x/secret"},
"rate_limits":{"five_hour":{"used_percentage":23.5,"resets_at":1738425600},
"seven_day":{"used_percentage":41.2,"resets_at":1738857600}}}"#;

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `mkdir -m 0700`, so that no test names a platform item.
fn private_dir(path: &Path) {
    let made = Command::new("mkdir").args(["-m", "0700"]).arg(path).status().unwrap();
    assert!(made.success());
}

/// The deck, killed and waited for when dropped.
struct Deck(Box<dyn Child + Send + Sync>);

impl Drop for Deck {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// What one run needs: a fake `claude`, a runtime directory, a working directory and the
/// file the fake writes its arguments to.
struct Scene {
    base: TempDir,
}

impl Scene {
    fn new(tag: &str) -> Scene {
        let base = TempDir::new(tag);
        for dir in ["bin", "run", "work", "config", "state"] {
            private_dir(&base.path().join(dir));
        }
        let args_file = base.path().join("args");
        let fake = base.path().join("bin/claude");
        let body = format!(
            "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done > '{0}.part'\nmv '{0}.part' '{0}'\n",
            args_file.display()
        );
        std::fs::write(&fake, body).unwrap();
        let made = Command::new("chmod").arg("755").arg(&fake).status().unwrap();
        assert!(made.success());
        Scene { base }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.base.path().join(name)
    }

    /// Starts the deck with `args`, and `home` as `--home`.
    fn start(&self, home: &Path, args: &[&str]) -> (Deck, Screen) {
        let pty = native_pty_system()
            .openpty(PtySize {
                rows: 30,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_stalldeck"));
        cmd.args(["--no-notify", "--no-bell", "--home"]);
        cmd.arg(home);
        cmd.args(args);
        cmd.cwd(self.path("work"));
        cmd.env("TERM", "xterm-256color");
        let path = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(std::iter::once(self.path("bin")).chain(std::env::split_paths(&path))).unwrap();
        cmd.env("PATH", path);
        cmd.env("XDG_RUNTIME_DIR", self.path("run"));
        cmd.env("XDG_CONFIG_HOME", self.path("config"));
        cmd.env("XDG_STATE_HOME", self.path("state"));
        for var in [
            "STALLDECK_CLAUDE_TAP",
            "STALLDECK_LIMITS_DIR",
            "STALLDECK_SOCKET",
            "CLAUDE_CONFIG_DIR",
        ] {
            cmd.env_remove(var);
        }
        let child = pty.slave.spawn_command(cmd).unwrap();
        drop(pty.slave);
        let deck = Deck(child);
        // Drain the screen, or the deck stalls on a full pty.
        let mut reader = pty.master.try_clone_reader().unwrap();
        let screen = Screen::default();
        let sink = screen.clone();
        std::thread::spawn(move || {
            let _master = pty.master;
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                sink.0.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        (deck, screen)
    }

    /// Starts the deck with one Claude pane, `home` as `--home`, and waits for the fake's
    /// arguments. The screen so far comes back too.
    fn launch(&self, home: &Path) -> (Deck, Vec<String>, Screen) {
        let (deck, screen) = self.start(home, &["claude"]);
        let args_file = self.path("args");
        wait_for("the fake claude to start", || args_file.exists());
        let args = std::fs::read_to_string(&args_file).unwrap();
        (deck, args.lines().map(String::from).collect(), screen)
    }
}

/// What the deck printed.
#[derive(Clone, Default)]
struct Screen(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl Screen {
    fn shows(&self, text: &str) -> bool {
        let printed = self.0.lock().unwrap();
        printed.windows(text.len()).any(|w| w == text.as_bytes())
    }
}

#[test]
fn claude_gets_the_tap_and_the_tap_writes_the_state_file() {
    let scene = Scene::new("tap-launch");
    let (deck, args, _) = scene.launch(Path::new("/nonexistent"));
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
fn a_user_status_line_is_left_alone() {
    let scene = Scene::new("tap-launch-user");
    let home = scene.path("home");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(
        home.join(".claude/settings.json"),
        r#"{"statusLine":{"type":"command","command":"my-line"}}"#,
    )
    .unwrap();
    let (deck, args, screen) = scene.launch(&home);
    // The footer says why, as an alert.
    wait_for("the alert", || screen.shows("tap skipped"));
    drop(deck);
    assert!(args.is_empty(), "{args:?}");
    assert!(!scene.path("run/stalldeck/limits/claude-settings.json").exists());
}

#[test]
fn a_layout_resumes_one_session_in_one_pane() {
    let scene = Scene::new("tap-launch-layout");
    // One that stays, as Claude does, and writes to a file of its own.
    let seen = scene.path("seen");
    private_dir(&seen);
    let body = format!(
        "#!/bin/sh\necho \"$3 $4\" > '{0}/.'$$\nmv '{0}/.'$$ '{0}/'$$\nread line\n",
        seen.display()
    );
    std::fs::write(scene.path("bin/claude"), body).unwrap();
    let layouts = scene.path("config/stalldeck/layouts");
    std::fs::create_dir_all(&layouts).unwrap();
    let pane = serde_json::json!({ "kind": "claude", "cwd": scene.path("work"), "name": null, "session": "abc" });
    let layout = serde_json::json!({ "version": 1, "panes": [pane, pane], "focus": 0, "grid": false, "sidebar": true });
    std::fs::write(layouts.join("work.json"), layout.to_string()).unwrap();

    let (deck, screen) = scene.start(Path::new("/nonexistent"), &["--layout", "work", "--resume"]);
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
    wait_for("the alert", || screen.shows("started fresh"));
    drop(deck);
}
