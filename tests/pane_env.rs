//! Which environment the programs in the panes get, from a daemon and a client that each have one of
//! their own: the variables on the list are the client's, all the others the daemon's (spec §4.3).
//! The programs are only looked for in folders of the tests, so no real agent can be found.
#![cfg(unix)]

mod common;

use common::{Client, Daemon, Scene, shell, wait_for};
use stalldeck::proto::{PaneId, ReplyBody, Request, WireKind};

/// A daemon with `vars` in its environment, and no folder with programs on its `PATH`.
fn daemon_with<'a>(scene: &'a Scene, vars: &[(&str, &str)]) -> Daemon<'a> {
    let mut cmd = scene.daemon(&[]);
    cmd.env("PATH", scene.path("no-programs"))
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
