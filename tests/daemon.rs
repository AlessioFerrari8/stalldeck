//! The daemon as a process of its own: started, found, listed and ended with the real binary, each
//! test at an endpoint and in folders of its own.

mod common;

use common::{Scene, script, wait_for};
use stalldeck::proto::{ClientMsg, DaemonMsg, DaemonOpts, Request, write_frame};
use stalldeck::runtime::{self, Connected, Place, StartLimits, autostart};
use stalldeck::transport::Conn;
use std::path::Path;
use std::process::Command;
use std::sync::Barrier;
use std::time::{Duration, Instant};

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
        assert_eq!(client.ask(Request::RecentDirs).err(), None, "{what}: it still serves");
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
        let log = log(&scene);
        assert_eq!(log.len(), 1, "round {round}: {log:?}");
        assert!(log[0].ends_with("the daemon listens"), "round {round}: {log:?}");
    }
}

#[cfg(unix)]
#[test]
fn a_second_starter_never_removes_a_live_socket() {
    use std::os::unix::fs::MetadataExt;
    let scene = Scene::new("d-second");
    let daemon = scene.start(&[]);
    let inode = || std::fs::metadata(scene.socket()).unwrap().ino();
    let before = inode();
    let second = autostart(&place(&scene), &mut nothing(&scene), patient()).unwrap();
    assert!(!second.started);
    // The daemon leaves with it.
    let client = common::Client::over(second.conn);
    assert_eq!(client.pid, daemon.pid());
    assert_eq!(inode(), before);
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

    let started = autostart(&place, &mut told(scene.daemon(&[])), patient()).unwrap();
    assert!(started.started);
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["daemon.lock", "daemon.pid", "sock"]);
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
    let gone = format!("a daemon is running but its socket is gone ({})", dir_of(&scene));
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
    assert_eq!(seconds, [5, 2, 3]);
}

#[test]
fn a_daemon_that_does_not_come_up_is_an_error() {
    let scene = Scene::new("d-fails");
    let place = place(&scene);
    let limits = StartLimits {
        listen: Duration::from_millis(200),
        ..patient()
    };
    let start = |mut cmd: Command| autostart(&place, &mut cmd, limits).unwrap_err().to_string();
    let cannot = start(nothing(&scene));
    assert!(cannot.contains("cannot start a daemon"), "{cannot}");
    // It ends at once, which is not waited for.
    let ended = start(scene.stalldeck(&["__daemon", "--interval", "none"]));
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
