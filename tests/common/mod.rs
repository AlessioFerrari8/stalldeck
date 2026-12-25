#![allow(dead_code)]
// Every integration test file includes this with `mod common;` and uses a different part of
// it, and an unused function would fail `clippy -D warnings`.

//! What the integration tests need from the system. The library's own is
//! `platform::testing`, which only its unit tests can see.

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use stalldeck::client::{Effect, End, Incoming, Link, Opened, Remote};
use stalldeck::emu::Emulator;
use stalldeck::frame::Row;
use stalldeck::proto::{
    ClientMsg, DaemonMsg, Depth, PaneId, PaneMeta, ReplyBody, Request, TermCaps, UiState, WireKind,
};
use stalldeck::runtime::{Place, SOCKET, lock};
use stalldeck::transport::Conn;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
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

/// What the user of a test may have set and the binary would mind.
const UNSET: [&str; 8] = [
    "STALLDECK_CLAUDE_TAP",
    "STALLDECK_LIMITS_DIR",
    "STALLDECK_THEME",
    "CLAUDE_CONFIG_DIR",
    "COLORTERM",
    "ENV",
    "NO_COLOR",
    "VIRTUAL_ENV",
];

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
        cmd.args(args).envs(self.env()).stdin(Stdio::null());
        for name in UNSET {
            cmd.env_remove(name);
        }
        cmd
    }

    fn env(&self) -> [(&'static str, PathBuf); 6] {
        [
            ("STALLDECK_SOCKET", self.socket().to_path_buf()),
            ("XDG_CONFIG_HOME", self.path("config")),
            ("XDG_STATE_HOME", self.path("state")),
            ("XDG_RUNTIME_DIR", self.path("run")),
            ("HOME", self.path("home")),
            ("SHELL", shell().into()),
        ]
    }

    /// The deck, to be started with [`Scene::on_a_terminal`]. It reads an empty home, and it and the daemon
    /// it starts notify nobody.
    pub fn deck(&self, args: &[&str]) -> CommandBuilder {
        self.deck_at_home(&self.path("home"), args)
    }

    /// As [`Scene::deck`], reading the agents' data in `home`.
    pub fn deck_at_home(&self, home: &Path, args: &[&str]) -> CommandBuilder {
        self.deck_that(&["--no-bell"], home, args)
    }

    /// As [`Scene::deck`], which rings the bell unless `args` say otherwise.
    pub fn deck_with_a_bell(&self, args: &[&str]) -> CommandBuilder {
        self.deck_that(&[], &self.path("home"), args)
    }

    fn deck_that(&self, flags: &[&str], home: &Path, args: &[&str]) -> CommandBuilder {
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_stalldeck"));
        cmd.args(flags);
        cmd.args(["--no-notify", "--home"]);
        cmd.arg(home);
        cmd.args(args);
        cmd.cwd(self.base.path());
        for (name, value) in self.env() {
            cmd.env(name, value);
        }
        cmd.env("TERM", "xterm-256color");
        for name in UNSET {
            cmd.env_remove(name);
        }
        cmd
    }

    /// Runs `cmd` on a terminal of its own, and returns when it has drawn its first frame.
    pub fn on_a_terminal(&self, cmd: CommandBuilder) -> OnTerminal {
        let mut deck = OnTerminal::start(cmd);
        // The deck asks which keys the terminal tells apart (`CSI ? u`), and then what it is, which is all that
        // one without the kitty protocol answers. Left without an answer it waits some seconds.
        wait_for("the question about the keyboard", || deck.shows("\x1b[?u\x1b[c"));
        deck.types("\x1b[?62c");
        // The last row, which a frame ends with: the focused pane may have ended by then.
        wait_for("the first frame", || deck.shows("Alt+Q") || deck.shows("Exited"));
        deck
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
        let child = {
            let _nobody_opens = OPENING.lock().unwrap_or_else(PoisonError::into_inner);
            cmd.spawn().unwrap()
        };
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
        // A daemon that leaves by itself removes its socket first and writes its last files after that, which
        // would bring back folders that are about to be removed. It holds its lock until it is gone.
        if let Ok(place) = Place::find(&|_| None, Some(&self.socket)) {
            let _ = lock(&place.pid_file(), SOON);
        }
    }
}

/// The real client on a terminal, which is closed and the client killed when this goes. What it printed is
/// read all the time, or it would stand still on a full terminal.
pub struct OnTerminal {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Option<Box<dyn MasterPty + Send>>,
    keys: Option<Box<dyn Write + Send>>,
    printed: Arc<Mutex<Vec<u8>>>,
    closing: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

const SIZE: PtySize = PtySize {
    rows: 30,
    cols: 100,
    pixel_width: 0,
    pixel_height: 0,
};

/// Held while a terminal is opened, and while a daemon is started. A new terminal is kept from the programs
/// started later only a moment after it is there: a daemon that another test starts in between would have it
/// open to its end.
static OPENING: Mutex<()> = Mutex::new(());

impl OnTerminal {
    pub fn start(cmd: CommandBuilder) -> OnTerminal {
        let pty = {
            let _nobody_starts = OPENING.lock().unwrap_or_else(PoisonError::into_inner);
            native_pty_system().openpty(SIZE).unwrap()
        };
        let child = pty.slave.spawn_command(cmd).unwrap();
        drop(pty.slave);
        let (printed, closing) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicBool::new(false)));
        let mut output = pty.master.try_clone_reader().unwrap();
        let (sink, over) = (printed.clone(), closing.clone());
        let reader = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = output.read(&mut buf) {
                sink.lock().unwrap().extend_from_slice(&buf[..n]);
                if over.load(Ordering::Relaxed) {
                    break;
                }
            }
        });
        OnTerminal {
            child,
            keys: Some(pty.master.take_writer().unwrap()),
            master: Some(pty.master),
            printed,
            closing,
            reader: Some(reader),
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.process_id().unwrap()
    }

    pub fn printed(&self) -> Vec<u8> {
        self.printed.lock().unwrap().clone()
    }

    /// Whether `text` was printed in one piece. Only what is new on the screen is printed, so it is best a
    /// word that stands nowhere else.
    pub fn shows(&self, text: &str) -> bool {
        has(&self.printed.lock().unwrap(), text.as_bytes())
    }

    /// The rows of the screen as they are now, as a person reads them, however they were printed. For a
    /// terminal that nobody has resized.
    pub fn screen(&self) -> Vec<String> {
        let mut terminal = Emulator::new(SIZE.rows, SIZE.cols, 0);
        terminal.feed(&self.printed());
        (0..usize::from(SIZE.rows)).map(|row| terminal.line_text(row)).collect()
    }

    /// Whether `text` stands in one of the rows of the screen.
    pub fn on_screen(&self, text: &str) -> bool {
        self.screen().iter().any(|row| row.contains(text))
    }

    pub fn types(&mut self, text: &str) {
        self.keys.as_mut().unwrap().write_all(text.as_bytes()).unwrap();
    }

    pub fn resize(&self, rows: u16, cols: u16) {
        let size = PtySize { rows, cols, ..SIZE };
        self.master.as_ref().unwrap().resize(size).unwrap();
    }

    /// Closes the terminal under the client, as a window that is closed.
    pub fn close(&mut self) {
        // It hangs up when nobody has it open any more, the reader included, which waits for output: a
        // new size has the client draw.
        self.closing.store(true, Ordering::Relaxed);
        self.resize(20, 70);
        self.reader.take().unwrap().join().unwrap();
        self.keys = None;
        self.master = None;
    }

    /// Waits until the client has ended by itself and all it printed is read. The exit code.
    pub fn ends(&mut self) -> u32 {
        let mut code = None;
        wait_for("the client to end", || {
            code = self.child.try_wait().unwrap();
            code.is_some()
        });
        if let Some(reader) = self.reader.take() {
            wait_for("the end of the output", || reader.is_finished());
        }
        code.unwrap().exit_code()
    }
}

impl Drop for OnTerminal {
    fn drop(&mut self) {
        if self.child.try_wait().is_ok_and(|ended| ended.is_none()) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

pub fn has(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Whether there is a process `pid`, one that has ended and that nobody has asked about not included.
#[cfg(unix)]
pub fn is_alive(pid: u32) -> bool {
    let ps = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let state = String::from_utf8_lossy(&ps.stdout);
    !state.trim().is_empty() && !state.trim().starts_with('Z')
}

/// Makes `path` a program for this user: a shell script with this `body`.
#[cfg(unix)]
pub fn write_program(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}")).unwrap();
    let made = Command::new("chmod").arg("755").arg(path).status().unwrap();
    assert!(made.success());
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

/// The real client's link and mirror, with what a test asks of them. It reads a few messages ahead of
/// those the test takes.
pub struct Client {
    link: Link,
    remote: Remote,
    /// Whether the end has been read.
    over: bool,
    /// The daemon's process.
    pub pid: u32,
    /// The last list it read.
    pub panes: Vec<PaneMeta>,
}

pub const TERM: TermCaps = TermCaps {
    depth: Depth::True,
    ink: (255, 255, 255),
    background: (0, 0, 0),
};

impl Client {
    /// Says hello on `conn` and is welcomed.
    pub fn over(conn: Conn) -> Client {
        // The path is for messages to a user.
        match Link::open(conn, Path::new(SOCKET), TERM, SOON, Arc::default()).unwrap() {
            Opened::Attached(link) => Client {
                pid: link.pid,
                link,
                remote: Remote::new(),
                over: false,
                panes: Vec::new(),
            },
            Opened::Leaving(_) => panic!("not welcomed: it is leaving"),
        }
    }

    pub fn send(&self, msg: &ClientMsg) {
        self.link.send(msg.clone()).unwrap();
    }

    /// The next message, or `None` when the daemon has closed the connection.
    pub fn recv(&mut self) -> Option<DaemonMsg> {
        let got = self.recv_within(SOON);
        assert_ne!(got, Err(RecvTimeoutError::Timeout), "nothing came");
        got.ok()
    }

    /// The next message, if it comes within `limit`.
    pub fn recv_within(&mut self, limit: Duration) -> Result<DaemonMsg, RecvTimeoutError> {
        if self.over {
            return Err(RecvTimeoutError::Disconnected);
        }
        let msg = match self.link.recv(limit).ok_or(RecvTimeoutError::Timeout)? {
            Incoming::Msg(msg) => msg,
            Incoming::End(end) => {
                self.over = true;
                return match end {
                    End::Bye(reason) => Ok(DaemonMsg::Bye { reason }),
                    End::Closed => Err(RecvTimeoutError::Disconnected),
                    End::Broken => panic!("{end}"),
                };
            }
            Incoming::BrokenFrame(pane) => panic!("a picture of pane {pane} that cannot be read"),
        };
        if let DaemonMsg::Panes(panes) = &msg {
            self.panes = panes.clone();
        }
        let effect = self.remote.apply(msg.clone());
        assert!(!matches!(effect, Some(Effect::Resync(_))), "out of step: {msg:?}");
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
        let (asked, msg) = self.remote.request(req);
        self.send(&msg);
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
        while !text(&self.remote, pane).is_some_and(|rows| done(&rows)) {
            self.until(what, |msg| {
                matches!(msg, DaemonMsg::Frame(f) if f.pane == pane).then_some(())
            });
        }
    }
}

/// The text of each row of `pane`, without what is blank at its end. `None` before its first picture.
pub fn text(remote: &Remote, pane: PaneId) -> Option<Vec<String>> {
    let picture = remote.pane(pane)?.picture.as_ref()?;
    let text = |row: &Row| row.runs.iter().map(|r| r.text.as_str()).collect::<String>();
    Some(picture.frame.lines.iter().map(|r| text(r).trim_end().into()).collect())
}
