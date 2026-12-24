//! Which environment the programs in the panes get, from a daemon and a client that each have one of
//! their own: the variables on the list are the client's, all the others the daemon's (spec §4.3).
//! The programs are only looked for in folders of the tests, so no real agent can be found.
#![cfg(unix)]

mod common;

use common::{Client, Daemon, Scene, shell, wait_for, write_program};
use stalldeck::proto::{ClientMsg, DaemonMsg, PaneId, ReplyBody, Request, WireKind};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// A daemon with `vars` in its environment, and no folder with programs on its `PATH` unless they name one.
/// It also has a variable whose name is not UTF-8, which is legal and which no client can send.
fn daemon_with<'a>(scene: &'a Scene, vars: &[(&str, &str)]) -> Daemon<'a> {
    let mut cmd = scene.daemon(&[]);
    cmd.env("PATH", scene.path("no-programs"))
        .env(OsStr::from_bytes(b"CAF\xe9"), "au lait")
        .env_remove("STALLDECK_CLAUDE_TAP")
        .envs(vars.iter().copied());
    scene.start_as(cmd)
}

fn request(kind: WireKind, args: &[&str], env: &[(&str, &str)]) -> Request {
    Request::NewPane {
        kind,
        cwd: std::env::temp_dir().to_str().unwrap().into(),
        name: None,
        args: args.iter().map(|a| a.to_string()).collect(),
        env: env.iter().map(|&(name, value)| (name.into(), value.into())).collect(),
        size: (24, 80),
    }
}

fn open(client: &mut Client, req: Request) -> PaneId {
    match client.ask(req) {
        Ok(ReplyBody::Pane(pane)) => pane,
        other => panic!("no pane: {other:?}"),
    }
}

/// Opens a shell for a client that sends `env` and waits until its first row is `row`, which is what
/// it finds in `VIRTUAL_ENV`, `LC_TEST` and `STALLDECK_TEST`.
fn assert_vars(client: &mut Client, env: &[(&str, &str)], row: &str) {
    let echo = r#"echo "${VIRTUAL_ENV-none} ${LC_TEST-none} ${STALLDECK_TEST-none}""#;
    let pane = open(client, request(WireKind::Shell, &["-c", echo], env));
    client.show(pane);
    client.picture_until(pane, row, |rows| rows[0] == row);
}

#[test]
fn a_listed_variable_the_client_lacks_is_unset() {
    let scene = Scene::new("e-unset");
    let own = [
        ("VIRTUAL_ENV", "/daemon/.venv"),
        ("LC_TEST", "daemon"),
        ("STALLDECK_TEST", "daemon"),
    ];
    let _daemon = daemon_with(&scene, &own);
    let mut client = scene.attach();
    assert_vars(&mut client, &[("PATH", "/client/bin")], "none none daemon");
    assert_vars(&mut client, &[("LC_TEST", "client")], "none client daemon");
    // What is not on the list says nothing of the variables that are, but a client that sends it does
    // send its variables.
    assert_vars(&mut client, &[("STALLDECK_TEST", "client")], "none none daemon");
    // One that sends nothing has not said that it has none.
    assert_vars(&mut client, &[], "/daemon/.venv daemon daemon");
}

#[test]
fn a_pane_is_not_the_terminal_the_daemon_was_started_in() {
    let scene = Scene::new("e-terminal");
    let own = [
        ("TMUX", "/tmp/tmux-1000/default,1,0"),
        ("TMUX_PANE", "%2"),
        ("STY", "1.screen"),
        ("TERM_PROGRAM", "tmux"),
        ("VTE_VERSION", "8003"),
    ];
    let _daemon = daemon_with(&scene, &own);
    let mut client = scene.attach();
    let echo = r#"echo "${TMUX-none} ${TMUX_PANE-none} ${STY-none} ${TERM_PROGRAM-none} ${VTE_VERSION-none}""#;
    let pane = open(&mut client, request(WireKind::Shell, &["-c", echo], &[]));
    client.show(pane);
    client.picture_until(pane, "no terminal", |rows| rows[0] == "none none none none none");
}

#[test]
fn an_agent_is_looked_for_on_the_clients_path() {
    let scene = Scene::new("e-path");
    let _daemon = daemon_with(&scene, &[]);
    let bin = scene.path("client-bin");
    std::fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(shell(), bin.join("codex")).unwrap();
    let mut client = scene.attach();
    let args = ["-c", "echo $0 runs"];
    let refused = client.ask(request(WireKind::Codex, &args, &[])).unwrap_err();
    assert!(refused.starts_with("cannot start `codex`"), "{refused}");
    let env = [("PATH", bin.to_str().unwrap())];
    let pane = open(&mut client, request(WireKind::Codex, &args, &env));
    client.show(pane);
    client.picture_until(pane, "what it prints", |rows| rows[0] == "codex runs");
}

/// The two can have the same agent in different versions, and only the one the user would run themselves will do.
#[test]
fn the_clients_agent_comes_before_the_daemons() {
    let scene = Scene::new("e-two");
    let [ours, theirs] = ["daemon-bin", "client-bin"].map(|whose| {
        let bin = scene.path(whose);
        std::fs::create_dir(&bin).unwrap();
        write_program(&bin.join("codex"), &format!("echo of {whose}\n"));
        bin.to_str().unwrap().to_string()
    });
    let _daemon = daemon_with(&scene, &[("PATH", &ours)]);
    let mut client = scene.attach();
    for (env, row) in [(&[("PATH", &*theirs)][..], "of client-bin"), (&[], "of daemon-bin")] {
        let pane = open(&mut client, request(WireKind::Codex, &[], env));
        client.show(pane);
        client.picture_until(pane, row, |rows| rows[0] == row);
    }
}

/// The daemon notices by itself that an agent has gone quiet: no output or client wakes it then.
#[test]
fn an_agent_that_goes_quiet_is_told_as_idle() {
    let scene = Scene::new("e-quiet");
    let bin = scene.path("client-bin");
    std::fs::create_dir(&bin).unwrap();
    // It waits before it prints: news of the pane that came before the answer to `open` would be read past.
    write_program(&bin.join("opencode"), "/bin/sleep 1; echo hello; exec /bin/sleep 30\n");
    // No poll for a minute, or it would wake the daemon by itself.
    let mut cmd = scene.daemon(&["--interval", "60000"]);
    cmd.env("PATH", &bin);
    let _daemon = scene.start_as(cmd);
    let mut client = scene.attach();
    let pane = open(&mut client, request(WireKind::Opencode, &[], &[]));
    for (what, busy) in [("working", true), ("idle", false)] {
        client.until(what, |msg| match msg {
            DaemonMsg::Panes(panes) => panes.iter().any(|p| p.id == pane && p.busy == Some(busy)).then_some(()),
            _ => None,
        });
    }
}

/// What the daemon was started on is not where the pane is drawn.
#[test]
fn a_pane_has_the_deck_for_its_terminal() {
    let scene = Scene::new("e-term");
    let _daemon = daemon_with(&scene, &[("TERM", "dumb"), ("COLORTERM", "no")]);
    let mut client = scene.attach();
    let pane = open(
        &mut client,
        request(WireKind::Shell, &["-c", "echo $TERM $COLORTERM"], &[]),
    );
    client.show(pane);
    client.picture_until(pane, "the deck's", |rows| rows[0] == "xterm-256color truecolor");
}

/// The fake `claude` writes down its arguments and what it finds in the tap's variables.
#[test]
fn the_daemons_environment_decides_the_tap() {
    use std::os::unix::fs::PermissionsExt;
    let scene = Scene::new("e-tap");
    let bin = scene.path("client-bin");
    std::fs::create_dir(&bin).unwrap();
    let claude = bin.join("claude");
    let told = scene.path("told");
    let script = format!(
        "#!/bin/sh\necho \"$@ ${{STALLDECK_CLAUDE_TAP-none}} ${{STALLDECK_LIMITS_DIR-none}}\" > '{}'\n",
        told.display()
    );
    std::fs::write(&claude, script).unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    // In a directory only this user can write to, whatever the umask is.
    let limits = scene.path("run/daemon-limits");
    let _daemon = daemon_with(&scene, &[("STALLDECK_LIMITS_DIR", limits.to_str().unwrap())]);
    let mut client = scene.attach();
    let elsewhere = scene.path("client-limits");
    let env = [
        ("PATH", bin.to_str().unwrap()),
        ("STALLDECK_CLAUDE_TAP", "never"),
        ("STALLDECK_LIMITS_DIR", elsewhere.to_str().unwrap()),
    ];
    open(&mut client, request(WireKind::Claude, &[], &env));
    let told = || std::fs::read_to_string(&told).unwrap_or_default();
    wait_for("the fake claude to run", || told().ends_with('\n'));
    let limits = limits.display();
    assert_eq!(
        told(),
        format!("--settings {limits}/claude-settings.json none {limits}\n")
    );
    assert!(!elsewhere.exists());
}

/// Opens a shell that echoes nothing, wide enough for a long line, and waits until it can be typed to.
fn prompt(client: &mut Client) -> PaneId {
    let pane = open(
        client,
        request(WireKind::Shell, &["-c", "stty -echo; echo ready; exec sh"], &[]),
    );
    client.show_as(pane, 24, 300);
    client.picture_until(pane, "the shell", |rows| rows[0] == "ready");
    pane
}

fn enter(client: &Client, pane: PaneId, line: &str) {
    let text = format!("{line}\r");
    client.send(&ClientMsg::Paste { pane, text });
}

const DECK: &str = env!("CARGO_BIN_EXE_stalldeck");

/// It would show the pane that it is drawn in, and give every pane the size that is left inside that one.
#[test]
fn a_deck_does_not_attach_to_the_daemon_whose_pane_it_is_in() {
    let scene = Scene::new("e-inside");
    let _daemon = scene.start(&[]);
    let mut client = scene.attach();
    let pane = prompt(&mut client);
    let folder = scene.path("same");
    std::os::unix::fs::symlink(scene.socket().parent().unwrap(), &folder).unwrap();
    let same = folder.join(scene.socket().file_name().unwrap());
    let link = scene.socket().with_file_name("alias");
    std::os::unix::fs::symlink(scene.socket(), &link).unwrap();
    let through = |path: &Path| format!("--socket '{}'", path.display());
    let given = ["", "attach", "shell", &through(&same), &through(&link)];
    for (n, args) in given.iter().enumerate() {
        enter(&client, pane, &format!("clear; '{DECK}' {args}; echo done{n}"));
        let mut rows = Vec::new();
        client.picture_until(pane, "it to end", |now| {
            rows = now.to_vec();
            now.iter().any(|row| row.ends_with(&format!("done{n}")))
        });
        for part in ["a pane of the running deck", "Alt+H", "--socket", "STALLDECK_PANE_OF"] {
            assert!(
                rows.iter().any(|row| row.contains(part)),
                "`{args}` says {part}: {rows:?}"
            );
        }
    }
    // Those that only ask are at home there.
    enter(&client, pane, &format!("clear; '{DECK}' ls"));
    client.picture_until(pane, "the list", |rows| rows.iter().any(|row| row.contains("1  shell")));
    assert_eq!(client.panes.len(), 1);
    assert_eq!((client.panes[0].rows, client.panes[0].cols), (24, 300));
}

/// Whose panes are not the ones of the first.
#[test]
fn a_deck_with_another_daemon_starts_in_a_pane() {
    let scene = Scene::new("e-other");
    let _daemon = scene.start(&[]);
    let mut client = scene.attach();
    let pane = prompt(&mut client);
    let other = scene.path("run/other");
    let _guard = scene.guard(&other);
    let home = scene.path("home");
    enter(
        &client,
        pane,
        &format!(
            "cd '{}'; '{DECK}' --no-notify --home '{}' --socket run/other shell",
            scene.path("").display(),
            home.display()
        ),
    );
    client.picture_until(pane, "the deck", |rows| rows.iter().any(|row| row.contains("Alt+Q")));
    // Its panes are told of their own daemon, and by a path that is good in every folder.
    let mut inner = Client::over(stalldeck::transport::Conn::connect(&other).unwrap());
    let echo = ["-c", "cd /; echo \"$STALLDECK_PANE_OF\"; ls -d \"$STALLDECK_PANE_OF\""];
    let pane = open(&mut inner, request(WireKind::Shell, &echo, &[]));
    inner.show_as(pane, 24, 200);
    let told = |socket: &Path| socket.display().to_string();
    inner.picture_until(pane, "its socket", |rows| {
        rows[0] == told(&other) && rows[1] == told(&other)
    });
}
