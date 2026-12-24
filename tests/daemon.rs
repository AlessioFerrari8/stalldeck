//! The daemon as a process of its own: started, found, listed and ended with the real binary, each
//! test at an endpoint and in folders of its own.

mod common;

#[cfg(unix)]
use common::OnTerminal;
use common::{Client, Daemon, Scene, TERM, script, shell, wait_for};
use stalldeck::client::{Incoming, Link, Opened};
use stalldeck::layout::{self, Layout};
use stalldeck::platform::{kill_left_over, process_start};
use stalldeck::proto::{
    ClientMsg, DaemonMsg, DaemonOpts, Leftover, PaneId, PaneMeta, ReplyBody, Request, WireLeftoverEnd, write_frame,
};
use stalldeck::runtime::{self, Connected, Place, StartLimits, autostart};
use stalldeck::transport::Conn;
use std::path::{Path, PathBuf};
use std::process::Command;
#[cfg(unix)]
use std::process::Stdio;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

/// How long a program can clean up after its hang-up, before it is killed (spec §4.3).
const GRACE: Duration = Duration::from_secs(2);
/// How long the end of a daemon takes at most.
const END: Duration = Duration::from_secs(4);

fn dir_of(scene: &Scene) -> String {
    scene.socket().parent().unwrap().display().to_string()
}

fn place(scene: &Scene) -> Place {
    Place::find(&|_| None, Some(scene.socket())).unwrap()
}

/// Limits a loaded machine keeps to.
fn patient() -> StartLimits {
    StartLimits {
        lock: common::SOON,
        leaving: common::SOON,
        listen: common::SOON,
    }
}

/// A daemon that must not be started: there is none.
fn nothing(scene: &Scene) -> Command {
    Command::new(scene.path("no-such-program"))
}

/// Which file the socket at `path` is, if there is one.
#[cfg(unix)]
fn inode(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).ok().map(|meta| meta.ino())
}

/// The lines of the daemon's log, of every daemon the scene had.
fn log(scene: &Scene) -> Vec<String> {
    let text = std::fs::read_to_string(scene.log()).unwrap_or_default();
    text.lines().map(String::from).collect()
}

#[test]
fn ls_starts_nothing_and_says_where_it_looked() {
    let scene = Scene::new("d-ls");
    let ran = scene.run(&["ls"]);
    assert_eq!(ran.code, Some(1), "{ran:?}");
    assert!(ran.err.contains("no daemon"), "{ran:?}");
    assert!(ran.err.contains(&dir_of(&scene)), "{ran:?}");
    assert_eq!(ran.out, "", "what is not a pane is no line of the list");
    let left = std::fs::read_dir(scene.socket().parent().unwrap()).unwrap().count();
    assert_eq!(left, 0, "it made nothing there");
}

/// So a script can tell a mistake of its own from a daemon that is not there.
#[test]
fn a_usage_error_has_an_exit_code_of_its_own() {
    let scene = Scene::new("d-usage");
    for args in [["ls", "--bogus"], ["--no-bell", "ls"]] {
        let ran = scene.run(&args);
        assert_eq!((ran.code, ran.out.as_str()), (Some(2), ""), "{ran:?}");
        assert!(!ran.err.is_empty(), "{args:?}");
    }
}

#[test]
fn a_daemon_with_no_pane_leaves_after_its_first_client() {
    let scene = Scene::new("d-first");
    let mut daemon = scene.start(&[]);
    // Those who connect and do not say who they are, as `start` does, are no clients.
    std::thread::sleep(Duration::from_millis(300));
    assert!(daemon.is_alive());
    let ran = scene.run(&["ls"]);
    assert_eq!(ran.code, Some(0), "{ran:?}");
    assert_eq!(ran.out, "no panes are open\n");
    assert_eq!(daemon.ends(), Some(0));
    assert!(!scene.socket().exists());
}

#[test]
fn a_daemon_with_a_pane_stays_until_kill_server() {
    let scene = Scene::new("d-stays");
    let mut daemon = scene.start(&[]);
    let mut client = scene.attach();
    assert_eq!(client.pid, daemon.pid());
    client.open(&[]);
    drop(client);
    for _ in 0..2 {
        let ran = scene.run(&["ls"]);
        assert_eq!(ran.code, Some(0), "{ran:?}");
        let folder = std::env::temp_dir().display().to_string();
        let [line] = ran.out.lines().collect::<Vec<_>>()[..] else {
            panic!("one line for one pane: {ran:?}");
        };
        for part in ["1  shell", &folder, "running", "80x24"] {
            assert!(line.contains(part), "{part} is not in: {line}");
        }
    }
    assert!(daemon.is_alive());
    let ran = scene.run(&["kill-server", "--yes"]);
    assert_eq!((ran.code, ran.out.as_str()), (Some(0), "daemon stopped\n"), "{ran:?}");
    assert!(!scene.socket().exists());
    assert_eq!(daemon.ends(), Some(0));
}

#[test]
fn kill_server_asks_while_programs_run() {
    let scene = Scene::new("d-asks");
    let mut daemon = scene.start(&[]);
    let mut client = scene.attach();
    client.open(&[]);
    for (typed, what) in [
        ("n\n", "no"),
        ("", "stdin closed"),
        ("\n", "nothing"),
        ("yep\n", "not a yes"),
    ] {
        let ran = scene.output(scene.stalldeck(&["kill-server"]), typed);
        assert_eq!(ran.code, Some(1), "{what}: {ran:?}");
        assert!(ran.out.contains("1 program is still running"), "{what}: {ran:?}");
        assert!(!ran.out.contains("daemon stopped"), "{what}: {ran:?}");
        assert!(daemon.is_alive(), "{what}");
        assert!(
            client.ask(Request::Close { pane: 0 }).is_err(),
            "{what}: it still answers"
        );
    }
    assert!(client.panes.iter().all(|p| !p.exited), "{:?}", client.panes);
    let ran = scene.output(scene.stalldeck(&["kill-server"]), "y\n");
    assert_eq!(ran.code, Some(0), "{ran:?}");
    assert!(ran.out.ends_with("daemon stopped\n"), "{ran:?}");
    assert_eq!(daemon.ends(), Some(0));
}

#[test]
fn kill_server_does_not_ask_when_no_program_runs() {
    let scene = Scene::new("d-asks-not");
    let mut daemon = scene.start(&[]);
    let mut client = scene.attach();
    let Some((_, args)) = script("exit 3", None) else {
        return;
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    client.open(&args);
    while !client.panes.iter().any(|p| p.exit_code == Some(3)) {
        client.recv().expect("the exit code");
    }
    let ran = scene.run(&["ls"]);
    assert!(ran.out.contains("exited (3)"), "{ran:?}");
    let ran = scene.run(&["kill-server"]);
    assert_eq!((ran.code, ran.out.as_str()), (Some(0), "daemon stopped\n"), "{ran:?}");
    assert_eq!(daemon.ends(), Some(0));
}

#[test]
fn kill_server_without_a_daemon_has_nothing_to_do() {
    let scene = Scene::new("d-none");
    let ran = scene.run(&["kill-server"]);
    assert_eq!(ran.code, Some(0), "{ran:?}");
    assert!(
        ran.out.contains("no daemon") && ran.out.contains(&dir_of(&scene)),
        "{ran:?}"
    );
}

/// Leaves the socket of a daemon that is no more at `path`.
#[cfg(unix)]
fn leave_a_socket(path: &Path) {
    drop(std::os::unix::net::UnixListener::bind(path).unwrap());
    assert!(path.exists());
}

#[cfg(unix)]
#[test]
fn stale_socket_is_replaced() {
    let scene = Scene::new("d-stale");
    leave_a_socket(scene.socket());
    let ran = scene.run(&["ls"]);
    assert!(ran.err.contains("no daemon"), "{ran:?}");
    assert!(scene.socket().exists(), "a client removes nothing");
    let daemon = scene.start(&[]);
    assert_eq!(scene.attach().pid, daemon.pid());
}

#[cfg(unix)]
#[test]
fn a_file_that_is_no_socket_is_kept() {
    let scene = Scene::new("d-file");
    std::fs::write(scene.socket(), "notes").unwrap();
    let cannot = format!("cannot connect to {}", scene.socket().display());
    let refused = autostart(&place(&scene), &mut nothing(&scene), patient()).unwrap_err();
    assert!(refused.to_string().contains(&cannot), "{refused}");
    assert!(
        refused.to_string().contains(&format!("(looked in {})", dir_of(&scene))),
        "{refused}"
    );
    let ran = scene.output(scene.daemon(&[]), "");
    assert_eq!(ran.code, Some(1), "{ran:?}");
    assert!(ran.err.contains(&cannot), "{ran:?}");
    assert_eq!(std::fs::read_to_string(scene.socket()).unwrap(), "notes");
}

#[cfg(unix)]
#[test]
fn two_starters_over_a_stale_socket_make_one_daemon() {
    for round in 0..20 {
        let scene = Scene::new("d-two");
        leave_a_socket(scene.socket());
        let (place, both) = (place(&scene), Barrier::new(2));
        let starter = || {
            both.wait();
            autostart(&place, &mut scene.daemon(&[]), patient()).unwrap()
        };
        let connected: [Connected; 2] = std::thread::scope(|scope| {
            let starters = [scope.spawn(starter), scope.spawn(starter)];
            starters.map(|s| s.join().unwrap())
        });
        let started = connected.iter().filter(|c| c.started).count();
        assert_eq!(started, 1, "round {round}");
        let clients = connected.map(|c| common::Client::over(c.conn));
        assert_eq!(clients[0].pid, clients[1].pid, "round {round}");
        // The daemon writes it after it has begun to serve: it can come after the welcome.
        wait_for("the log to tell of it", || !log(&scene).is_empty());
        let log = log(&scene);
        assert_eq!(log.len(), 1, "round {round}: {log:?}");
        assert!(log[0].ends_with("the daemon listens"), "round {round}: {log:?}");
    }
}

/// It may be the one that a daemon somebody else has just started is about to replace, or has replaced.
#[cfg(unix)]
#[test]
fn a_starter_leaves_a_stale_socket_where_it_is() {
    let scene = Scene::new("d-stale-start");
    leave_a_socket(scene.socket());
    let before = inode(scene.socket());
    let place = place(&scene);
    let starting = runtime::lock(&place.lock_file(), Duration::ZERO).unwrap().unwrap();
    let limits = StartLimits {
        lock: Duration::ZERO,
        ..patient()
    };
    autostart(&place, &mut nothing(&scene), limits).unwrap_err();
    assert_eq!(inode(scene.socket()), before, "without the lock");
    drop(starting);
    autostart(&place, &mut nothing(&scene), patient()).unwrap_err();
    assert_eq!(inode(scene.socket()), before, "with the lock");
}

/// A deck goes on without its daemon, and offers to start another one.
#[cfg(unix)]
#[test]
fn a_daemon_that_has_ended_does_not_stay_in_the_list_of_processes() {
    let scene = Scene::new("d-reaped");
    let started = autostart(&place(&scene), &mut scene.daemon(&[]), patient()).unwrap();
    let client = Client::over(started.conn);
    let listed = || {
        let pid = client.pid.to_string();
        let ps = Command::new("ps").args(["-p", &pid]).output().unwrap();
        ps.status.success()
    };
    assert!(listed());
    client.kill_server();
    common::wait_for("the end to be taken note of", || !listed());
}

#[cfg(unix)]
#[test]
fn a_second_starter_never_removes_a_live_socket() {
    let scene = Scene::new("d-second");
    let daemon = scene.start(&[]);
    let before = inode(scene.socket());
    let second = autostart(&place(&scene), &mut nothing(&scene), patient()).unwrap();
    assert!(!second.started);
    // The daemon leaves with it.
    let client = common::Client::over(second.conn);
    assert_eq!(client.pid, daemon.pid());
    assert_eq!(inode(scene.socket()), before);
}

/// The lock file of the first one is there when the second one starts.
#[test]
fn a_daemon_can_be_started_where_one_has_ended() {
    let scene = Scene::new("d-again");
    let place = place(&scene);
    for round in 0..2 {
        let started = autostart(&place, &mut scene.daemon(&[]), patient()).unwrap();
        assert!(started.started, "round {round}");
        let client = common::Client::over(started.conn);
        client.kill_server();
        assert!(place.pid_file().exists());
        let gone = runtime::lock(&place.pid_file(), common::SOON).unwrap();
        assert!(gone.is_some(), "round {round}");
    }
}

/// Neither the hang-up of the client's terminal reaches it, nor does whoever reads the client's output
/// wait for a daemon that still has the other end.
#[cfg(unix)]
#[test]
fn a_started_daemon_has_nothing_of_its_clients() {
    let scene = Scene::new("d-detached");
    let mut cmd = scene.daemon(&[]);
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let started = autostart(&place(&scene), &mut cmd, patient()).unwrap();
    let client = common::Client::over(started.conn);
    let pid = libc::pid_t::try_from(client.pid).unwrap();
    // SAFETY: `getsid` only reads, whatever number it is given.
    assert_eq!(unsafe { libc::getsid(pid) }, pid);
    if cfg!(target_os = "linux") {
        for fd in 0..3 {
            let open = std::fs::read_link(format!("/proc/{pid}/fd/{fd}")).unwrap();
            assert_eq!(open, Path::new("/dev/null"), "file descriptor {fd}");
        }
    }
}

#[test]
fn who_finds_a_daemon_waits_for_no_starter() {
    let scene = Scene::new("d-no-wait");
    let _daemon = scene.start(&[]);
    let place = place(&scene);
    let _starting = runtime::lock(&place.lock_file(), Duration::ZERO).unwrap().unwrap();
    let limits = StartLimits {
        lock: Duration::ZERO,
        ..patient()
    };
    assert!(!autostart(&place, &mut nothing(&scene), limits).unwrap().started);
}

#[test]
fn a_starter_that_waited_gets_to_the_daemon_of_the_other_one() {
    let scene = Scene::new("d-waited");
    let place = place(&scene);
    let starting = runtime::lock(&place.lock_file(), Duration::ZERO).unwrap().unwrap();
    std::thread::scope(|scope| {
        let second = scope.spawn(|| autostart(&place, &mut nothing(&scene), patient()));
        // Mostly it has found no daemon by then and waits. If not, it finds this one at once.
        std::thread::sleep(Duration::from_millis(100));
        let daemon = scene.start(&[]);
        drop(starting);
        let second = second.join().unwrap().unwrap();
        assert!(!second.started);
        assert_eq!(common::Client::over(second.conn).pid, daemon.pid());
    });
}

#[test]
fn a_second_daemon_ends_and_leaves_the_first_alone() {
    let scene = Scene::new("d-second-daemon");
    let mut daemon = scene.start(&[]);
    let client = scene.attach();
    let ran = scene.run(&[
        "__daemon",
        "--no-notify",
        "--home",
        scene.path("home").to_str().unwrap(),
    ]);
    assert_eq!(ran.code, Some(1), "{ran:?}");
    assert!(ran.err.contains("a daemon is running already"), "{ran:?}");
    assert!(ran.err.contains(&dir_of(&scene)), "{ran:?}");
    assert!(daemon.is_alive());
    assert_eq!(scene.attach().pid, client.pid);
    let log = log(&scene);
    assert!(log[1].ends_with("the daemon did not start: address in use"), "{log:?}");
}

#[test]
fn a_daemon_whose_lock_file_was_removed_keeps_its_socket() {
    let scene = Scene::new("d-no-lock");
    let daemon = scene.start(&[]);
    std::fs::remove_file(place(&scene).pid_file()).unwrap();
    let ran = scene.output(scene.daemon(&[]), "");
    assert!(ran.err.contains("a daemon is running already"), "{ran:?}");
    assert_eq!(scene.attach().pid, daemon.pid());
}

/// With its socket and its lock file deleted, another one can start beside it.
#[cfg(unix)]
#[test]
fn a_daemon_that_ends_leaves_the_socket_of_another_one() {
    let scene = Scene::new("d-two-live");
    let mut first = scene.start(&[]);
    let last = scene.attach();
    assert_eq!(last.pid, first.pid());
    for file in [scene.socket(), &place(&scene).pid_file()] {
        std::fs::remove_file(file).unwrap();
    }
    let second = scene.start(&[]);
    let mut client = scene.attach();
    assert_eq!(client.pid, second.pid());
    client.open(&[]);
    let before = inode(scene.socket());
    drop(last);
    assert_eq!(first.ends(), Some(0));
    assert_eq!(inode(scene.socket()), before);
    let ran = scene.run(&["ls"]);
    assert!(ran.out.starts_with("1  shell"), "{ran:?}");
}

#[test]
fn a_daemon_waits_for_the_one_that_is_leaving() {
    let scene = Scene::new("d-leaving");
    let leaving = runtime::lock(&place(&scene).pid_file(), Duration::ZERO).unwrap();
    assert!(leaving.is_some());
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(300));
            drop(leaving);
        });
        // Fails if it does not come up.
        scene.start(&[]);
    });
}

/// Without `--home` it reads its own, and says which: what a client compares its `--home` with.
#[test]
fn a_daemon_says_which_home_it_reads() {
    let scene = Scene::new("d-own-home");
    let mut cmd = scene.stalldeck(&["__daemon", "--no-notify"]);
    cmd.env_remove("CODEX_HOME").stdout(Stdio::null()).stderr(Stdio::null());
    let _daemon = scene.start_as(cmd);
    let opts = scene.attach().until("its options", |msg| match msg {
        DaemonMsg::Options(opts) => Some(opts.clone()),
        _ => None,
    });
    assert_eq!(opts.home.as_deref(), scene.path("home").to_str());
}

#[test]
fn a_daemon_is_as_its_flags_say() {
    let scene = Scene::new("d-flags");
    let daemon = scene.start(&["--interval", "300", "--history", "150"]);
    let mut client = scene.attach();
    let opts = client.until("its options", |msg| match msg {
        DaemonMsg::Options(opts) => Some(opts.clone()),
        _ => None,
    });
    let home = scene.path("home").to_str().unwrap().to_string();
    let expected = DaemonOpts {
        home: Some(home),
        interval_ms: 300,
        history: 150,
        notify: false,
    };
    assert_eq!(opts, expected);
    let Some((_, args)) = script(
        "i=0; while [ $i -lt 500 ]; do i=$((i+1)); echo $i; done; exec sleep 60",
        None,
    ) else {
        return;
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let pane = client.open(&args);
    client.show(pane);
    client.picture_until(pane, "the last line", |rows| rows.iter().any(|r| r == "500"));
    drop(client);
    let ran = scene.run(&["ls"]);
    assert!(ran.out.ends_with("history 150\n"), "{ran:?}");
    drop(daemon);
}

/// The path that `--socket` names, which wins over `STALLDECK_SOCKET`, is the one there would be without
/// either, so its directory is stalldeck's own.
#[test]
fn the_runtime_directory_is_made_for_a_daemon() {
    let scene = Scene::new("d-own");
    let run = scene.path("run");
    let env = |name: &str| (name == "XDG_RUNTIME_DIR").then(|| run.clone().into_os_string());
    let place = Place::find(&env, None).unwrap();
    let dir = place.socket().parent().unwrap().to_path_buf();
    let socket = format!("--socket={}", place.socket().display());
    let told = |mut cmd: Command| {
        cmd.arg(&socket);
        cmd
    };
    let ls = scene.output(told(scene.stalldeck(&["ls"])), "");
    assert_eq!(ls.code, Some(1), "{ls:?}");
    assert!(ls.err.contains(&format!("(looked in {})", dir.display())), "{ls:?}");
    assert!(!dir.exists());

    let _ended = scene.guard(place.socket());
    let started = autostart(&place, &mut told(scene.daemon(&[])), patient()).unwrap();
    assert!(started.started);
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["daemon.lock", "daemon.pid", "sock"]);
    for file in [place.lock_file(), place.pid_file()] {
        let len = std::fs::metadata(&file).unwrap().len();
        assert_eq!(len, 0, "{} is only locked", file.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
    let kill = scene.output(told(scene.stalldeck(&["kill-server"])), "");
    assert_eq!(
        (kill.code, kill.out.as_str()),
        (Some(0), "daemon stopped\n"),
        "{kill:?}"
    );
}

#[cfg(unix)]
#[test]
fn no_daemon_starts_where_others_can_swap_its_socket() {
    use std::os::unix::fs::PermissionsExt;
    let scene = Scene::new("d-swap");
    let dir = scene.socket().parent().unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    let refusing = format!("refusing {}", dir.display());
    let refused = autostart(&place(&scene), &mut nothing(&scene), patient()).unwrap_err();
    assert!(refused.to_string().contains(&refusing), "{refused}");
    let ran = scene.output(scene.daemon(&[]), "");
    assert_eq!(ran.code, Some(1), "{ran:?}");
    assert!(ran.err.contains(&refusing), "{ran:?}");
    assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
}

#[test]
fn a_removed_socket_under_a_live_daemon_is_reported() {
    let scene = Scene::new("d-gone");
    let mut daemon = scene.start(&[]);
    let client = scene.attach();
    std::fs::remove_file(scene.socket()).unwrap();
    let limits = StartLimits {
        leaving: Duration::from_millis(200),
        ..patient()
    };
    let refused = autostart(&place(&scene), &mut nothing(&scene), limits).unwrap_err();
    // As a client started it, whose way to spell it is the only one that finds it.
    let search = format!("__daemon --socket={}", scene.socket().display());
    let gone = format!(
        "a daemon is running but its socket is gone ({}), so nothing can reach it: end its process, and its panes with \
         it, with kill; pgrep -f '{search}' finds it",
        dir_of(&scene)
    );
    assert_eq!(refused.to_string(), gone);
    for command in [&["ls"][..], &["kill-server", "--yes"]] {
        let ran = scene.run(command);
        assert_eq!(ran.code, Some(1), "{ran:?}");
        assert!(ran.err.contains(&gone), "{ran:?}");
    }
    assert!(daemon.is_alive() && !scene.socket().exists());
    client.kill_server();
    assert_eq!(daemon.ends(), Some(0));
}

/// The command in that message is the way to a daemon that nothing else reaches.
#[cfg(unix)]
#[test]
fn a_daemon_without_its_socket_is_found_as_the_message_says() {
    let scene = Scene::new("d-found");
    // Started by a client, as the daemon of a user is.
    let _deck = scene.on_a_terminal(scene.deck(&[]));
    let client = scene.attach();
    std::fs::remove_file(scene.socket()).unwrap();
    let ran = scene.run(&["ls"]);
    let search = ran
        .err
        .split_once("pgrep -f '")
        .and_then(|(_, rest)| rest.split_once('\''));
    let (search, _) = search.unwrap_or_else(|| panic!("{ran:?}"));
    let found = Command::new("pgrep").args(["-f", search]).output().unwrap();
    client.kill_server();
    assert_eq!(String::from_utf8_lossy(&found.stdout), format!("{}\n", client.pid));
    wait_for("the daemon to end", || !common::is_alive(client.pid));
}

#[test]
fn a_starter_that_cannot_get_the_lock_gives_up() {
    let scene = Scene::new("d-locked");
    let place = place(&scene);
    let _starting = runtime::lock(&place.lock_file(), Duration::ZERO).unwrap().unwrap();
    let limits = StartLimits {
        lock: Duration::from_millis(200),
        ..patient()
    };
    let from = Instant::now();
    let refused = autostart(&place, &mut nothing(&scene), limits).unwrap_err().to_string();
    assert!(from.elapsed() >= limits.lock, "{:?}", from.elapsed());
    assert!(refused.contains(&place.lock_file().display().to_string()), "{refused}");
    let spec = StartLimits::default();
    let seconds = [spec.lock, spec.leaving, spec.listen].map(|limit| limit.as_secs());
    assert_eq!(seconds, [5, 5, 3]);
    assert!(spec.leaving > END, "one that leaves can take its time");
}

#[test]
fn a_daemon_that_does_not_come_up_is_an_error() {
    let scene = Scene::new("d-fails");
    let place = place(&scene);
    let limits = StartLimits {
        listen: Duration::from_millis(200),
        ..patient()
    };
    let start_within = |mut cmd, limits| autostart(&place, &mut cmd, limits).unwrap_err().to_string();
    let start = |cmd: Command| start_within(cmd, limits);
    let cannot = start(nothing(&scene));
    assert!(cannot.contains("cannot start a daemon"), "{cannot}");
    // It ends at once, and is not waited for any longer.
    let from = Instant::now();
    let ended = start_within(scene.stalldeck(&["__daemon", "--interval", "none"]), patient());
    assert!(from.elapsed() < common::SOON / 2, "{:?}", from.elapsed());
    assert!(ended.contains("ended while it was starting"), "{ended}");
    assert!(ended.contains("daemon.log"), "{ended}");
    let mut errors = vec![cannot, ended];
    if let Some((program, args)) = script("exec sleep 5", None) {
        let mut deaf = Command::new(program);
        deaf.args(args);
        let late = start(deaf);
        assert!(late.contains("does not listen after 200ms"), "{late}");
        errors.push(late);
    }
    assert!(errors.iter().all(|e| e.contains(&dir_of(&scene))), "{errors:?}");
    // The next one can start one.
    let started = autostart(&place, &mut scene.daemon(&[]), patient()).unwrap();
    assert!(started.started);
}

/// Nobody reads the log of a daemon that works, so its absence would be found out when it is needed.
#[cfg(unix)]
#[test]
fn a_daemon_without_a_log_says_so() {
    let scene = Scene::new("d-no-log");
    let (dir, theirs) = (scene.path("state/stalldeck"), scene.path("theirs"));
    std::fs::create_dir(&theirs).unwrap();
    std::os::unix::fs::symlink(&theirs, &dir).unwrap();
    let _daemon = scene.start(&[]);
    let alerts = scene.attach().until("the alerts", |msg| match msg {
        DaemonMsg::Attached { log, .. } => Some(log.clone()),
        _ => None,
    });
    let [alert] = &alerts[..] else { panic!("{alerts:?}") };
    assert_eq!(alert.title, "no daemon.log");
    assert!(
        alert.body.contains(&format!("{}: it is a symlink", dir.display())),
        "{alert:?}"
    );
}

#[test]
fn the_daemon_log_is_private_and_holds_no_pane_bytes() {
    let scene = Scene::new("d-log");
    let mut daemon = scene.start(&[]);
    let mut client = scene.attach();
    let Some((_, args)) = script("printf 'marker-%s\\n' $((40 + 2)); exec cat # an argument", None) else {
        return;
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let pane = client.open(&args);
    client.show(pane);
    client.picture_until(pane, "the marker", |rows| rows.iter().any(|r| r == "marker-42"));
    let text = "typed by the user\r".into();
    client.send(&ClientMsg::Paste { pane, text });
    client.picture_until(pane, "the echo", |rows| rows.iter().any(|r| r == "typed by the user"));
    // One that is dropped for what it sent, which is no greeting.
    write_frame(&Conn::connect(scene.socket()).unwrap(), &"sent by a stranger").unwrap();
    wait_for("the log to tell of it", || log(&scene).len() >= 2);
    client.kill_server();
    assert_eq!(daemon.ends(), Some(0));

    let log = log(&scene);
    let ends = [
        "the daemon listens",
        "client 2 was dropped: it speaks another version of the protocol",
        "the daemon has ended",
    ];
    assert_eq!(log.len(), ends.len(), "{log:?}");
    for (line, end) in log.iter().zip(ends) {
        assert!(line.ends_with(end), "{log:?}");
        assert!(line.contains(&format!(" {} ", daemon.pid())), "{log:?}");
    }
    let text = log.concat();
    for private in ["marker", "typed", "stranger", "argument", "printf", "bash"] {
        assert!(!text.contains(private), "{private}: {log:?}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(scene.log()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

/// The thread that panics for this exists in debug builds only.
#[cfg(debug_assertions)]
#[test]
fn a_panic_is_in_the_log_without_what_it_said() {
    let scene = Scene::new("d-panic");
    let mut cmd = scene.daemon(&[]);
    cmd.env("STALLDECK_TEST_PANIC", "1");
    let mut daemon = scene.start_as(cmd);
    wait_for("the log to tell of it", || log(&scene).len() >= 2);
    assert!(daemon.is_alive());
    let log = log(&scene).concat();
    assert!(log.contains("thread test panicked at src/daemon/process.rs:"), "{log}");
    assert!(!log.contains("the text of a pane"), "{log}");
}

/// The accept thread waits in `accept` with a file descriptor of its own, and only a connection ends
/// that, which takes another one.
#[cfg(target_os = "linux")]
#[test]
fn a_daemon_out_of_file_descriptors_leaves_no_socket() {
    let scene = Scene::new("d-fds");
    let mut daemon = scene.start(&[]);
    let mut client = scene.attach();
    client.open(&[]);
    let accept_waits = || {
        let threads = std::fs::read_dir(format!("/proc/{}/task", daemon.pid())).unwrap();
        let stats = threads.map(|t| std::fs::read_to_string(t.unwrap().path().join("stat")).unwrap_or_default());
        stats.into_iter().any(|stat| stat.contains("(accept) S "))
    };
    wait_for("it to accept again", accept_waits);
    // Those it has it keeps, and gets no more.
    let limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let pid = daemon.pid().try_into().unwrap();
    // SAFETY: the limit is only read, and the old one is not asked for.
    let done = unsafe { libc::prlimit(pid, libc::RLIMIT_NOFILE, &limit, std::ptr::null_mut()) };
    assert_eq!(done, 0, "{}", std::io::Error::last_os_error());
    client.kill_server();
    client.until("its last message", |msg| {
        matches!(msg, DaemonMsg::Bye { .. }).then_some(())
    });
    assert_eq!(daemon.ends(), Some(0));
    let log = log(&scene);
    assert!(
        log.iter().any(|l| l.ends_with("threads left behind at the end: 1")),
        "{log:?}"
    );
    assert!(!scene.socket().exists());
}

/// Opens a pane that runs `line` with the test shell. `None` on Windows.
fn run(client: &mut Client, line: &str) -> Option<PaneMeta> {
    let (_, args) = script(line, None)?;
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let pane = client.open(&args);
    Some(meta(client, pane))
}

fn meta(client: &Client, pane: PaneId) -> PaneMeta {
    client.panes.iter().find(|p| p.id == pane).expect("the pane").clone()
}

/// A program that does not mind a hang-up. If nobody ends it, it ends with the folders of `scene`, or after a
/// minute when a killed test has left them. It has made `file` there once it is ready.
fn stubborn(scene: &Scene, file: &str) -> String {
    let (dir, file) = (scene.path(""), scene.path(file));
    let (dir, file) = (dir.display(), file.display());
    let loops = format!("i=0; while [ -e '{dir}' ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done");
    format!("trap '' HUP; echo $$ > '{file}'; {loops}")
}

/// The pid that a program has written to `file` in the folders of `scene`.
fn pid_in(scene: &Scene, file: &str) -> u32 {
    let read = || {
        let text = std::fs::read_to_string(scene.path(file)).ok()?;
        text.strip_suffix('\n')?.parse().ok()
    };
    wait_for("the program to be ready", || read().is_some());
    read().unwrap()
}

fn runs(pid: u32) -> bool {
    process_start(pid).is_some()
}

/// The deck that `--last` opens.
fn last(scene: &Scene) -> Option<Layout> {
    layout::load(&layout::dir(&scene.path("config").join("stalldeck")), layout::LAST).ok()
}

/// The processes that `daemon` has started and not reaped, or `None` where the system has no `/proc`.
fn children(daemon: &Daemon) -> Option<Vec<u32>> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let tasks = std::fs::read_dir(format!("/proc/{}/task", daemon.pid())).ok()?;
    let of_each = tasks.map(|task| std::fs::read_to_string(task.unwrap().path().join("children")).unwrap_or_default());
    let children = of_each.collect::<Vec<_>>().join(" ");
    Some(children.split_whitespace().map(|pid| pid.parse().unwrap()).collect())
}

/// Sends `signal` to the daemon, which is a child of the test: as long as nobody has waited for it, its number
/// is its own.
#[cfg(unix)]
fn signal(daemon: &mut Daemon, signal: libc::c_int) {
    assert!(daemon.is_alive());
    let pid = libc::pid_t::try_from(daemon.pid()).unwrap();
    assert!(pid > 1);
    // SAFETY: `kill` takes two numbers, and this one is a child of the test that was not reaped.
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
}

#[test]
fn closing_a_pane_ends_its_grandchildren() {
    let scene = Scene::new("d-grandchildren");
    let daemon = scene.start(&[]);
    let mut client = scene.attach();
    let file = scene.path("child");
    let Some(pane) = run(
        &mut client,
        &format!("sleep 300 & echo $! > '{}'; wait", file.display()),
    ) else {
        return;
    };
    let child = pid_in(&scene, "child");
    assert!(runs(child) && pane.pid != Some(child));
    let from = Instant::now();
    client.ask(Request::Close { pane: pane.id }).unwrap();
    while runs(child) {
        assert!(from.elapsed() < Duration::from_secs(3));
        std::thread::sleep(Duration::from_millis(10));
    }
    wait_for("the daemon to reap its program", || {
        children(&daemon).is_none_or(|left| left.is_empty())
    });
}

/// How many threads of `daemon` are there for panes, and how often it has a terminal open. `None` where the
/// system has no `/proc`.
fn kept_for_panes(daemon: &Daemon) -> Option<(usize, usize)> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let listed = |what: &str| {
        let dir = std::fs::read_dir(format!("/proc/{}/{what}", daemon.pid())).ok()?;
        Some(dir.map(|entry| entry.unwrap().path()))
    };
    // Either may be gone by the time it is looked at.
    let of_a_pane = |task: &PathBuf| std::fs::read_to_string(task.join("comm")).is_ok_and(|n| n.starts_with("pane-"));
    let terminal = |fd: &PathBuf| std::fs::read_link(fd).is_ok_and(|to| to.ends_with("ptmx"));
    let (threads, files) = (listed("task")?.filter(of_a_pane), listed("fd")?.filter(terminal));
    Some((threads.count(), files.count()))
}

/// What the pane that is left has: a thread each to read, to parse and to write, and the terminal once for
/// itself, once to read and once to write.
const FOR_ONE: (usize, usize) = (3, 3);

/// What nobody reads fills a terminal, and the rest waits. A daemon goes on for weeks: nothing of it may stay
/// there when the pane is closed, whoever ended first.
#[test]
fn a_closed_pane_whose_input_waits_leaves_nothing_in_the_daemon() {
    let scene = Scene::new("d-unread");
    let daemon = scene.start(&[]);
    let mut client = scene.attach();
    client.open(&[]);
    if kept_for_panes(&daemon).is_none() {
        return;
    }
    let (dir, go) = (scene.path(""), scene.path("go"));
    let ends = format!(
        "i=0; while [ -d '{}' ] && ! [ -e '{}' ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done",
        dir.display(),
        go.display()
    );
    let mut panes = Vec::new();
    for then in ["exec sleep 300", "exec sleep 300", &ends] {
        let pane = run(&mut client, &format!("stty raw -echo; echo ready; {then}")).unwrap();
        client.show(pane.id);
        client.picture_until(pane.id, "the start", |rows| rows[0] == "ready");
        let text = "x".repeat(100_000);
        client.send(&ClientMsg::Paste { pane: pane.id, text });
        panes.push(pane.id);
    }
    // The last one ends by itself, with its input still waiting.
    std::fs::write(go, "").unwrap();
    while !client.panes.iter().any(|p| p.exited) {
        client.recv().expect("the exit");
    }
    for pane in panes {
        client.ask(Request::Close { pane }).unwrap();
    }
    wait_for("the threads and the terminals of the panes to go", || {
        kept_for_panes(&daemon) == Some(FOR_ONE)
    });
}

/// It holds the terminal of its pane open without a word.
#[test]
fn a_silent_job_that_outlives_its_pane_keeps_nothing_in_the_daemon() {
    let scene = Scene::new("d-silent-job");
    let daemon = scene.start(&[]);
    let mut client = scene.attach();
    client.open(&[]);
    if kept_for_panes(&daemon).is_none() {
        return;
    }
    let file = scene.path("job");
    // It has left the pane's session by the time it says who it is.
    let job = format!("echo $$ > \"{}\"; exec sleep 300", file.display());
    let line = format!("setsid sh -c '{job}' & exec sleep 300");
    let pane = run(&mut client, &line).unwrap();
    let job = Left::new(pid_in(&scene, "job"));
    client.ask(Request::Close { pane: pane.id }).unwrap();
    wait_for("the threads and the terminal of the pane to go", || {
        kept_for_panes(&daemon) == Some(FOR_ONE)
    });
    assert!(runs(job.pid), "it is not the daemon's to end");
}

#[test]
fn attach_after_exit_shows_the_code() {
    let scene = Scene::new("d-exit");
    let _daemon = scene.start(&[]);
    let mut client = scene.attach();
    let (dir, go) = (scene.path(""), scene.path("go"));
    // For a minute at most, should the test be killed and its folders stay.
    let waits = format!(
        "i=0; while [ -d '{}' ] && ! [ -e '{}' ] && [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done; exit 3",
        dir.display(),
        go.display()
    );
    let Some(pane) = run(&mut client, &waits) else {
        return;
    };
    assert!(!pane.exited);
    drop(client);
    // Nobody is attached when it ends.
    std::fs::write(go, "").unwrap();
    wait_for("the program to end", || !runs(pane.pid.unwrap()));
    wait_for("the list to say so", || scene.run(&["ls"]).out.contains("exited"));
    let ran = scene.run(&["ls"]);
    assert!(ran.out.contains("exited (3)"), "{ran:?}");
    let mut client = scene.attach();
    let first = client.until("the panes", |msg| match msg {
        DaemonMsg::Panes(panes) => Some(panes.clone()),
        _ => None,
    });
    assert_eq!((first[0].exited, first[0].exit_code), (true, Some(3)));
}

/// It either finds the daemon before that has decided to leave, and keeps it, or is told or cut off and starts
/// again, as the real client does.
#[test]
fn a_client_arriving_while_the_daemon_leaves_gets_a_new_daemon() {
    let scene = Scene::new("d-race");
    let place = place(&scene);
    let arrive = || {
        for _ in 0..100 {
            let connected = autostart(&place, &mut scene.daemon(&[]), patient()).unwrap();
            let opened = Link::open(connected.conn, scene.socket(), TERM, common::SOON, Arc::default());
            if let Ok(Opened::Attached(link)) = opened {
                return link;
            }
        }
        panic!("no daemon keeps it");
    };
    let mut there = arrive();
    let (mut stayed, mut new) = (0, 0);
    for round in 0..50_u32 {
        let before = there.pid;
        there = std::thread::scope(|scope| {
            let leaving = scope.spawn(move || there.detach(common::SOON));
            // At another moment of its leaving each time.
            std::thread::sleep(Duration::from_micros(u64::from(round) * 40));
            let link = arrive();
            leaving.join().unwrap();
            link
        });
        // It is served, by a daemon that does not leave.
        let req = Request::Close { pane: 0 };
        there.send(ClientMsg::Req { id: 1, req }).unwrap();
        loop {
            match there.recv(common::SOON) {
                Some(Incoming::Msg(DaemonMsg::Reply { .. })) => break,
                Some(Incoming::Msg(_)) => {}
                other => panic!("round {round}: {other:?}"),
            }
        }
        *(if there.pid == before { &mut stayed } else { &mut new }) += 1;
    }
    println!("{stayed} found the daemon there, {new} got a new one");
    assert!(new > 0, "none came as it was leaving");
}

#[test]
fn closing_a_hup_ignoring_pane_does_not_block_other_clients() {
    let scene = Scene::new("d-stubborn");
    let daemon = scene.start(&[]);
    let mut first = scene.attach();
    let Some(closed) = run(&mut first, &stubborn(&scene, "ready")) else {
        return;
    };
    let mut second = scene.attach();
    let echo = run(&mut second, "stty -echo; echo ready; exec cat").unwrap();
    second.show(echo.id);
    second.picture_until(echo.id, "the start", |rows| rows[0] == "ready");
    let program = pid_in(&scene, "ready");
    assert_eq!(closed.pid, Some(program));

    let from = Instant::now();
    first.ask(Request::Close { pane: closed.id }).unwrap();
    assert!(runs(program), "nobody has waited for it: {:?}", from.elapsed());
    // Of the round trips that end while the program is still there the quickest counts, since the machine may
    // have other things to do. Were anything held as long as it is waited for, there would be none.
    let mut quickest = None;
    for n in 0.. {
        let (typed, asked) = (format!("line {n}"), Instant::now());
        let text = format!("{typed}\r");
        second.send(&ClientMsg::Paste { pane: echo.id, text });
        second.picture_until(echo.id, "the echo", |rows| rows.contains(&typed));
        let took = asked.elapsed();
        if !runs(program) {
            break;
        }
        quickest = quickest.into_iter().chain([took]).min();
    }
    let quickest = quickest.expect("a frame while the program is there");
    assert!(quickest < Duration::from_millis(200), "{quickest:?}");
    assert!(from.elapsed() >= GRACE, "it has its time: {:?}", from.elapsed());
    wait_for("the daemon to reap it", || {
        children(&daemon).is_none_or(|left| left == [echo.pid.unwrap()])
    });
}

/// Three programs in the panes of `client`: one that cleans up when it is hung up, one that does not mind that,
/// and one that ends and leaves another one running that does not. Gives the pids of those four.
#[cfg(unix)]
fn three_programs(scene: &Scene, client: &mut Client) -> [u32; 4] {
    let (dir, cleaned, ready) = (scene.path(""), scene.path("cleaned"), scene.path("cleans"));
    let (dir, cleaned, ready) = (dir.display(), cleaned.display(), ready.display());
    let loops = format!("i=0; while [ -d '{dir}' ] && [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done");
    let cleans = format!("trap \"echo > '{cleaned}'; exit\" HUP; echo $$ > '{ready}'; {loops}");
    run(client, &cleans).unwrap();
    run(client, &stubborn(scene, "minds-not")).unwrap();
    // `$$` of what runs in the background is the pid of the shell that has started it.
    let (loops, left) = (stubborn(scene, "leaves"), scene.path("left"));
    run(client, &format!("({loops}) & echo $! > '{}'; wait", left.display())).unwrap();
    ["cleans", "minds-not", "leaves", "left"].map(|file| pid_in(scene, file))
}

#[cfg(unix)]
#[test]
fn kill_server_ends_the_panes() {
    let scene = Scene::new("d-ends");
    let mut daemon = scene.start(&[]);
    let mut client = scene.attach();
    let programs = three_programs(&scene, &mut client);
    assert!(programs.iter().all(|&pid| runs(pid)));
    let from = Instant::now();
    client.kill_server();
    assert_eq!(daemon.ends(), Some(0));
    let took = from.elapsed();
    assert!(scene.path("cleaned").exists(), "it was hung up first");
    assert_eq!(programs.map(runs), [false; 4]);
    assert!(took >= GRACE && took < END, "one wait for all of them: {took:?}");
    assert_eq!(last(&scene).map(|l| l.panes.len()), Some(3), "for --last");
    let log = log(&scene);
    assert!(log[1].ends_with("the daemon has ended") && log.len() == 2, "{log:?}");
    // The next one has nothing to tell of.
    let _daemon = scene.start(&[]);
    assert_eq!(scene.attach().ask(Request::Leftovers), Ok(ReplyBody::Leftovers(vec![])));
}

#[cfg(unix)]
#[test]
fn sigterm_to_the_daemon_saves_last_and_ends_the_panes() {
    for how in [libc::SIGTERM, libc::SIGINT] {
        let scene = Scene::new("d-sigterm");
        let mut daemon = scene.start(&[]);
        let mut client = scene.attach();
        let programs = three_programs(&scene, &mut client);
        // With the view as it is by now.
        let second = client.panes[1].id;
        client.show(second);
        client.ask(Request::Close { pane: 0 }).unwrap_err();
        let folder = layout::dir(&scene.path("config").join("stalldeck"));
        std::fs::remove_dir_all(folder).unwrap();
        let from = Instant::now();
        signal(&mut daemon, how);
        let reason = client.until("its last message", |msg| match msg {
            DaemonMsg::Bye { reason } => Some(reason.clone()),
            _ => None,
        });
        assert_eq!(reason, "the daemon was stopped");
        assert_eq!(daemon.ends(), Some(0));
        assert!(from.elapsed() < END, "{:?}", from.elapsed());
        assert_eq!(programs.map(runs), [false; 4]);
        assert!(scene.path("cleaned").exists());
        assert!(!scene.socket().exists());
        let last = last(&scene).expect("it is saved");
        assert_eq!((last.panes.len(), last.focus), (3, 1));
    }
}

#[cfg(unix)]
#[test]
fn sighup_to_the_daemon_is_ignored() {
    let scene = Scene::new("d-sighup");
    let mut daemon = scene.start(&[]);
    let mut client = scene.attach();
    let before = run(&mut client, "exec sleep 300").unwrap();
    for _ in 0..3 {
        signal(&mut daemon, libc::SIGHUP);
        // Its programs do mind it, as ever.
        let pane = run(&mut client, "exec sleep 300").unwrap();
        let from = Instant::now();
        client.ask(Request::Close { pane: pane.id }).unwrap();
        wait_for("the program to end", || !runs(pane.pid.unwrap()));
        assert!(from.elapsed() < GRACE, "{:?}", from.elapsed());
    }
    assert!(daemon.is_alive() && runs(before.pid.unwrap()));
    assert_eq!(log(&scene).len(), 1);
}

/// Whoever asks for the end, however often and whatever else goes on, it is made once and takes no longer.
#[cfg(unix)]
#[test]
fn many_who_end_the_daemon_end_it_once() {
    let scene = Scene::new("d-end-once");
    let mut daemon = scene.start(&[]);
    let mut clients = [(); 2].map(|()| scene.attach());
    run(&mut clients[0], &stubborn(&scene, "ready")).unwrap();
    let program = pid_in(&scene, "ready");
    // One has not said yet who it is.
    let greets = Conn::connect(scene.socket()).unwrap();
    let from = Instant::now();
    clients.iter().for_each(Client::kill_server);
    signal(&mut daemon, libc::SIGTERM);
    std::thread::sleep(GRACE / 4);
    for how in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        signal(&mut daemon, how);
    }
    assert_eq!(daemon.ends(), Some(0));
    assert!(from.elapsed() < END, "{:?}", from.elapsed());
    drop(greets);
    assert!(!runs(program) && !scene.socket().exists());
    let log = log(&scene);
    let ends = log.iter().filter(|l| l.ends_with("the daemon has ended")).count();
    assert_eq!((ends, log.len()), (1, 2), "{log:?}");
}

/// A program that a test expects to be left running, which is ended with the test, also by a panic.
struct Left {
    pid: u32,
    start: u64,
}

impl Left {
    fn new(pid: u32) -> Left {
        let start = process_start(pid).expect("it runs");
        Left { pid, start }
    }
}

impl Drop for Left {
    fn drop(&mut self) {
        let _ = kill_left_over(self.pid, self.start, process_start);
    }
}

fn left_over(client: &mut Client) -> Vec<Leftover> {
    match client.ask(Request::Leftovers) {
        Ok(ReplyBody::Leftovers(left)) => left,
        other => panic!("{other:?}"),
    }
}

#[cfg(unix)]
#[test]
fn what_a_dead_daemon_left_running_is_told_and_can_be_ended() {
    let scene = Scene::new("d-leftover");
    let mut dead = scene.start(&[]);
    let mut client = scene.attach();
    run(&mut client, "exec sleep 300").unwrap();
    run(&mut client, &stubborn(&scene, "ready")).unwrap();
    let left = Left::new(pid_in(&scene, "ready"));
    let list = scene.path("state").join("stalldeck/panes.json");
    let listed = || std::fs::read_to_string(&list).is_ok_and(|text| text.contains(&left.pid.to_string()));
    wait_for("it to be written down", listed);
    signal(&mut dead, libc::SIGKILL);
    assert_eq!(dead.ends(), None);
    drop(client);

    let mut daemon = scene.start(&[]);
    let mut client = scene.attach();
    let alert = client.until("the alerts so far", |msg| match msg {
        DaemonMsg::Attached { log, .. } => Some(log[0].clone()),
        _ => None,
    });
    assert_eq!(alert.title, "left running");
    let told = format!(
        "a program of a daemon that is gone still runs: {} /bin/sh -c trap",
        left.pid
    );
    assert!(alert.body.starts_with(&told), "{alert:?}");
    assert!(runs(left.pid), "it was only told of");
    assert_eq!(
        last(&scene).map(|l| l.panes.len()),
        Some(2),
        "the deck can be opened again"
    );

    let listed = left_over(&mut client);
    assert_eq!(listed.iter().map(|l| l.pid).collect::<Vec<_>>(), [left.pid]);
    assert!(listed[0].command.starts_with("/bin/sh -c trap"), "{listed:?}");
    // Nobody but those is ended: not the one who asks, nor what the daemon runs itself.
    let own = run(&mut client, "exec sleep 300").unwrap().pid.unwrap();
    let others = [std::process::id(), daemon.pid(), own, 0, 1, u32::MAX];
    let pids = [&others[..], &[left.pid]].concat();
    let ended = client.ask(Request::EndLeftovers { pids });
    let refused = others.map(|pid| (pid, WireLeftoverEnd::Refused));
    let expected = [&refused[..], &[(left.pid, WireLeftoverEnd::Ended)]].concat();
    assert_eq!(ended, Ok(ReplyBody::LeftoversEnded(expected)));
    wait_for("it to end", || !runs(left.pid));
    assert!(runs(own) && daemon.is_alive());
    assert_eq!(left_over(&mut client), []);
    // Another deck that still lists it is not told that it was not ended.
    let again = scene.attach().ask(Request::EndLeftovers { pids: vec![left.pid] });
    let gone = vec![(left.pid, WireLeftoverEnd::Gone)];
    assert_eq!(again, Ok(ReplyBody::LeftoversEnded(gone)));
}

// The deck as the client of the daemon (spec §4.1, "Commands under a running daemon"): the real binary on
// a terminal of the test's own, which starts a daemon when there is none.

/// The panes a client is told of when it attaches.
#[cfg(unix)]
fn panes_of(client: &mut Client) -> Vec<PaneMeta> {
    client.until("the panes", |msg| match msg {
        DaemonMsg::Panes(panes) => Some(panes.clone()),
        _ => None,
    })
}

/// Where `text` first stands on `screen`.
#[cfg(unix)]
fn place_of(screen: &[String], text: &str) -> Option<(usize, usize)> {
    screen
        .iter()
        .enumerate()
        .find_map(|(row, line)| Some((row, line.find(text)?)))
}

/// What a deck printed before it took the screen.
#[cfg(unix)]
fn before_the_screen(deck: &OnTerminal) -> String {
    let printed = String::from_utf8_lossy(&deck.printed()).into_owned();
    let (before, _) = printed.split_once("\x1b[?1049h").expect("it took the screen");
    before.into()
}

/// What a deck printed after it gave the screen back, without the escape sequences.
#[cfg(unix)]
fn after_the_screen(deck: &OnTerminal) -> String {
    let printed = String::from_utf8_lossy(&deck.printed()).into_owned();
    let (_, after) = printed.rsplit_once("\x1b[?1049l").expect("it gave the screen back");
    let (mut said, mut chars) = (String::new(), after.chars());
    while let Some(c) = chars.next() {
        match c {
            // A sequence ends with a letter.
            '\x1b' => drop(chars.by_ref().find(char::is_ascii_alphabetic)),
            c => said.push(c),
        }
    }
    said.trim().into()
}

#[cfg(unix)]
#[test]
fn attach_without_a_daemon_says_so() {
    let scene = Scene::new("d-attach-none");
    let mut deck = OnTerminal::start(scene.deck(&["attach"]));
    assert_eq!(deck.ends(), 1);
    let said = format!(
        "no daemon is running (looked in {}): start one with stalldeck",
        dir_of(&scene)
    );
    let printed = String::from_utf8_lossy(&deck.printed()).into_owned();
    assert!(printed.contains(&said), "{printed}");
    let left = std::fs::read_dir(scene.socket().parent().unwrap()).unwrap().count();
    assert_eq!(left, 0, "it started none, and made nothing there");
}

/// `r` on a lost daemon is no bare `stalldeck` either.
#[cfg(unix)]
#[test]
fn an_attached_deck_starts_no_daemon_when_it_reconnects() {
    let scene = Scene::new("d-reconnect");
    let mut daemon = scene.start(&[]);
    scene.attach().open(&[]);
    let mut deck = scene.on_a_terminal(scene.deck(&["attach"]));
    let ran = scene.run(&["kill-server", "--yes"]);
    assert_eq!(ran.code, Some(0), "{ran:?}");
    assert_eq!(daemon.ends(), Some(0));
    wait_for("the deck to see it", || deck.on_screen("The daemon is gone"));
    deck.types("r");
    wait_for("the answer", || deck.on_screen("no daemon is running"));
    assert!(!scene.socket().exists(), "it started none");
    deck.types("q");
    assert_eq!(deck.ends(), 0);
}

#[cfg(unix)]
#[test]
fn autostart_then_attach() {
    let scene = Scene::new("d-autostart");
    let mut first = scene.on_a_terminal(scene.deck(&["shell=one"]));
    // The shell puts the two halves together: what is typed is not what it answers.
    first.types("echo auto''started\r");
    wait_for("the shell to answer", || first.on_screen("autostarted"));
    let seen = first.screen();
    first.types("\x1dd");
    assert_eq!(first.ends(), 0);
    assert!(first.shows("detached · 1 agent running"));

    // The daemon and the shell go on without it.
    let mut client = scene.attach();
    let daemon = client.pid;
    let panes = panes_of(&mut client);
    let [pane] = &panes[..] else {
        panic!("one pane: {panes:?}");
    };
    let shell = pane.pid.unwrap();
    assert!(runs(daemon) && runs(shell) && !pane.exited, "{pane:?}");
    drop(client);

    let mut second = scene.on_a_terminal(scene.deck(&["attach"]));
    wait_for("the screen as it was", || second.on_screen("autostarted"));
    let shown = second.screen();
    for text in ["echo auto''started", "autostarted", "one"] {
        let place = place_of(&seen, text);
        assert!(place.is_some(), "{text}: {seen:#?}");
        assert_eq!(place_of(&shown, text), place, "{text}: {shown:#?}");
    }
    second.types("\x1dq");
    assert_eq!(second.ends(), 0);

    let ran = scene.run(&["kill-server", "--yes"]);
    assert_eq!((ran.code, ran.out.as_str()), (Some(0), "daemon stopped\n"), "{ran:?}");
    wait_for("all of it to end", || {
        !scene.socket().exists() && !runs(daemon) && !runs(shell)
    });
}

#[cfg(unix)]
#[test]
fn specs_open_panes_in_the_running_daemon() {
    let scene = Scene::new("d-specs");
    let first = scene.on_a_terminal(scene.deck(&["shell=alpha"]));
    let daemon = scene.attach().pid;
    let _second = scene.on_a_terminal(scene.deck(&["shell=bravo"]));
    wait_for("the first deck to have it", || first.on_screen("bravo"));
    assert!(first.on_screen("alpha"), "{:#?}", first.screen());

    let mut client = scene.attach();
    assert_eq!(client.pid, daemon, "the same daemon");
    let names: Vec<_> = panes_of(&mut client).into_iter().map(|p| p.name).collect();
    assert_eq!(names, [Some("alpha".into()), Some("bravo".into())]);
}

#[cfg(unix)]
#[test]
fn a_command_after_the_dashes_runs_in_a_pane_that_ls_tells_of() {
    let scene = Scene::new("d-command");
    let script = "printf 'ran-%s' \"$1\"; exit 7";
    let deck = scene.on_a_terminal(scene.deck(&["--", shell(), "-c", script, "_", "a b"]));
    wait_for("what it prints", || deck.on_screen("ran-a b"));
    wait_for("its exit code", || {
        let ran = scene.run(&["ls"]);
        ran.out.contains("exited (7)") && ran.out.contains(" sh ")
    });
}

/// Writes the configuration file of `scene`.
#[cfg(unix)]
fn configure(scene: &Scene, text: &str) {
    let dir = scene.path("config").join("stalldeck");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.toml"), text).unwrap();
}

#[cfg(unix)]
fn options_of(scene: &Scene) -> DaemonOpts {
    scene.attach().until("what it was started with", |msg| match msg {
        DaemonMsg::Options(options) => Some(options.clone()),
        _ => None,
    })
}

#[cfg(unix)]
#[test]
fn the_configuration_file_is_applied_and_a_flag_beats_it() {
    let scene = Scene::new("d-config");
    configure(&scene, "history = 700\n[chords]\nnew = \"alt+x\"\n");
    let mut deck = scene.on_a_terminal(scene.deck(&["shell"]));
    assert_eq!(options_of(&scene).history, 700, "the daemon has it from the file");
    // The key of the file opens the dialog.
    deck.types("\x1bx");
    wait_for("the dialog", || deck.on_screen("c g x a o s r"));
    deck.types("\x1b");
    wait_for("the dialog to go", || !deck.on_screen("c g x a o s r"));
    deck.types("\x1bq");
    assert_eq!(deck.ends(), 0);

    let said = scene.run(&["config"]);
    assert_eq!(said.code, Some(0), "{said:?}");
    for line in ["history = 700", "new = \"alt+x\"", "theme = \"ember\""] {
        assert!(said.out.contains(line), "{line}: {}", said.out);
    }
    let said = scene.run(&["--history", "900", "config"]);
    assert!(said.out.contains("history = 900"), "{}", said.out);
}

#[cfg(unix)]
#[test]
fn a_wrong_configuration_file_says_its_line_and_the_deck_starts_with_the_defaults() {
    let scene = Scene::new("d-config-wrong");
    configure(&scene, "history = 700\nhistroy = 800\n");
    let said = scene.run(&["config"]);
    assert_eq!(said.code, Some(1), "{said:?}");
    assert!(said.out.contains("config.toml: line 2: "), "{}", said.out);
    assert!(said.out.contains("history = 5000"), "{}", said.out);

    // Not `on_a_terminal`, which waits for the chords: the warning has their row for a while.
    let mut deck = OnTerminal::start(scene.deck(&["shell"]));
    wait_for("the warning before the screen", || deck.shows("config.toml: line 2"));
    wait_for("the question about the keyboard", || deck.shows("\x1b[?u\x1b[c"));
    deck.types("\x1b[?62c");
    wait_for("the warning on the screen", || deck.on_screen("configuration: "));
    assert_eq!(options_of(&scene).history, 5000);
}

/// The agent is in the file and the file does not count: without its line, the refusal would deny the agent.
#[cfg(unix)]
#[test]
fn a_wrong_configuration_file_is_told_also_when_the_command_line_is_refused() {
    let scene = Scene::new("d-config-refused");
    configure(
        &scene,
        "[chords]\nfly = \"alt+f\"\n\n[[agents]]\nname = \"mine\"\ncommand = \"true\"\n",
    );
    let said = scene.run(&["--no-notify", "mine"]);
    assert_eq!(said.code, Some(1), "{said:?}");
    assert!(said.err.contains("config.toml: line 2: "), "{said:?}");
    assert!(said.err.contains("unknown pane `mine`"), "{said:?}");
}

/// The chord would act where the prefix is meant, and what lives only after the prefix would be out of reach.
#[cfg(unix)]
#[test]
fn a_prefix_of_a_flag_that_is_a_chord_of_the_file_is_refused() {
    let scene = Scene::new("d-config-prefix");
    configure(&scene, "[chords]\nhelp = \"ctrl+g\"\ndetach = false\n");
    let said = scene.run(&["--no-notify", "--prefix", "ctrl-g"]);
    assert_eq!(said.code, Some(1), "{said:?}");
    assert!(said.err.contains("Ctrl-G") && said.err.contains("`help`"), "{said:?}");
    let said = scene.run(&["--prefix", "ctrl-g", "config"]);
    assert_eq!(said.code, Some(1), "{said:?}");
    assert!(said.out.contains("Ctrl-G") && said.out.contains("`help`"), "{said:?}");
    let said = scene.run(&["--prefix", "ctrl-b", "config"]);
    assert_eq!(said.code, Some(0), "{said:?}");
}

#[cfg(unix)]
#[test]
fn autostart_forwards_the_start_up_flags() {
    let scene = Scene::new("d-flags");
    let _first = scene.on_a_terminal(scene.deck(&["--history", "500", "--interval", "300", "shell"]));
    let mut client = scene.attach();
    let options = client.until("what it was started with", |msg| match msg {
        DaemonMsg::Options(options) => Some(options.clone()),
        _ => None,
    });
    let expected = DaemonOpts {
        home: Some(scene.path("home").display().to_string()),
        interval_ms: 300,
        history: 500,
        notify: false,
    };
    assert_eq!(options, expected);
    drop(client);

    // `--no-notify`, `--home` and the interval of this one say what the daemon has.
    let mut second = scene.on_a_terminal(scene.deck(&["--history", "900", "--interval", "300"]));
    let said = before_the_screen(&second);
    assert_eq!(said.lines().count(), 1, "one line: {said:?}");
    assert!(said.contains("--history ignored"), "{said:?}");
    for same in ["--interval", "--home", "--no-notify"] {
        assert!(!said.contains(same), "{same} does not differ: {said:?}");
    }
    // It is in the log too, for who did not see it go by.
    second.types("\x1d!");
    wait_for("the log", || second.on_screen("start-up flags  --history ignored"));

    // A flag that was not typed is not compared, whatever the daemon has: here nothing is said.
    let third = scene.on_a_terminal(scene.deck(&[]));
    assert_eq!(before_the_screen(&third), "");
}

#[cfg(unix)]
#[test]
fn last_is_refused_while_panes_are_open() {
    let scene = Scene::new("d-refused");
    let _daemon = scene.start(&[]);
    let mut client = scene.attach();
    let pane = client.open(&[]);
    let saved = Layout {
        version: layout::VERSION,
        panes: vec![],
        focus: 0,
        grid: false,
        sidebar: true,
    };
    let layouts = layout::dir(&scene.path("config").join("stalldeck"));
    layout::save(&layouts, "work", &saved).unwrap();

    let refusal = "a daemon is running with 1 pane: attach with stalldeck, or kill-server first";
    let asked: [&[&str]; 4] = [
        &["--last"],
        &["--last", "--resume"],
        &["-l", "work", "shell=more"],
        // Nobody need look for it: there is no room for a layout.
        &["--layout", "none-such"],
    ];
    for args in asked {
        let mut deck = OnTerminal::start(scene.deck(args));
        assert_eq!(deck.ends(), 1, "{args:?}");
        let printed = String::from_utf8_lossy(&deck.printed()).into_owned();
        assert!(printed.contains(refusal), "{args:?}: {printed}");
    }
    let mut after = scene.attach();
    let panes: Vec<_> = panes_of(&mut after).into_iter().map(|p| p.id).collect();
    assert_eq!(panes, [pane], "nothing was changed");
}

#[cfg(unix)]
#[test]
fn a_layout_opens_in_an_empty_daemon() {
    let scene = Scene::new("d-layout");
    let layouts = layout::dir(&scene.path("config").join("stalldeck"));
    std::fs::create_dir_all(&layouts).unwrap();
    // As v2 wrote it.
    let temp = std::env::temp_dir().display().to_string();
    let pane =
        |name: &str, cwd: &str| format!(r#"{{ "kind": "shell", "cwd": "{cwd}", "name": "{name}", "session": null }}"#);
    let panes = [
        pane("left", &temp),
        pane("gone", "/no/such/folder"),
        pane("right", &temp),
    ];
    let saved = format!(
        r#"{{ "version": 1, "panes": [{}], "focus": 2, "grid": true, "sidebar": false }}"#,
        panes.join(", ")
    );
    std::fs::write(layouts.join("work.json"), saved).unwrap();

    // The daemon is not there: it is started for the layout.
    let _deck = scene.on_a_terminal(scene.deck(&["-l", "work"]));
    let mut client = scene.attach();
    let (ui, log) = client.until("what there is", |msg| match msg {
        DaemonMsg::Attached { ui, log, .. } => Some((*ui, log.clone())),
        _ => None,
    });
    let panes = panes_of(&mut client);
    let names: Vec<_> = panes.iter().map(|p| p.name.clone().unwrap_or_default()).collect();
    assert_eq!(names, ["left", "right"]);
    assert_eq!((ui.focus, ui.grid, ui.sidebar), (Some(panes[1].id), true, false));
    let skipped = log.iter().find(|entry| entry.title == "layout work");
    let skipped = skipped.unwrap_or_else(|| panic!("no alert: {log:?}"));
    assert!(skipped.body.starts_with("shell skipped: "), "{skipped:?}");
}

/// A pane whose program has ended stays, and is not one of those that are running.
#[cfg(unix)]
#[test]
fn detaching_counts_only_the_panes_whose_program_runs() {
    let scene = Scene::new("d-count");
    let _daemon = scene.start(&[]);
    let mut client = scene.attach();
    let go = scene.path("go");
    std::fs::write(&go, "").unwrap();
    let ends_at_once = run(&mut client, "exit 0").unwrap().id;
    let waits = run(
        &mut client,
        // For a minute at most, should the test be killed and `go` stay.
        &format!(
            "i=0; while [ -e '{}' ] && [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done",
            go.display()
        ),
    );
    let ends_later = waits.unwrap().id;
    let mut ended = |pane: PaneId| {
        while !meta(&client, pane).exited {
            client.until("its end", |msg| matches!(msg, DaemonMsg::Panes(_)).then_some(()));
        }
    };
    let said_at_detach = || {
        let mut deck = scene.on_a_terminal(scene.deck(&["attach"]));
        deck.types("\x1dd");
        assert_eq!(deck.ends(), 0);
        after_the_screen(&deck)
    };
    ended(ends_at_once);
    assert_eq!(said_at_detach(), "detached · 1 agent running");
    std::fs::remove_file(&go).unwrap();
    ended(ends_later);
    assert_eq!(said_at_detach(), "detached");
}

/// A claude that has cost something: it writes what stalldeck reads of one, and waits while the folders of
/// `scene` are there, for two minutes at most. It starts nothing and reads nothing of the user's.
#[cfg(all(unix, stalltop))]
fn costly_claude(scene: &Scene) -> std::path::PathBuf {
    let bin = scene.path("bin");
    std::fs::create_dir(&bin).unwrap();
    let claude = scene.path("home").join(".claude");
    let (claude, folders) = (claude.display(), scene.path("").display().to_string());
    let session = "3f0a9a4e-5b7c-4d1e-9f2a-000000000001";
    let body = format!(
        r#"mkdir -p '{claude}/sessions' '{claude}/projects/-test'
stamp=$(date -u +%Y-%m-%dT%H:%M:%S.000Z)
printf '{{"type":"assistant","timestamp":"%s","requestId":"r1","message":{{"id":"m1","model":"claude-sonnet-5","usage":{{"input_tokens":200000,"output_tokens":10000}}}}}}\n' "$stamp" \
    > '{claude}/projects/-test/{session}.jsonl'
printf '{{"pid":%s,"sessionId":"{session}","cwd":"%s","startedAt":%s000,"status":"busy"}}' "$$" "$PWD" "$(date +%s)" \
    > "{claude}/sessions/$$.json"
i=0; while [ -d '{folders}' ] && [ $i -lt 1200 ]; do sleep 0.1; i=$((i+1)); done
"#
    );
    common::write_program(&bin.join("claude"), &body);
    bin
}

#[cfg(all(unix, stalltop))]
#[test]
fn summary_prints_the_ledger_at_detach() {
    let scene = Scene::new("d-summary");
    let bin = costly_claude(&scene);
    // Nothing of the user's is on it: the only claude there is the test's.
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let deck = |args: &[&str]| {
        let mut cmd = scene.deck(args);
        cmd.env("PATH", &path);
        scene.on_a_terminal(cmd)
    };
    let mut first = deck(&["--interval", "200", "--summary", "claude"]);
    // 200 000 tokens in and 10 000 out, at $2 and $10 a million.
    wait_for("the cost", || first.on_screen("$0.50"));
    first.types("\x1dd");
    assert_eq!(first.ends(), 0);
    let said = after_the_screen(&first);
    assert!(said.contains("cost by session"), "{said}");
    assert!(said.contains("$0.50"), "{said}");
    assert!(said.ends_with("detached · 1 agent running"), "{said}");

    let mut second = deck(&[]);
    wait_for("the cost again", || second.on_screen("$0.50"));
    second.types("\x1dd");
    assert_eq!(second.ends(), 0);
    assert_eq!(after_the_screen(&second), "detached · 1 agent running");
}

/// What a daemon that was killed left behind, a new deck lists on `Ctrl-] K` and ends after a `y`.
#[cfg(unix)]
#[test]
fn ctrl_bracket_k_lists_what_a_dead_daemon_left_and_ends_it_after_a_yes() {
    let scene = Scene::new("d-k");
    let mut dead = scene.start(&[]);
    let mut client = scene.attach();
    // What it has started does not mind the hang-up either.
    let (loops, started) = (stubborn(&scene, "ready"), scene.path("started"));
    let line = format!("trap '' HUP; ({loops}) & echo $! > '{}'; wait", started.display());
    run(&mut client, &line).unwrap();
    let left = Left::new(pid_in(&scene, "ready"));
    let child = pid_in(&scene, "started");
    let list = scene.path("state").join("stalldeck/panes.json");
    let listed = || std::fs::read_to_string(&list).is_ok_and(|text| text.contains(&left.pid.to_string()));
    wait_for("it to be written down", listed);
    signal(&mut dead, libc::SIGKILL);
    assert_eq!(dead.ends(), None);
    drop(client);

    // The deck starts the next daemon, which looks at what the dead one had.
    let mut deck = scene.on_a_terminal(scene.deck(&[]));
    deck.types("\x1dK");
    let line = format!("{}  /bin/sh -c trap", left.pid);
    wait_for("it to be listed", || deck.on_screen(&line));
    assert!(runs(left.pid) && runs(child), "it was only listed");
    deck.types("y");
    wait_for("it and what it started to end", || !runs(left.pid) && !runs(child));
    let outcome = format!("{}  ended", left.pid);
    wait_for("what became of it", || deck.on_screen(&outcome));
    // Closed by any key, after which there is nothing left to list.
    deck.types("x");
    deck.types("\x1dK");
    wait_for("the answer", || deck.on_screen("no program is left running"));
    deck.types("\x1dd");
    assert_eq!(deck.ends(), 0);
}
