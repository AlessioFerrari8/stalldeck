#![allow(dead_code)]
// Every integration test file includes this with `mod common;` and uses a different part of
// it, and an unused function would fail `clippy -D warnings`.

//! What the integration tests need from the system. The library's own is
//! `platform::testing`, which only its unit tests can see.

use stalldeck::proto::{
    ClientMsg, DaemonMsg, Depth, FRAME_MAX, HandshakeAnswer, Hello, PROTO_MAJOR, PROTO_MINOR, PaneId, PaneMeta,
    ReplyBody, Request, TermCaps, UiState, WireKind, decode, read_frame, write_frame,
};
use stalldeck::transport::Conn;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel, sync_channel};
use std::time::{Duration, Instant};

pub fn shell() -> &'static str {
    if cfg!(windows) { "cmd.exe" } else { "/bin/sh" }
}

/// The program and arguments that run a test's script: `unix`, or `windows` on Windows, where
/// there is `None` for a test that has no twin and so returns early.
pub fn script(unix: &str, windows: Option<&str>) -> Option<(String, Vec<String>)> {
    let (flags, script): (&[&str], &str) = if cfg!(windows) {
        (&["/d", "/c"], windows?)
    } else {
        (&["-c"], unix)
    };
    let args = flags.iter().copied().chain([script]).map(String::from).collect();
    Some((shell().into(), args))
}

/// As [`script`], for what only bash does. `None` on Windows.
pub fn bash(script: &str) -> Option<(String, Vec<String>)> {
    (!cfg!(windows)).then(|| ("/bin/bash".into(), vec!["-c".into(), script.into()]))
}

/// A directory under the system's temporary one, removed with what is in it on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    /// An empty one, unique to this process and call; `tag` says whose it is.
    pub fn new(tag: &str) -> TempDir {
        TempDir::new_in(&std::env::temp_dir(), tag)
    }

    /// As [`TempDir::new`], under `base`.
    pub fn new_in(base: &Path, tag: &str) -> TempDir {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("stalldeck-{tag}-{}-{n}", std::process::id()));
        // Left over by an earlier process of the same id that did not get to drop it.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).expect("a temporary directory");
        TempDir(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Where a test's daemon listens: a path no other test has, in a directory of its own that
/// goes away with it.
pub struct Endpoint {
    path: PathBuf,
    _dir: TempDir,
}

impl Endpoint {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// A free [`Endpoint`] in a private (`0700`) directory. Its path is shorter than 90 bytes, so
/// that it can be bound on macOS too, whose temporary directory has a long name.
pub fn endpoint() -> Endpoint {
    // What is added to the base is at most 38 bytes for a six-digit count.
    let base = Some(std::env::temp_dir())
        .filter(|base| base.as_os_str().len() <= 50)
        .unwrap_or_else(|| "/tmp".into());
    let dir = TempDir::new_in(&base, "ep");
    let private = dir.path().join("r");
    stalldeck::runtime::ensure_dir(&private).expect("a private directory");
    Endpoint {
        path: private.join(stalldeck::runtime::SOCKET),
        _dir: dir,
    }
}

/// How long something that must happen may take on a loaded machine.
pub const SOON: Duration = Duration::from_secs(15);

pub fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + SOON;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The processor time process `pid` has used so far, all its threads together. `None` where the
/// system has no `/proc`.
pub fn cpu_time(pid: u32) -> Option<Duration> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The program's name is in parentheses and can hold spaces and parentheses itself. After it come
    // the fields from the third on, of which the 14th and 15th are wanted.
    let fields: Vec<&str> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    let ticks = fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
    // `USER_HZ`, which is 100 on every processor Rust's standard library runs on.
    Some(Duration::from_millis(ticks * 10))
}

/// The memory process `pid` has resident now, in bytes. `None` where the system has no `/proc`.
pub fn current_rss(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kib * 1024)
}

/// What the real binary finds when a test runs it: an endpoint and folders of the test's own, so that
/// it never sees the user's. The daemon at that endpoint is ended when this goes, whoever started it.
pub struct Scene {
    endpoint: Endpoint,
    base: TempDir,
}

/// What a run of the binary came to.
#[derive(Debug)]
pub struct Ran {
    pub code: Option<i32>,
    pub out: String,
    pub err: String,
}

impl Scene {
    pub fn new(tag: &str) -> Scene {
        let base = TempDir::new(tag);
        for dir in ["home", "config", "state"] {
            std::fs::create_dir(base.path().join(dir)).unwrap();
        }
        stalldeck::runtime::ensure_dir(&base.path().join("run")).unwrap();
        Scene {
            endpoint: endpoint(),
            base,
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.base.path().join(name)
    }

    pub fn socket(&self) -> &Path {
        self.endpoint.path()
    }

    /// The daemon's log.
    pub fn log(&self) -> PathBuf {
        self.path("state").join("stalldeck/daemon.log")
    }

    /// The binary, to be run with `args`.
    pub fn stalldeck(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_stalldeck"));
        cmd.args(args)
            .env("STALLDECK_SOCKET", self.socket())
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("XDG_RUNTIME_DIR", self.path("run"))
            .env("HOME", self.path("home"))
            .env("SHELL", shell())
            .env_remove("STALLDECK_LIMITS_DIR")
            .env_remove("ENV")
            .stdin(Stdio::null());
        cmd
    }

    /// The daemon as a client would start it, which reads an empty home and notifies nobody.
    pub fn daemon(&self, flags: &[&str]) -> Command {
        let mut cmd = self.stalldeck(&["__daemon", "--no-notify", "--home"]);
        cmd.arg(self.path("home")).args(flags);
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
        cmd
    }

    /// Runs `cmd` to its end, with `input` typed.
    pub fn output(&self, mut cmd: Command, input: &str) -> Ran {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // It may end without reading it.
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        let (tell, told) = channel();
        std::thread::spawn(move || tell.send(child.wait_with_output()));
        let ran = told.recv_timeout(2 * SOON).expect("the command ends").unwrap();
        let text = |bytes: Vec<u8>| String::from_utf8(bytes).unwrap();
        Ran {
            code: ran.status.code(),
            out: text(ran.stdout),
            err: text(ran.stderr),
        }
    }

    pub fn run(&self, args: &[&str]) -> Ran {
        self.output(self.stalldeck(args), "")
    }

    /// Starts a daemon and waits until it listens.
    pub fn start(&self, flags: &[&str]) -> Daemon<'_> {
        self.start_as(self.daemon(flags))
    }

    pub fn start_as(&self, mut cmd: Command) -> Daemon<'_> {
        let child = cmd.spawn().unwrap();
        let daemon = Daemon { scene: self, child };
        wait_for("the daemon to listen", || Conn::connect(self.socket()).is_ok());
        daemon
    }

    pub fn attach(&self) -> Client {
        Client::over(Conn::connect(self.socket()).unwrap())
    }

    fn kill_server(&self) {
        drop(self.guard(self.socket()));
    }

    /// Has the daemon at `socket` be ended when the answer goes, also by a panic. For one at another
    /// place than the scene's own, which needs none.
    pub fn guard(&self, socket: &Path) -> Guard<'_> {
        Guard {
            scene: self,
            socket: socket.to_path_buf(),
        }
    }
}

impl Drop for Scene {
    fn drop(&mut self) {
        self.kill_server();
    }
}

/// See [`Scene::guard`].
pub struct Guard<'a> {
    scene: &'a Scene,
    socket: PathBuf,
}

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        if self.socket.exists() {
            let mut cmd = self.scene.stalldeck(&["kill-server", "--yes", "--socket"]);
            cmd.arg(&self.socket);
            self.scene.output(cmd, "");
        }
    }
}

/// A daemon that is a child of the test and is ended with it.
pub struct Daemon<'a> {
    scene: &'a Scene,
    child: Child,
}

impl Daemon<'_> {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn is_alive(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// Waits until it has ended by itself. The exit code.
    pub fn ends(&mut self) -> Option<i32> {
        wait_for("the daemon to end", || !self.is_alive());
        self.child.wait().unwrap().code()
    }
}

impl Drop for Daemon<'_> {
    fn drop(&mut self) {
        if self.child.try_wait().is_ok_and(|ended| ended.is_none()) {
            self.scene.kill_server();
            let deadline = Instant::now() + SOON;
            while self.child.try_wait().is_ok_and(|ended| ended.is_none()) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // For one that cannot be reached any more. It does nothing to one that has ended.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A client that speaks the protocol. It reads only when it is asked for the next message, but for one
/// that is read ahead.
pub struct Client {
    conn: Conn,
    inbox: Receiver<DaemonMsg>,
    /// The daemon's process.
    pub pid: u32,
    asked: u32,
    /// The last list it read.
    pub panes: Vec<PaneMeta>,
    /// The text of each row, by pane.
    pictures: HashMap<PaneId, Vec<String>>,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.conn.interrupt();
    }
}

/// The first message of a client.
pub fn hello() -> Hello {
    Hello {
        proto: PROTO_MAJOR,
        minor: PROTO_MINOR,
        client: env!("CARGO_PKG_VERSION").into(),
        term: TermCaps {
            depth: Depth::True,
            ink: (255, 255, 255),
            background: (0, 0, 0),
        },
    }
}

impl Client {
    /// Says hello on `conn` and is welcomed.
    pub fn over(conn: Conn) -> Client {
        write_frame(&conn, &hello()).unwrap();
        let (tell, inbox) = sync_channel(0);
        let (welcome, welcomed) = channel();
        let reader = conn.clone();
        std::thread::spawn(move || {
            let answer = read_frame(&reader, FRAME_MAX).and_then(|body| decode::<HandshakeAnswer>(&body));
            let _ = welcome.send(answer);
            while let Ok(body) = read_frame(&reader, FRAME_MAX) {
                if tell.send(decode(&body).expect("a message")).is_err() {
                    return;
                }
            }
        });
        let pid = match welcomed.recv_timeout(SOON).expect("an answer") {
            Ok(HandshakeAnswer::Welcome { pid, .. }) => pid,
            other => panic!("not welcomed: {other:?}"),
        };
        Client {
            conn,
            inbox,
            pid,
            asked: 0,
            panes: Vec::new(),
            pictures: HashMap::new(),
        }
    }

    pub fn send(&self, msg: &ClientMsg) {
        write_frame(&self.conn, msg).unwrap();
    }

    /// The next message, or `None` when the daemon has closed the connection.
    pub fn recv(&mut self) -> Option<DaemonMsg> {
        let got = self.recv_within(SOON);
        assert_ne!(got, Err(RecvTimeoutError::Timeout), "nothing came");
        got.ok()
    }

    /// The next message, if it comes within `limit`.
    pub fn recv_within(&mut self, limit: Duration) -> Result<DaemonMsg, RecvTimeoutError> {
        let msg = self.inbox.recv_timeout(limit)?;
        match &msg {
            DaemonMsg::Panes(panes) => self.panes = panes.clone(),
            DaemonMsg::Frame(frame) => {
                let rows = self.pictures.entry(frame.pane).or_default();
                rows.resize(usize::from(frame.rows), String::new());
                for (y, row) in &frame.lines {
                    let text: String = row.runs.iter().map(|r| r.text.as_str()).collect();
                    rows[usize::from(*y)] = text.trim_end().into();
                }
            }
            _ => {}
        }
        Ok(msg)
    }

    /// Reads until `pick` finds what it looks for.
    pub fn until<T>(&mut self, what: &str, mut pick: impl FnMut(&DaemonMsg) -> Option<T>) -> T {
        let end = Instant::now() + SOON;
        while Instant::now() < end {
            let msg = self.recv().unwrap_or_else(|| panic!("closed before {what}"));
            if let Some(found) = pick(&msg) {
                return found;
            }
        }
        panic!("timed out waiting for {what}");
    }

    /// Sends a request and reads until its answer.
    pub fn ask(&mut self, req: Request) -> Result<ReplyBody, String> {
        self.asked += 1;
        let asked = self.asked;
        self.send(&ClientMsg::Req { id: asked, req });
        self.until("the answer", |msg| match msg {
            DaemonMsg::Reply { id, result } if *id == asked => Some(result.clone()),
            _ => None,
        })
    }

    /// Has the daemon end, without waiting for it.
    pub fn kill_server(&self) {
        let req = Request::KillServer;
        self.send(&ClientMsg::Req { id: u32::MAX, req });
    }

    /// Opens a shell pane of 24 rows and 80 columns whose shell gets `args`.
    pub fn open(&mut self, args: &[&str]) -> PaneId {
        let opened = self.ask(Request::NewPane {
            kind: WireKind::Shell,
            cwd: std::env::temp_dir().to_str().unwrap().into(),
            name: None,
            args: args.iter().map(|a| a.to_string()).collect(),
            env: vec![],
            size: (24, 80),
        });
        match opened {
            Ok(ReplyBody::Pane(pane)) => pane,
            other => panic!("no pane: {other:?}"),
        }
    }

    /// Has the daemon send the pictures of `pane`.
    pub fn show(&self, pane: PaneId) {
        self.show_as(pane, 24, 80);
    }

    /// As [`Client::show`], with `rows` and `cols` for the pane.
    pub fn show_as(&self, pane: PaneId, rows: u16, cols: u16) {
        let ui = UiState {
            focus: Some(pane),
            grid: false,
            sidebar: true,
        };
        let panes = vec![(pane, rows, cols)];
        self.send(&ClientMsg::View { panes, ui });
    }

    /// Reads until the picture of `pane` is as `done` wants it.
    pub fn picture_until(&mut self, pane: PaneId, what: &str, mut done: impl FnMut(&[String]) -> bool) {
        while !self.pictures.get(&pane).is_some_and(|rows| done(rows)) {
            self.until(what, |msg| {
                matches!(msg, DaemonMsg::Frame(f) if f.pane == pane).then_some(())
            });
        }
    }
}
