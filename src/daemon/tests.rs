//! Daemons in this process, each on an endpoint of its own, with clients that speak the protocol.
//! Their panes run the test shell, whatever kind they are.

mod mirror;

use super::client::Client;
use super::keeper::ROUND_GAP;
use super::sender::{BUSY_PAUSE, Sender};
use super::*;
use crate::emu::Emulator;
use crate::frame::Frame;
use crate::hub::testing::{needs_you_update, stats, wait_until};
use crate::hub::{GONE, LOG_CAP, LogLevel};
use crate::layout::{self, Layout, SavedPane};
use crate::limits::tap::{parse_payload, write_state};
use crate::model::{Session, Status};
use crate::platform::testing::{self, Endpoint, TempDir, endpoint, in_thread};
use crate::proto::{
    COMMAND_MINOR, ClientMsg, Depth, FRAME_MAX, FrameError, FrameMsg, HandshakeAnswer, Hello, LimitsView, LogEntryView,
    MarkOp, Motion, PRE_WELCOME_MAX, PROTO_MAJOR, PROTO_MINOR, PaneId, PaneMeta, PickUnit, REPORT_MINOR, ReplyBody,
    Request, TermCaps, UiState, WireKind, decode, read_frame, write_frame,
};
use crate::pty::Kind;
use crate::screen::TURN_WITHIN;
use crate::stats::{AlertMsg, NullStats, Options, PaneInfo, StatsSource, Update, start_with};
use chrono::Utc;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use mirror::{Mirror, Picture};
use std::collections::HashSet;
use std::io::{Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Barrier, Weak};
use std::thread;

/// The name that makes the thread which is asked to give it to a pane panic, with the Hub locked.
pub const PANIC: &str = "panic with the Hub locked";

/// As long as a pane has this name, each round of the keeper panics, with the Hub locked.
pub const PANIC_ROUND: &str = "panic in each round";

/// What a test has happen while a picture is made for a client, whose number the first argument is.
#[derive(Default)]
pub struct Hooks {
    look: Mutex<Option<LookHook>>,
    looked: Mutex<Option<LookHook>>,
    frame: Mutex<Option<FrameHook>>,
}

type LookHook = Box<dyn Fn(u64, PaneId) + Send>;
type FrameHook = Box<dyn Fn(u64, &mut FrameMsg) + Send>;

impl Hooks {
    /// Runs with the emulator of the pane held.
    pub fn look(&self, client: u64, pane: PaneId) {
        if let Some(look) = &*lock(&self.look) {
            look(client, pane);
        }
    }

    /// Runs right after a look, as soon as the emulator of the pane is free.
    pub fn looked(&self, client: u64, pane: PaneId) {
        if let Some(looked) = &*lock(&self.looked) {
            looked(client, pane);
        }
    }

    /// Runs on each frame before it is written.
    pub fn frame(&self, client: u64, mut msg: FrameMsg) -> FrameMsg {
        if let Some(frame) = &*lock(&self.frame) {
            frame(client, &mut msg);
        }
        msg
    }
}

/// How long something that must happen may take on a loaded machine.
const SOON: Duration = Duration::from_secs(15);
/// How long a client may be silent where a test waits for that to be over.
const SILENCE: Duration = Duration::from_millis(300);
const SIZE: (u16, u16) = (24, 80);
/// The size of a message that no socket holds whole: who writes it waits for the client to read.
const BLOCKING: usize = 4 << 20;

/// A daemon that is ended when the test is over, also by a panic.
struct Running {
    daemon: Daemon,
    at: Endpoint,
    reports: Receiver<Report>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.daemon.shutdown();
        if !thread::panicking() {
            assert_eq!(self.daemon.shared.threads.join(Duration::ZERO), 0, "threads are left");
        }
    }
}

impl std::ops::Deref for Running {
    type Target = Shared;
    fn deref(&self) -> &Shared {
        &self.daemon.shared
    }
}

fn opts() -> DaemonOpts {
    DaemonOpts {
        home: Some("/nonexistent".into()),
        interval_ms: 3_600_000,
        history: 5000,
        notify: false,
    }
}

/// Starts a daemon whose stats are `stats`, after `set` had its way with the Hub.
fn start(stats: Stats, hello: Duration, set: impl FnOnce(&mut Hub)) -> Running {
    let deadlines = Deadlines {
        hello,
        // What has to be quick is measured where it is tested.
        threads: SOON,
        // Nor does a daemon end because a test takes its time.
        first_client: Duration::from_secs(3600),
        ..Deadlines::default()
    };
    start_within(deadlines, stats, set)
}

fn start_within(deadlines: Deadlines, stats: Stats, set: impl FnOnce(&mut Hub)) -> Running {
    let Stats { stats, wake } = stats;
    let mut hub = Hub::new(stats, wake);
    hub.program = Some(testing::shell().into());
    set(&mut hub);
    let at = endpoint();
    let (reports, told) = channel();
    let daemon = Daemon::start(Config {
        socket: at.path().to_path_buf(),
        hub,
        opts: opts(),
        deadlines,
        reports,
    });
    Running {
        daemon: daemon.unwrap(),
        at,
        reports: told,
    }
}

/// A stats thread with what it raises.
struct Stats {
    stats: crate::stats::Stats,
    wake: Arc<Wake>,
}

/// Stats that find nothing, polled once an hour.
fn quiet() -> Stats {
    let wake = Arc::default();
    Stats {
        stats: stats(&wake),
        wake,
    }
}

/// Polls `poll` as soon as the thread starts and then every `interval`.
fn polling(interval: Duration, poll: impl FnMut(&[PaneInfo]) -> Update + Send + 'static) -> Stats {
    struct Polled<F>(F);
    impl<F: FnMut(&[PaneInfo]) -> Update + Send> StatsSource for Polled<F> {
        fn collect(&mut self, panes: &[PaneInfo]) -> Update {
            (self.0)(panes)
        }
        fn has_process_data(&self) -> bool {
            true
        }
    }
    let wake: Arc<Wake> = Arc::default();
    let options = Options {
        home: Some("/nonexistent".into()),
        desktop: false,
        interval,
        limits_dir: None,
    };
    Stats {
        stats: start_with(Box::new(Polled(poll)), options, wake.clone()),
        wake,
    }
}

fn daemon() -> Running {
    start(quiet(), SOON, |_| {})
}

impl Running {
    /// The next report, which has to come.
    fn reported(&self) -> Report {
        self.reports.recv_timeout(SOON).expect("a report")
    }

    /// The panes as the Hub has them now.
    fn panes(&self) -> Vec<PaneMeta> {
        self.with_hub(|hub, _| hub.pane_states().iter().map(PaneMeta::from).collect())
    }

    fn members(&self) -> usize {
        self.with_hub(|_, audience| audience.members())
    }

    /// The emulator of `pane`, for a test that looks at it or holds its lock.
    fn emulator(&self, pane: PaneId) -> Arc<Mutex<Emulator>> {
        self.with_hub(|hub, _| hub.pane(pane).expect("the pane").emu_for_test())
    }

    /// What the emulator of `pane` gives `offset` rows back, and how much history it has.
    fn truth(&self, pane: PaneId, offset: u32) -> (Frame, u32) {
        let emu = self.emulator(pane);
        let emu = emu.lock().unwrap();
        (emu.frame(offset as usize), emu.history() as u32)
    }

    fn on_look(&self, look: impl Fn(u64, PaneId) + Send + 'static) {
        *lock(&self.hooks.look) = Some(Box::new(look));
    }

    fn on_looked(&self, looked: impl Fn(u64, PaneId) + Send + 'static) {
        *lock(&self.hooks.looked) = Some(Box::new(looked));
    }

    fn on_frame(&self, frame: impl Fn(u64, &mut FrameMsg) + Send + 'static) {
        *lock(&self.hooks.frame) = Some(Box::new(frame));
    }

    /// Waits for the first poll, whose result every client is sent without anything having happened.
    fn polled(&self) {
        wait_until("the first poll", || self.with_hub(|hub, _| hub.update.is_some()));
    }

    /// How many turns the sender of `client` has made, once it makes no more.
    fn settled_turns(&self, client: u64) -> u64 {
        let client = served(self, client);
        let end = Instant::now() + SOON;
        loop {
            let turns = client.turns();
            thread::sleep(Duration::from_millis(300));
            if client.turns() == turns {
                return turns;
            }
            assert!(Instant::now() < end, "the sender goes on");
        }
    }

    fn rev(&self, pane: PaneId) -> u64 {
        self.with_hub(|hub, _| hub.pane(pane).expect("the pane").rev())
    }

    /// The size `pane` has in the list, and the one its emulator has.
    fn sizes(&self, pane: PaneId) -> [(u16, u16); 2] {
        let listed = self.panes().into_iter().find(|p| p.id == pane).expect("the pane");
        let frame = self.truth(pane, 0).0;
        [(listed.rows, listed.cols), (frame.rows, frame.cols)]
    }

    /// Types `text` in `pane` as nobody's input: no client's view goes to the live screen.
    fn feed(&self, pane: PaneId, text: &str) {
        assert!(
            self.with_hub(|hub, _| hub.paste(pane, text)),
            "nothing runs in the pane"
        );
    }

    /// Waits for the prompt of the shell in `pane`. What is typed before it has the answer come after
    /// a prompt on the same row.
    fn prompts(&self, pane: PaneId) {
        let emu = self.emulator(pane);
        wait_until("the prompt", || !emu.lock().unwrap().scan_text(0).is_empty());
    }

    /// Waits until the shell in `pane` has done all it was told. A terminal takes only so much that
    /// its program has not read yet and drops the rest, and what is left of a line is a command too.
    fn catches_up(&self, pane: PaneId, step: usize) {
        self.feed(pane, &format!("printf '\\033]0;step {step}\\007'\n"));
        self.is_titled(pane, &format!("step {step}"));
    }

    /// Waits until the program in `pane` has set `title`, without getting in the way of its output.
    fn is_titled(&self, pane: PaneId, title: &str) {
        let screen = self.with_hub(|hub, _| hub.pane(pane).expect("the pane").screen().clone());
        wait_until(title, || screen.title() == title);
    }

    /// Waits until the live screen of `pane` has `row`.
    fn prints(&self, pane: PaneId, row: &str) {
        let emu = self.emulator(pane);
        wait_until(row, || {
            let emu = emu.lock().unwrap();
            (0..usize::from(emu.frame(0).rows)).any(|y| emu.line_text(y) == row)
        });
    }

    /// Returns when the keeper has nothing more to do: it has made no round for a while.
    fn settle(&self) {
        let end = Instant::now() + SOON;
        let a_while = Duration::from_millis(500);
        let mut rounds = self.rounds.count();
        while self.rounds.wait(rounds, Some(Instant::now() + a_while)) {
            assert!(Instant::now() < end, "the keeper goes on");
            rounds = self.rounds.count();
        }
    }

    /// Opens a pane that is put in the Hub late: when the keeper has already made its rounds for all
    /// that the program did to be noticed, and did not know the pane.
    fn run_and_insert_late(&self, kind: Kind, script: &str) -> Option<PaneId> {
        let (_, args) = testing::script(script, None)?;
        // The first poll wakes the keeper as well, whenever it comes: the wait below is for the program alone.
        self.polled();
        self.settle();
        let raised = self.wake.count();
        let launch = self.with_hub(|hub, _| hub.prepare(kind, &std::env::temp_dir(), &args, SIZE));
        let started = launch.unwrap().spawn();
        wait_until("the program to be noticed", || self.wake.count() > raised);
        self.settle();
        let (id, _) = self.with_hub(|hub, _| hub.insert(started));
        Some(id.unwrap())
    }
}

/// The first client message of a client with version `proto`.`minor`.
fn hello(proto: u16, minor: u16) -> Hello {
    Hello {
        proto,
        minor,
        client: env!("CARGO_PKG_VERSION").into(),
        term: TermCaps {
            depth: Depth::True,
            ink: (255, 255, 255),
            background: (0, 0, 0),
        },
    }
}

/// Sends `body` as a frame, whatever it is.
fn send_raw(mut conn: &Conn, body: &[u8]) {
    let len = u32::try_from(body.len()).unwrap();
    conn.write_all(&len.to_be_bytes()).unwrap();
    conn.write_all(body).unwrap();
}

/// Sends the length of a body of `len` bytes, and nothing of the body.
fn announce(mut conn: &Conn, len: usize) {
    conn.write_all(&u32::try_from(len).unwrap().to_be_bytes()).unwrap();
}

/// The next frame on `conn`, waited for with a limit.
fn next_frame(conn: &Conn) -> Result<Vec<u8>, FrameError> {
    let conn = conn.clone();
    in_thread(move || read_frame(&conn, FRAME_MAX))
        .recv_timeout(SOON)
        .expect("a frame or the end")
}

/// Reads `conn` up to where a body of at least `len` bytes begins. Whoever writes it has encoded all
/// of it by then, and is in the middle of writing it when that is more than a socket holds.
fn read_up_to_a_body_of(conn: &Conn, len: usize) {
    let conn = conn.clone();
    let there = in_thread(move || {
        loop {
            let mut header = [0; 4];
            (&conn).read_exact(&mut header).unwrap();
            let body = u32::from_be_bytes(header) as usize;
            if body >= len {
                return;
            }
            (&conn).read_exact(&mut vec![0; body]).unwrap();
        }
    });
    there.recv_timeout(SOON).expect("the large message");
}

/// Checks that the daemon has closed `conn`, which reads no more than what had been sent before.
fn assert_closed(conn: &Conn) {
    while next_frame(conn).is_ok() {}
}

/// A client, with a thread that reads all it is sent.
struct TestClient {
    conn: Conn,
    inbox: Receiver<DaemonMsg>,
    requests: u32,
    /// The last `Panes` it read.
    panes: Vec<PaneMeta>,
    /// What the frames it read make of the panes.
    mirror: Mirror,
    /// How long it waits for what has to come.
    patience: Duration,
}

impl Drop for TestClient {
    fn drop(&mut self) {
        self.conn.interrupt();
    }
}

/// Connects to `daemon` and says nothing.
fn connect(daemon: &Running) -> Conn {
    Conn::connect(daemon.at.path()).unwrap()
}

/// Connects and is welcomed, and reads nothing more.
fn welcomed(daemon: &Running) -> Conn {
    let conn = connect(daemon);
    write_frame(&conn, &hello(PROTO_MAJOR, PROTO_MINOR)).unwrap();
    let answer: HandshakeAnswer = decode(&next_frame(&conn).unwrap()).unwrap();
    let expected = HandshakeAnswer::Welcome {
        proto: PROTO_MAJOR,
        minor: PROTO_MINOR,
        daemon: env!("CARGO_PKG_VERSION").into(),
        pid: std::process::id(),
    };
    assert_eq!(answer, expected);
    conn
}

impl TestClient {
    fn attach(daemon: &Running) -> TestClient {
        TestClient::over(welcomed(daemon))
    }

    /// A client that has been welcomed on `conn`, and begins to read now.
    fn over(conn: Conn) -> TestClient {
        let (tell, inbox) = channel();
        let reader = conn.clone();
        thread::spawn(move || {
            while let Ok(body) = read_frame(&reader, FRAME_MAX) {
                if tell.send(decode(&body).expect("a message")).is_err() {
                    return;
                }
            }
        });
        TestClient {
            conn,
            inbox,
            requests: 0,
            panes: Vec::new(),
            mirror: Mirror::default(),
            patience: SOON,
        }
    }

    fn send(&self, msg: &ClientMsg) {
        write_frame(&self.conn, msg).unwrap();
    }

    /// The next message, or `None` when the daemon has closed the connection.
    fn recv(&mut self) -> Option<DaemonMsg> {
        match self.inbox.recv_timeout(self.patience) {
            Ok(msg) => {
                self.take(&msg);
                Some(msg)
            }
            Err(RecvTimeoutError::Disconnected) => None,
            Err(RecvTimeoutError::Timeout) => panic!("nothing came"),
        }
    }

    /// Keeps what a client keeps of `msg`.
    fn take(&mut self, msg: &DaemonMsg) {
        match msg {
            DaemonMsg::Panes(panes) => self.panes = panes.clone(),
            DaemonMsg::Frame(frame) => {
                let known = ids(&self.panes).contains(&frame.pane);
                assert!(known, "a frame of pane {}, which is not in the list", frame.pane);
                self.mirror.apply(frame);
            }
            _ => {}
        }
    }

    /// Reads until `pick` finds what it looks for.
    fn recv_until<T>(&mut self, what: &str, mut pick: impl FnMut(DaemonMsg) -> Option<T>) -> T {
        let end = Instant::now() + self.patience;
        while Instant::now() < end {
            let msg = self.recv().unwrap_or_else(|| panic!("closed before {what}"));
            if let Some(found) = pick(msg) {
                return found;
            }
        }
        panic!("timed out waiting for {what}");
    }

    /// Reads until the list of panes is as `done` wants it.
    fn panes_until(&mut self, what: &str, mut done: impl FnMut(&[PaneMeta]) -> bool) {
        while !done(&self.panes) {
            self.recv_until(what, |msg| matches!(msg, DaemonMsg::Panes(_)).then_some(()));
        }
    }

    /// Reads all there is, the `Bye` included, until the daemon closes the connection.
    fn drain(&mut self) -> Vec<DaemonMsg> {
        std::iter::from_fn(|| self.recv()).collect()
    }

    /// Sends a request and gives its number.
    fn request(&mut self, req: Request) -> u32 {
        self.requests += 1;
        let id = self.requests;
        self.send(&ClientMsg::Req { id, req });
        id
    }

    /// Sends a request and reads until its answer.
    fn ask(&mut self, req: Request) -> Result<ReplyBody, String> {
        let asked = self.request(req);
        self.recv_until("the answer", |msg| match msg {
            DaemonMsg::Reply { id, result } if id == asked => Some(result),
            _ => None,
        })
    }

    /// Opens a shell pane that runs `script`.
    fn run(&mut self, script: &str) -> Option<PaneId> {
        self.run_as(WireKind::Shell, script)
    }

    /// As `run`, for a pane that calls itself `kind`.
    fn run_as(&mut self, kind: WireKind, script: &str) -> Option<PaneId> {
        let (_, args) = testing::script(script, None)?;
        let opened = self.ask(new_pane(kind, args));
        Some(pane_of(opened))
    }

    /// Opens a shell and waits until it can be typed to.
    fn shell_of(&mut self, daemon: &Running) -> PaneId {
        let pane = self.shell();
        daemon.prompts(pane);
        pane
    }

    /// Opens a shell that waits for input.
    fn shell(&mut self) -> PaneId {
        let opened = self.ask(new_pane(WireKind::Shell, vec![]));
        pane_of(opened)
    }

    fn view(&self, focus: Option<PaneId>, grid: bool, sidebar: bool) {
        let ui = UiState { focus, grid, sidebar };
        self.send(&ClientMsg::View { panes: vec![], ui });
    }

    /// Shows `panes` and no others, all at one size.
    fn show(&self, panes: &[PaneId], (rows, cols): (u16, u16)) {
        self.show_each(panes.iter().map(|&p| (p, rows, cols)).collect());
    }

    /// Shows `panes` and no others, each with its rows and columns.
    fn show_each(&self, panes: Vec<(PaneId, u16, u16)>) {
        let ui = UiState {
            focus: panes.first().map(|p| p.0),
            grid: true,
            sidebar: true,
        };
        self.send(&ClientMsg::View { panes, ui });
    }

    fn scroll(&self, pane: PaneId, by: i32) {
        self.send(&ClientMsg::Scroll { pane, by });
    }

    fn key(&self, pane: PaneId, key: KeyEvent) {
        self.send(&ClientMsg::Key { pane, key: key.into() });
    }

    /// Types `text` and then the enter key, one key at a time.
    fn type_line(&self, pane: PaneId, text: &str) {
        for code in text.chars().map(KeyCode::Char).chain([KeyCode::Enter]) {
            self.key(pane, code.into());
        }
    }

    fn paste(&self, pane: PaneId, text: &str) {
        self.send(&ClientMsg::Paste {
            pane,
            text: text.into(),
        });
    }

    /// The picture it has of `pane` by now.
    fn picture(&self, pane: PaneId) -> Picture {
        self.mirror.get(pane).expect("a picture of the pane").clone()
    }

    /// Reads until its picture of `pane` is as `done` wants it.
    fn picture_until(&mut self, pane: PaneId, what: &str, mut done: impl FnMut(&Picture) -> bool) -> Picture {
        let end = Instant::now() + self.patience;
        loop {
            let has = self.mirror.get(pane);
            if let Some(picture) = has.filter(|p| done(p)) {
                return picture.clone();
            }
            let rows = has.map(Picture::rows);
            assert!(Instant::now() < end, "timed out waiting for {what}: {rows:#?}");
            assert!(self.recv().is_some(), "closed before {what}");
        }
    }

    /// Reads until its picture of `pane` is the one the emulator gives, at the offset the picture
    /// has.
    fn picture_settles(&mut self, daemon: &Running, pane: PaneId) -> Picture {
        self.picture_until(pane, "what the emulator has", |p| {
            daemon.truth(pane, p.offset) == (p.frame.clone(), p.history)
        })
    }

    /// Returns once the daemon has handled all that was sent so far.
    fn sync(&mut self) {
        assert_eq!(self.ask(nothing()), Err(GONE.into()));
    }
}

fn new_pane(kind: WireKind, args: Vec<String>) -> Request {
    Request::NewPane {
        kind,
        cwd: temp(),
        name: None,
        args,
        env: vec![],
        size: SIZE,
    }
}

fn pane_of(opened: Result<ReplyBody, String>) -> PaneId {
    match opened {
        Ok(ReplyBody::Pane(id)) => id,
        other => panic!("no pane: {other:?}"),
    }
}

fn temp() -> String {
    std::env::temp_dir().to_str().unwrap().into()
}

fn ids(panes: &[PaneMeta]) -> Vec<PaneId> {
    panes.iter().map(|p| p.id).collect()
}

/// A request that changes nothing, about a pane that never was. Its answer shows that all before it
/// was carried out.
fn nothing() -> Request {
    Request::Close { pane: 0 }
}

fn rename(pane: PaneId, name: &str) -> Request {
    Request::Rename {
        pane,
        name: Some(name.into()),
    }
}

fn restart(pane: PaneId) -> Request {
    Request::Restart {
        pane,
        resume: false,
        env: vec![],
    }
}

fn load(name: &str) -> Request {
    Request::LoadLayout {
        name: name.into(),
        resume: false,
        env: vec![],
        size: SIZE,
    }
}

fn dropped(client: u64, why: Why) -> Report {
    Report::ClientDropped { client, why }
}

/// The first messages, and what `Attached` in them says.
fn attached(client: &mut TestClient) -> (UiState, Vec<String>) {
    client.recv_until("Attached", |msg| match msg {
        DaemonMsg::Attached { ui, log, .. } => Some((ui, log.into_iter().map(|e| e.title).collect())),
        _ => None,
    })
}

// The handshake.

#[test]
fn options_follow_welcome() {
    let daemon = daemon();
    let conn = welcomed(&daemon);
    let first: DaemonMsg = decode(&next_frame(&conn).unwrap()).unwrap();
    assert_eq!(first, DaemonMsg::Options(opts()));
}

#[test]
fn wrong_major_is_refused() {
    let daemon = daemon();
    let conn = connect(&daemon);
    // Version 9.300, then what cannot be the rest of a `Hello`.
    send_raw(&conn, &[&[9, 0xac, 2][..], &[0xff; 12]].concat());
    let HandshakeAnswer::Refused { reason } = decode(&next_frame(&conn).unwrap()).unwrap() else {
        panic!("not refused");
    };
    let pid = format!("process {}", std::process::id());
    for part in [&format!("{PROTO_MAJOR}.{PROTO_MINOR}"), "9.300", &pid] {
        assert!(reason.contains(part), "{part} is not in: {reason}");
    }
    assert_closed(&conn);
    assert_eq!(daemon.reported(), dropped(0, Why::OtherProtocol));
}

#[test]
fn garbage_closes_only_that_client() {
    let daemon = daemon();
    let mut other = TestClient::attach(&daemon);
    // A length no `Hello` has, a `Hello` that is not one, then a message that is none.
    let long = connect(&daemon);
    announce(&long, PRE_WELCOME_MAX + 1);
    let broken = connect(&daemon);
    send_raw(&broken, &[PROTO_MAJOR as u8, 0, 0xff, 0xff, 0xff]);
    let late = welcomed(&daemon);
    send_raw(&late, &[0xff; 20]);
    // After the welcome a message may be longer, up to a limit of its own.
    let longer = welcomed(&daemon);
    announce(&longer, FRAME_MAX + 1);
    for conn in [&long, &broken, &late, &longer] {
        assert_closed(conn);
    }
    let mut reports = [(); 4].map(|()| daemon.reported());
    reports.sort_by_key(|r| format!("{r:?}"));
    assert_eq!(reports, [1, 2, 3, 4].map(|client| dropped(client, Why::BadMessage)));
    other.send(&ClientMsg::Paste {
        pane: 1,
        text: "x".repeat(FRAME_MAX - 16),
    });
    other.sync();
    wait_until("the broken one to leave", || daemon.members() == 1);
}

#[test]
fn a_silent_client_is_dropped() {
    let daemon = start(quiet(), SILENCE, |_| {});
    let from = Instant::now();
    let silent = connect(&daemon);
    TestClient::attach(&daemon).sync();
    assert!(matches!(next_frame(&silent), Err(FrameError::Closed)));
    assert!(from.elapsed() >= SILENCE, "after {:?}", from.elapsed());
    assert_eq!(daemon.reported(), dropped(0, Why::Silent));
}

#[test]
fn the_ninth_silent_client_is_refused() {
    let daemon = start(quiet(), Duration::from_secs(1), |_| {});
    let silent: Vec<Conn> = (0..8).map(|_| connect(&daemon)).collect();
    let ninth = connect(&daemon);
    // Told before any of the others, whose time is not up.
    assert_eq!(daemon.reported(), dropped(8, Why::TooManySilent));
    assert_closed(&ninth);
    for conn in &silent {
        assert_closed(conn);
    }
    let mut timed_out: Vec<String> = (0..8).map(|_| format!("{:?}", daemon.reported())).collect();
    timed_out.sort();
    let expected: Vec<String> = (0..8).map(|n| format!("{:?}", dropped(n, Why::Silent))).collect();
    assert_eq!(timed_out, expected);
    TestClient::attach(&daemon).sync();
}

#[test]
fn a_client_that_said_hello_frees_its_place() {
    let daemon = daemon();
    let mut attached: Vec<TestClient> = (0..9).map(|_| TestClient::attach(&daemon)).collect();
    attached.iter_mut().for_each(TestClient::sync);
}

#[test]
fn an_attached_client_outlives_the_handshake_deadline() {
    let daemon = start(quiet(), SILENCE, |_| {});
    let mut client = TestClient::attach(&daemon);
    // One that came later has run out of time, so the first one would have too.
    assert_closed(&connect(&daemon));
    assert_eq!(daemon.reported(), dropped(1, Why::Silent));
    client.sync();
}

// The first messages, and what everybody is told.

#[test]
fn the_first_messages_come_in_order() {
    let now = Utc::now();
    // The first poll waits to be let go.
    let (let_go, told) = channel::<()>();
    let poll = move |panes: &[PaneInfo]| {
        let _ = told.recv();
        NullStats.collect(panes)
    };
    let dir = TempDir::new("first-messages");
    let daemon = start(polling(Duration::from_secs(3600), poll), SOON, |hub| {
        hub.alert(None, LogLevel::Info, "before".into(), String::new());
        hub.layouts_dir = Some(dir.path().into());
    });
    let mut early = TestClient::attach(&daemon);
    let pane = early.shell();
    let first = |client: &mut TestClient, n: usize| -> Vec<DaemonMsg> {
        (0..n).map(|_| client.recv().expect("a first message")).collect()
    };
    let mut second = TestClient::attach(&daemon);
    let got = first(&mut second, 4);
    let expected_limits = DaemonMsg::Limits(LimitsView { agents: vec![] });
    let DaemonMsg::Attached {
        ui,
        log,
        process_data,
        layouts_dir,
    } = &got[1]
    else {
        panic!("{got:?}");
    };
    assert_eq!(got[0], DaemonMsg::Options(opts()));
    let start = UiState {
        focus: None,
        grid: false,
        sidebar: true,
    };
    assert_eq!((*ui, *process_data), (start, true));
    assert_eq!(log.iter().map(|e| e.title.as_str()).collect::<Vec<_>>(), ["before"]);
    assert_eq!(layouts_dir.as_deref(), dir.path().to_str());
    assert!(
        matches!(&got[2], DaemonMsg::Panes(panes) if ids(panes) == [pane]),
        "{got:?}"
    );
    assert_eq!(got[3], expected_limits);

    drop(let_go);
    let at = early.recv_until("the poll", |msg| match msg {
        DaemonMsg::Stats(stats) => Some(stats.at),
        _ => None,
    });
    assert!(at >= now);
    let got = first(&mut TestClient::attach(&daemon), 5);
    assert!(
        matches!(
            &got[..],
            [
                DaemonMsg::Options(_),
                DaemonMsg::Attached { .. },
                DaemonMsg::Panes(_),
                DaemonMsg::Stats(_),
                DaemonMsg::Limits(_)
            ]
        ),
        "{got:?}"
    );
}

/// The number of an alert that `raise` raised.
fn number(entry: &LogEntryView) -> usize {
    entry.title.parse().expect("a numbered alert")
}

fn raise(shared: &Shared, number: usize) {
    shared.with_hub(|hub, _| hub.alert(None, LogLevel::Info, number.to_string(), String::new()));
}

/// Attaches ten clients while alerts are raised, from number `from` on. Gives the last number.
fn attach_among_alerts(daemon: &Running, from: usize) -> (Vec<TestClient>, usize) {
    let (shared, stop) = (&**daemon, &AtomicBool::new(false));
    thread::scope(|scope| {
        let raising = scope.spawn(move || {
            let mut last = from;
            // Fewer than line up for a client before it is dropped, however slowly it reads.
            while !stop.load(Ordering::Relaxed) && last < from + outbox::MESSAGES_MAX - 100 {
                last += 1;
                raise(shared, last);
                thread::sleep(Duration::from_micros(50));
            }
            last
        });
        let attaching = || (0..10).map(|_| TestClient::attach(daemon)).collect();
        let clients = catch_unwind(AssertUnwindSafe(attaching));
        stop.store(true, Ordering::Relaxed);
        (clients.unwrap(), raising.join().unwrap())
    })
}

#[test]
fn attaching_misses_no_alert_and_repeats_none() {
    let daemon = daemon();
    // An alert is told once, so unlike a list of panes no later one makes up for it.
    raise(&daemon, 0);
    let mut raised = 0;
    let mut stay = None;
    for _ in 0..15 {
        let (mut clients, last) = attach_among_alerts(&daemon, raised);
        raised = last;
        for client in &mut clients {
            let mut heard = client.recv_until("Attached", |msg| match msg {
                DaemonMsg::Attached { log, .. } => log.last().map(number),
                _ => None,
            });
            while heard < raised {
                let next = client.recv_until("the next alert", |msg| match msg {
                    DaemonMsg::Alert(entry) => Some(number(&entry)),
                    _ => None,
                });
                assert_eq!(next, heard + 1);
                heard = next;
            }
        }
        // They stay until the next ones are there: the daemon would leave with them.
        stay.replace(clients);
    }
}

#[test]
fn attaching_misses_no_change() {
    let daemon = daemon();
    let mut busy = TestClient::attach(&daemon);
    let keep = busy.shell();
    let changes = in_thread(move || {
        for n in 0..15 {
            let pane = busy.shell();
            for m in 0..10 {
                busy.ask(rename(keep, &format!("{n}.{m}"))).unwrap();
            }
            if n % 3 > 0 {
                busy.ask(Request::Close { pane }).unwrap();
            }
        }
    });
    let mut clients = Vec::new();
    let done = loop {
        clients.push(TestClient::attach(&daemon));
        match changes.recv_timeout(Duration::from_millis(5)) {
            Err(RecvTimeoutError::Timeout) => {}
            done => break done,
        }
    };
    done.expect("every change is made");
    let last = daemon.panes();
    assert_eq!((last.len(), last[0].name.as_deref()), (6, Some("14.9")));
    assert!(clients.len() > 5, "{} clients", clients.len());
    let expected: Vec<_> = last.iter().map(|p| (p.id, p.name.clone())).collect();
    for client in &mut clients {
        client.panes_until("the Hub's list", |panes| {
            panes.iter().map(|p| (p.id, p.name.clone())).collect::<Vec<_>>() == expected
        });
    }
}

#[test]
fn every_client_sees_changes_in_the_same_order() {
    let daemon = daemon();
    let mut watching = [(); 2].map(|()| TestClient::attach(&daemon));
    let pane = watching[0].shell();
    for round in 0..10 {
        thread::scope(|scope| {
            for who in 0..4 {
                let mut client = TestClient::attach(&daemon);
                scope.spawn(move || {
                    for n in 0..25 {
                        client.ask(rename(pane, &format!("{round}.{who}.{n}"))).unwrap();
                    }
                });
            }
        });
        let name = daemon.panes()[0].name.clone();
        for client in &mut watching {
            // Its own answer comes after all that was told before it was asked.
            client.sync();
            assert_eq!(client.panes[0].name, name, "in round {round}");
        }
    }
}

#[test]
fn every_client_hears_of_alerts_in_the_order_of_the_log() {
    let daemon = daemon();
    let mut watching = [(); 2].map(|()| TestClient::attach(&daemon));
    let shared: &Shared = &daemon;
    for round in 0..20 {
        // Together as many as the log keeps.
        let together = Barrier::new(4);
        thread::scope(|scope| {
            for who in 0..4 {
                let together = &together;
                scope.spawn(move || {
                    together.wait();
                    (0..LOG_CAP / 4).for_each(|n| raise(shared, who * LOG_CAP + n));
                });
            }
        });
        let log: Vec<usize> = daemon.with_hub(|hub, _| {
            let numbers = hub.log.iter().map(|e| number(&e.into()));
            numbers.collect()
        });
        assert_eq!(log.len(), LOG_CAP);
        for client in &mut watching {
            let mut heard = Vec::new();
            client.recv_until("the alerts", |msg| {
                if let DaemonMsg::Alert(entry) = msg {
                    heard.push(number(&entry));
                }
                (heard.len() == LOG_CAP).then_some(())
            });
            assert_eq!(heard, log, "in round {round}");
        }
    }
}

#[test]
fn a_new_panes_reply_follows_the_panes_that_show_it() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    for _ in 0..5 {
        let pane = client.shell();
        assert!(ids(&client.panes).contains(&pane));
    }
    let Some(pane) = client.run("exit 0") else { return };
    client.panes_until("the exit", |panes| panes.iter().any(|p| p.id == pane && p.exited));
    let new = pane_of(client.ask(restart(pane)));
    assert_eq!(ids(&client.panes)[5..], [new]);
}

#[test]
fn an_exit_is_told_without_anybody_asking() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    // It lets go of the terminal a while before it ends, which is waited for.
    let Some(pane) = client.run("read x; exec <&- >&- 2>&-; sleep 0.2; exit 3") else {
        return;
    };
    let pid = client.panes[0].pid;
    assert!(pid.is_some() && !client.panes[0].exited);
    daemon.with_hub(|hub, _| hub.paste(pane, "\n"));
    client.panes_until("the exit", |panes| panes[0].exited);
    assert_eq!(client.panes[0].exit_code, Some(3), "it comes with the news");
    assert_eq!((client.panes[0].id, client.panes[0].pid), (pane, pid));
}

#[test]
fn an_exit_before_the_pane_is_in_is_told_with_its_code() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let script = "exec sleep 30 <&- >&- 2>&-";
    if daemon.run_and_insert_late(Kind::Shell, script).is_none() {
        return;
    }
    client.panes_until("the pane", |panes| !panes.is_empty());
    assert_eq!((client.panes[0].exited, client.panes[0].exit_code), (true, None));
    // It has hung up long ago, and only now it ends.
    daemon.with_hub(|hub, _| hub.panes[0].kill());
    client.panes_until("the exit code", |panes| panes[0].exit_code.is_some());
}

#[test]
fn a_limit_on_the_screen_before_the_pane_is_in_is_told() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let script = r#"echo "You've hit your usage limit. Upgrade to Pro or try again at 3:45 PM."; sleep 30"#;
    if daemon.run_and_insert_late(Kind::Codex, script).is_none() {
        return;
    }
    let used = client.recv_until("the figure", |msg| match msg {
        DaemonMsg::Limits(view) => Some(view.agents.first()?.windows.first()?.1.used_pct),
        _ => None,
    });
    assert_eq!(used, 100.0);
}

#[test]
fn a_spinning_title_does_not_flood_a_client() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let script = r"i=0; while [ $i -lt 150000 ]; do printf '\033]2;turn %d\007' $i; i=$((i+1)); done
                   printf '\033]2;done\007'; sleep 30";
    if client.run(script).is_none() {
        return;
    }
    let from = Instant::now();
    let mut told = 0;
    client.panes_until("the last title", |panes| {
        told += 1;
        panes[0].title == "done"
    });
    let most = from.elapsed().as_millis() / ROUND_GAP.as_millis() + 2;
    assert!((3..=most).contains(&told), "{told} times in {:?}", from.elapsed());
}

#[test]
fn a_pane_that_only_prints_is_no_news() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let script = r"i=0; while [ $i -lt 100 ]; do echo $i; sleep 0.01; i=$((i+1)); done
                   printf '\033]2;done\007'; sleep 30";
    if client.run(script).is_none() {
        return;
    }
    let mut told = 0;
    client.panes_until("the title", |panes| {
        told += 1;
        panes[0].title == "done"
    });
    assert_eq!(told, 2, "the list with the pane, and the one with its title");
    assert!(client.panes[0].history > 50);
}

#[test]
fn an_idle_daemon_does_nothing() {
    let daemon = daemon();
    // The first poll wakes the keeper whenever it comes, so it is waited for.
    daemon.polled();
    let mut client = TestClient::attach(&daemon);
    // An agent's screen is scanned again when it has changed, and the last scan is the last round.
    let Some(pane) = client.run_as(WireKind::Codex, "echo ready; sleep 0.2; echo set; sleep 30") else {
        return;
    };
    daemon.prints(pane, "set");
    // The keeper is told of it after it is on the screen, and may scan it only a second later.
    daemon.settle();
    wait_until("the last scan", || {
        daemon.with_hub(|hub, _| hub.scan_due(Instant::now()).is_none())
    });
    // And the last round for what it printed is the one that tells it as idle.
    wait_until("the pane to be quiet", || {
        daemon.with_hub(|hub, _| hub.quiet_due(Instant::now()).is_none())
    });
    daemon.settle();
    let rounds = daemon.rounds.count();
    assert!(
        !daemon
            .rounds
            .wait(rounds, Some(Instant::now() + Duration::from_millis(700)))
    );
}

#[test]
fn an_alert_reaches_every_client_and_the_next_one_finds_it_in_the_log() {
    let dir = TempDir::new("alert");
    let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
    save(&dir, "odd", &["/definitely/not/here"], 0);
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    let asked = clients[0].request(load("odd"));
    for client in &mut clients {
        let alert = client.recv_until("the alert", |msg| match msg {
            DaemonMsg::Alert(entry) => Some(entry),
            _ => None,
        });
        assert_eq!(alert.title, "layout odd");
        assert!(
            alert.body.starts_with("shell skipped: /definitely/not/here"),
            "{}",
            alert.body
        );
    }
    clients[0].recv_until("the answer", |msg| {
        matches!(msg, DaemonMsg::Reply { id, result: Ok(_) } if id == asked).then_some(())
    });
    let mut late = TestClient::attach(&daemon);
    assert_eq!(attached(&mut late).1, ["layout odd"]);
    let id = late.request(nothing());
    late.recv_until("the answer, with no alert before it", |msg| match msg {
        DaemonMsg::Alert(entry) => panic!("old news: {entry:?}"),
        DaemonMsg::Reply { id: of, .. } => (of == id).then_some(()),
        _ => None,
    });
}

#[test]
fn an_alert_that_rang_in_v2_rings_the_clients() {
    let (let_go, told) = channel::<()>();
    let poll = move |panes: &[PaneInfo]| {
        let _ = told.recv();
        let alert = AlertMsg {
            pane: None,
            level: LogLevel::Warn,
            subject: "api".into(),
            event: "needs you",
            body: "Bash: ls".into(),
        };
        Update {
            alerts: vec![alert],
            ..NullStats.collect(panes)
        }
    };
    let daemon = start(polling(Duration::from_secs(3600), poll), SOON, |_| {});
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    // A limits note is an alert that never rang.
    daemon.with_hub(|hub, _| hub.limits_note("limits: no tap".into()));
    drop(let_go);
    for client in &mut clients {
        let mut heard = Vec::new();
        client.recv_until("the bell", |msg| match msg {
            DaemonMsg::Alert(entry) => {
                heard.push(entry.title);
                None
            }
            DaemonMsg::Bell => Some(()),
            _ => None,
        });
        assert_eq!(heard, ["limits", "api needs you"]);
    }
}

#[test]
fn a_poll_that_finds_the_same_is_sent_once() {
    let (seen, polled) = channel();
    let since = Utc::now();
    let mut polls = 0;
    let poll = move |_: &[PaneInfo]| {
        polls += 1;
        let _ = seen.send(());
        // The same session each time, until the fifth poll finds it elsewhere.
        let mut update = needs_you_update(999, since);
        update.snapshot.at = Utc::now();
        update.snapshot.sessions[0].project = if polls < 5 { "api".into() } else { "web".into() };
        update
    };
    let daemon = start(polling(Duration::from_millis(50), poll), SOON, |_| {});
    let mut client = TestClient::attach(&daemon);
    for _ in 0..5 {
        polled.recv_timeout(SOON).expect("a poll");
    }
    let mut projects = Vec::new();
    client.recv_until("the new one", |msg| {
        if let DaemonMsg::Stats(stats) = msg {
            projects.push(stats.sessions[0].project.clone());
        }
        (projects.last()? == "web").then_some(())
    });
    assert!(projects.len() <= 2, "{projects:?}");
}

#[test]
fn a_client_gets_the_limits_view() {
    let dir = TempDir::new("daemon-limits");
    let resets = (Utc::now() + chrono::TimeDelta::hours(1)).timestamp();
    let payload =
        format!(r#"{{"session_id":"s1","rate_limits":{{"five_hour":{{"used_percentage":62,"resets_at":{resets}}}}}}}"#);
    let limits = dir.path().join("limits");
    crate::runtime::ensure_dir(&limits).unwrap();
    write_state(&limits, &parse_payload(payload.as_bytes()).unwrap(), Utc::now()).unwrap();
    let wake: Arc<Wake> = Arc::default();
    let options = Options {
        home: Some(dir.path().join("home")),
        desktop: false,
        interval: Duration::from_secs(3600),
        limits_dir: Some(limits),
    };
    let stats = start_with(Box::new(NullStats), options, wake.clone());
    let daemon = start(Stats { stats, wake }, SOON, |_| {});
    let mut client = TestClient::attach(&daemon);
    let Some((_, args)) = testing::script("sleep 30", None) else {
        return;
    };
    // The figure can come before the answer: the limits of an agent show as soon as it has a pane.
    client.request(new_pane(WireKind::Claude, args));
    let view = client.recv_until("the figure", |msg| match msg {
        DaemonMsg::Limits(view) if view.agents.iter().any(|a| !a.windows.is_empty()) => Some(view),
        _ => None,
    });
    let expected = daemon.with_hub(|hub, _| LimitsView::from(&hub.limits_view(Utc::now())));
    assert_eq!(view, expected);
    assert_eq!(view.agents[0].windows[0].1.used_pct, 62.0);
}

// Clients that do not read, and panics.

/// The client of connection `id`, as the daemon has it.
fn served(daemon: &Running, id: u64) -> Arc<client::Client> {
    daemon.with_hub(|_, audience| audience.member(id)).expect("a member")
}

#[test]
fn a_client_that_never_reads_is_dropped() {
    // The time to say `Hello` is not up in this test: nothing but the drop itself wakes the Reaper.
    let daemon = start(quiet(), Duration::from_secs(3600), |_| {});
    let stuck = welcomed(&daemon);
    let mut other = TestClient::attach(&daemon);
    let gone = Arc::downgrade(&served(&daemon, 0));
    for n in 0..1100 {
        daemon.with_hub(|hub, _| hub.alert(None, LogLevel::Info, n.to_string(), "x".repeat(4096)));
        // The other one reads, and is given the time to.
        if n % 100 == 99 {
            other.recv_until("the last alert", |msg| {
                matches!(msg, DaemonMsg::Alert(entry) if entry.title == n.to_string()).then_some(())
            });
        }
    }
    assert_eq!(daemon.reported(), dropped(0, Why::TooSlow));
    assert_eq!(daemon.members(), 1);
    wait_until("its threads to end", || gone.strong_count() == 0);
    assert_closed(&stuck);
    other.sync();
}

#[test]
fn a_client_that_ends_while_it_is_written_to_is_let_go() {
    let daemon = start(quiet(), Duration::from_secs(3600), |_| {});
    let stuck = welcomed(&daemon);
    let client = served(&daemon, 0);
    client.reply(1, Err("x".repeat(BLOCKING)));
    read_up_to_a_body_of(&stuck, BLOCKING);
    let gone = Arc::downgrade(&client);
    drop(client);
    // Its reader ends at this, and has to free the sender, which waits for it to read on.
    send_raw(&stuck, &[0xff; 20]);
    assert_eq!(daemon.reported(), dropped(0, Why::BadMessage));
    wait_until("both its threads to end", || gone.strong_count() == 0);
}

#[test]
fn a_client_that_never_reads_big_replies_is_dropped() {
    let daemon = daemon();
    let stuck = welcomed(&daemon);
    let client = served(&daemon, 0);
    let mut replies = 0;
    while !client.is_gone() {
        assert!(replies < 30, "it is still there");
        client.reply(replies, Err("x".repeat(1 << 20)));
        replies += 1;
    }
    assert!(replies >= 8, "dropped after {replies}");
    assert_eq!(daemon.reported(), dropped(0, Why::TooSlow));
    drop(client);
    wait_until("it to leave", || daemon.members() == 0);
    assert_closed(&stuck);
}

#[test]
fn an_answer_too_large_becomes_an_error_and_a_state_too_large_is_left_out() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let member = served(&daemon, 0);
    member.reply(7, Ok(ReplyBody::Saved("x".repeat(FRAME_MAX))));
    let answer = client.recv_until("the answer", |msg| match msg {
        DaemonMsg::Reply { id: 7, result } => Some(result),
        _ => None,
    });
    assert!(answer.unwrap_err().contains("too large"));
    let skipped = |message| Report::MessageSkipped { client: 0, message };
    assert_eq!(daemon.reported(), skipped("Reply"));
    let huge = PaneMeta {
        title: "x".repeat(FRAME_MAX),
        ..crate::proto::tests::pane()
    };
    assert!(member.send(Arc::new(DaemonMsg::Panes(vec![huge]))));
    assert_eq!(daemon.reported(), skipped("Panes"));
    client.sync();
}

#[test]
fn a_panic_while_serving_leaves_other_clients_served() {
    let daemon = daemon();
    let mut broken = TestClient::attach(&daemon);
    let mut other = TestClient::attach(&daemon);
    let pane = other.shell();
    broken.request(rename(pane, PANIC));
    broken.drain();
    let mut reports = [daemon.reported(), daemon.reported()].map(|r| format!("{r:?}"));
    reports.sort();
    let expected = [dropped(0, Why::Panicked), Report::LockRecovered].map(|r| format!("{r:?}"));
    assert_eq!(reports, expected);
    other.ask(rename(pane, "still here")).unwrap();
    assert_eq!(other.panes[0].name.as_deref(), Some("still here"));
    assert_eq!(daemon.members(), 1);
    TestClient::attach(&daemon).sync();
    assert!(daemon.reports.try_recv().is_err(), "a panic is reported once");
}

#[test]
fn what_a_dropped_client_had_sent_is_not_carried_out() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let pane = client.shell();
    daemon.with_hub(|_, audience| {
        // Its thread is stuck with the first request, so the second one waits in the socket.
        client.request(nothing());
        client.request(rename(pane, "too late"));
        audience.member(0).expect("a member").close();
    });
    client.drain();
    wait_until("it to leave", || daemon.members() == 0);
    assert_eq!(daemon.panes()[0].name, None);
}

/// A client renames its pane and leaves while the daemon is behind: its sender has found that it has left,
/// and `then` has happened, by the time its reader gets to what was sent.
fn leaves_while_the_daemon_is_behind(daemon: &Running, then: impl FnOnce(&mut Audience)) {
    daemon.polled();
    let mut client = TestClient::attach(daemon);
    let pane = client.shell_of(daemon);
    // Its sender waits for news, and not for the Hub.
    daemon.settle();
    daemon.settled_turns(0);
    let member = served(daemon, 0);
    let holders = Arc::strong_count(&member);
    daemon.with_hub(move |_, audience| {
        // Its reader is stuck with the first of these, and the others wait.
        client.request(nothing());
        client.request(rename(pane, "last words"));
        client.send(&ClientMsg::Detach);
        drop(client);
        // The sender meanwhile has something to tell, and finds that it is not read.
        member.send(Arc::new(DaemonMsg::Bell));
        wait_until("the sender to end", || Arc::strong_count(&member) < holders);
        then(audience);
    });
    wait_until("it to leave", || daemon.with_hub(|_, audience| audience.clients()) == 0);
}

/// Leaving does not wait for the daemon, which can be behind with what was typed just before. That it then
/// finds nobody to write to is no reason to leave the rest unread.
#[test]
fn what_a_client_sent_before_it_left_is_carried_out() {
    let daemon = daemon();
    leaves_while_the_daemon_is_behind(&daemon, |_| {});
    assert_eq!(daemon.panes()[0].name.as_deref(), Some("last words"));
}

#[test]
fn a_daemon_that_is_ending_carries_out_no_more_of_one_that_left() {
    let daemon = daemon();
    leaves_while_the_daemon_is_behind(&daemon, |audience| {
        // As `begin_end` does it.
        audience.send(&Arc::new(DaemonMsg::Bye { reason: "test".into() }));
        daemon.end.raise();
    });
    daemon.wake_for_the_end();
    assert_eq!(daemon.panes()[0].name, None);
}

#[test]
fn a_panic_of_the_keeper_costs_only_that_round() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(pane) = client.run("read x; exit 3") else {
        return;
    };
    client.ask(rename(pane, PANIC_ROUND)).unwrap();
    daemon.wake.raise();
    assert_eq!(daemon.reported(), Report::KeeperPanicked);
    client.ask(rename(pane, "well again")).unwrap();
    daemon.with_hub(|hub, _| hub.paste(pane, "\n"));
    client.panes_until("the exit code", |panes| panes[0].exit_code == Some(3));
}

#[test]
fn an_alert_that_a_panic_left_untold_is_told_once() {
    let daemon = daemon();
    let mut early = TestClient::attach(&daemon);
    early.sync();
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        daemon.with_hub(|hub, _| {
            hub.alert(None, LogLevel::Warn, "left over".into(), String::new());
            panic!("{PANIC}");
        })
    }));
    assert!(panicked.is_err());
    let mut late = TestClient::attach(&daemon);
    assert_eq!(attached(&mut late).1, ["left over"]);
    let asked = late.request(nothing());
    late.recv_until("the answer, with no alert before it", |msg| match msg {
        DaemonMsg::Alert(entry) => panic!("old news: {entry:?}"),
        DaemonMsg::Reply { id, .. } => (id == asked).then_some(()),
        _ => None,
    });
    early.recv_until("the alert", |msg| {
        matches!(msg, DaemonMsg::Alert(entry) if entry.title == "left over").then_some(())
    });
}

#[test]
fn a_client_that_leaves_keeps_the_panes() {
    let daemon = daemon();
    let mut leaving = TestClient::attach(&daemon);
    let pane = leaving.shell();
    leaving.send(&ClientMsg::Detach);
    leaving.drain();
    let mut vanished = TestClient::attach(&daemon);
    vanished.sync();
    drop(vanished);
    wait_until("both to leave", || daemon.members() == 0);
    let mut next = TestClient::attach(&daemon);
    next.sync();
    assert_eq!(ids(&next.panes), [pane]);
    assert!(!next.panes[0].exited);
    assert!(daemon.reports.try_recv().is_err(), "leaving is nothing to report");
}

// Requests.

/// The error of a program that cannot start names the `PATH` it was looked for on, which can hold anything.
#[test]
fn a_refusal_is_plain_text_of_a_limited_length() {
    let daemon = start(quiet(), SOON, |hub| hub.program = Some("no-such-program".into()));
    let mut client = TestClient::attach(&daemon);
    let refused = client
        .ask(Request::NewPane {
            kind: WireKind::Shell,
            cwd: temp(),
            name: None,
            args: vec![],
            env: vec![("PATH".into(), format!("/nowhere\u{1b}[2J/{}", "x".repeat(5000)))],
            size: SIZE,
        })
        .unwrap_err();
    assert!(refused.starts_with("cannot start `no-such-program`"), "{refused:?}");
    assert!(!refused.contains(char::is_control), "{refused:?}");
    assert!(refused.chars().count() <= 2000, "{}", refused.len());
}

#[test]
fn messages_are_validated() {
    let dir = TempDir::new("validated");
    let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
    let mut client = TestClient::attach(&daemon);
    let mut open = |cwd: String, name: Option<&str>, size| {
        let opened = client.ask(Request::NewPane {
            kind: WireKind::Shell,
            cwd,
            name: name.map(String::from),
            args: vec![],
            env: vec![("STALLDECK_TEST".into(), "x".into())],
            size,
        });
        opened.map(|_| client.panes.last().cloned().expect("a pane"))
    };
    let pane = open(temp(), Some("  a name that is longer than it may be "), (0, 5000)).unwrap();
    assert_eq!((pane.rows, pane.cols), (2, 1000));
    assert_eq!(pane.name.as_deref(), Some("a name that is longer th"));
    assert_eq!(open(temp(), Some("  "), SIZE).unwrap().name, None);
    let long = format!("/{}", "x".repeat(4096));
    let refused = open(long, None, SIZE).unwrap_err();
    assert_eq!(refused, "the folder's path is longer than 4096 bytes");
    let refused = open("sub".into(), None, SIZE).unwrap_err();
    assert_eq!(refused, "sub is not an absolute path");
    let refused = open("/no\u{1b}[2J\nwhere".into(), None, SIZE).unwrap_err();
    assert_eq!(refused, "/no[2Jwhere is not a directory");
    for args in [vec![String::new(); 1001], vec!["x".repeat(64 << 10); 3]] {
        let refused = client.ask(new_pane(WireKind::Shell, args)).unwrap_err();
        assert!(refused.starts_with("too many arguments"), "{refused}");
    }

    let layout = "that is not a layout name: use up to 64 letters, digits, . _ -";
    let save = |name: &str| Request::SaveLayout { name: name.into() };
    assert_eq!(client.ask(save("../x")), Err(layout.into()));
    assert_eq!(client.ask(load("../x")), Err(layout.into()));
    for req in [Request::Close { pane: 99 }, restart(99), rename(99, "x")] {
        assert_eq!(client.ask(req), Err("that pane is closed".into()));
    }
    client.ask(rename(pane.id, " lo\u{1b}g\ns\0 ")).unwrap();
    assert_eq!(client.panes[0].name.as_deref(), Some("logs"));

    // A message, then a request, with a number no version has.
    for unknown in [&[99][..], &[6, 1, 99]] {
        let mut odd = TestClient::attach(&daemon);
        send_raw(&odd.conn, unknown);
        odd.drain();
        assert!(matches!(
            daemon.reported(),
            Report::ClientDropped {
                why: Why::BadMessage,
                ..
            }
        ));
    }
    client.sync();
    assert_eq!(client.panes.len(), 2);
}

/// Has the shell in `pane` print the variables `vars` and waits for `rows`, one for each.
fn assert_vars(daemon: &Running, pane: PaneId, vars: &[&str], rows: &[&str]) {
    daemon.prompts(pane);
    let echoes: Vec<String> = vars.iter().map(|name| testing::echo_var(name)).collect();
    daemon.feed(pane, &format!("{}\n", echoes.join(" && ")));
    for row in rows {
        daemon.prints(pane, row);
    }
}

#[test]
fn every_request_that_starts_panes_brings_the_clients_variables() {
    let dir = TempDir::new("variables");
    save(&dir, "work", &[&temp(), "/"], 0);
    let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
    let mut client = TestClient::attach(&daemon);
    let requests = [new_pane(WireKind::Shell, vec![]), restart(1), load("work")];
    for (n, mut req) in requests.into_iter().enumerate() {
        let what = format!("{req:?}");
        let (Request::NewPane { env, .. } | Request::Restart { env, .. } | Request::LoadLayout { env, .. }) = &mut req
        else {
            panic!("{what} starts nothing");
        };
        // One of its own for each, so that none has it from the request before.
        let venv = format!("/client/{n}");
        *env = vec![
            ("VIRTUAL_ENV".into(), venv.clone()),
            ("STALLDECK_TEST".into(), "the client's".into()),
        ];
        client.ask(req).unwrap();
        let panes = ids(&client.panes);
        assert_eq!(panes.len(), if n == 2 { 2 } else { 1 }, "{what}");
        for &pane in &panes {
            let rows = [&format!("[{venv}]"), "[not set]"];
            assert_vars(&daemon, pane, &["VIRTUAL_ENV", "STALLDECK_TEST"], &rows);
            daemon.feed(pane, "exit\n");
        }
        client.panes_until("the exit", |panes| panes.iter().all(|p| p.exited));
        // The restart needs the pane, the layout needs that there is none.
        if n == 1 {
            client.ask(Request::Close { pane: panes[0] }).unwrap();
        }
    }
}

#[test]
fn the_clients_colour_flag_does_not_reach_panes() {
    let daemon = daemon();
    let conn = connect(&daemon);
    let mut hello = hello(PROTO_MAJOR, PROTO_MINOR);
    hello.term.depth = Depth::Mono;
    write_frame(&conn, &hello).unwrap();
    next_frame(&conn).unwrap();
    let mut client = TestClient::over(conn);
    let mut req = new_pane(WireKind::Shell, vec![]);
    let Request::NewPane { env, .. } = &mut req else {
        unreachable!()
    };
    // `VIRTUAL_ENV` shows that the pane does get what this client sends.
    let sent = [
        ("VIRTUAL_ENV", "/client/.venv"),
        ("NO_COLOR", "the client's"),
        ("COLORTERM", "the client's"),
        ("TERM", "dumb"),
    ];
    *env = sent.map(|(name, value)| (name.into(), value.into())).to_vec();
    let pane = pane_of(client.ask(req));
    let no_color = format!("[{}]", std::env::var("NO_COLOR").unwrap_or("not set".into()));
    let rows = ["[/client/.venv]", &no_color, "[truecolor]", "[xterm-256color]"];
    assert_vars(&daemon, pane, &sent.map(|(name, _)| name), &rows);
}

#[test]
fn two_clients_restart_one_pane_once() {
    let daemon = daemon();
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    let Some(mut pane) = clients[0].run("exit 0") else {
        return;
    };
    for _ in 0..5 {
        clients[0].panes_until("the exit", |panes| panes[0].id == pane && panes[0].exited);
        let together = Barrier::new(2);
        let answers = thread::scope(|scope| {
            let asking = clients.each_mut().map(|client| {
                scope.spawn(|| {
                    together.wait();
                    client.ask(restart(pane))
                })
            });
            asking.map(|asked| asked.join().unwrap())
        });
        let (done, refused): (Vec<_>, Vec<_>) = answers.into_iter().partition(Result::is_ok);
        assert_eq!((done.len(), refused.len()), (1, 1), "{done:?} {refused:?}");
        let new = pane_of(done.into_iter().next().unwrap());
        assert_eq!(ids(&daemon.panes()), [new]);
        // A shell without arguments: this time it has to be told to go.
        daemon.with_hub(|hub, _| hub.panes[0].kill());
        pane = new;
    }
}

/// Saves a layout of one shell in each of `folders`, the one at `focus` focused.
fn save(dir: &TempDir, name: &str, folders: &[&str], focus: usize) {
    let pane = |folder: &&str| SavedPane {
        kind: "shell".into(),
        cwd: folder.into(),
        name: None,
        session: None,
        command: Vec::new(),
        agent: None,
    };
    save_panes(dir, name, folders.iter().map(pane).collect(), focus);
}

/// Saves a layout of `panes`, the one at `focus` focused, with the grid.
fn save_panes(dir: &TempDir, name: &str, panes: Vec<SavedPane>, focus: usize) {
    let saved = Layout {
        version: layout::VERSION,
        panes,
        focus,
        grid: true,
        sidebar: false,
    };
    layout::save(dir.path(), name, &saved).unwrap();
}

#[test]
fn two_clients_load_a_layout_once() {
    let dir = TempDir::new("load-twice");
    save(&dir, "work", &[&temp(), "/"], 0);
    for _ in 0..5 {
        let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
        let clients = [(); 2].map(|()| TestClient::attach(&daemon));
        let together = &Barrier::new(2);
        let answers = thread::scope(|scope| {
            let asking = clients.map(|mut client| {
                scope.spawn(move || {
                    together.wait();
                    client.ask(load("work"))
                })
            });
            asking.map(|asked| asked.join().unwrap())
        });
        let done = answers.iter().filter(|a| a.is_ok()).count();
        assert_eq!((done, daemon.panes().len()), (1, 2), "{answers:?}");
    }
}

/// While a layout is loaded the deck is only a part of it: `last`, which may be the layout that is being
/// loaded, stays as it is, also when the daemon ends before all of it is there.
#[test]
fn a_load_that_is_cut_short_leaves_last_as_it_was() {
    // Held at the second start of three, and at the last one: what follows the end differs. And the end may
    // save and close the panes while that start is still held, which is the usual order on a SIGTERM.
    for (held_up, ends_first) in [(2, false), (3, false), (2, true)] {
        let dir = TempDir::new("load-cut");
        save(&dir, "last", &[&temp(), "/", &temp()], 0);
        let whole = layout::load(dir.path(), "last").unwrap();
        let (reached, starting) = channel();
        let (go_on, held) = channel::<()>();
        let (held, starts) = (Mutex::new(held), std::sync::atomic::AtomicUsize::new(0));
        let hold = move || {
            if starts.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1 == held_up {
                reached.send(()).unwrap();
                let _ = lock(&held).recv();
            }
        };
        let daemon = start(quiet(), SOON, |hub| {
            hub.layouts_dir = Some(dir.path().into());
            hub.on_spawn = Some(Arc::new(hold));
        });
        let mut client = TestClient::attach(&daemon);
        client.request(load("last"));
        starting.recv_timeout(SOON).expect("the start of a pane of the layout");
        daemon.daemon.shared.files.wait(SOON);
        assert_eq!(
            layout::load(dir.path(), "last").unwrap(),
            whole,
            "while held at start {held_up}"
        );

        daemon.daemon.shared.begin_end("a test is over");
        thread::scope(|scope| {
            if ends_first {
                scope.spawn(|| daemon.daemon.shutdown());
                wait_until("the end to close the panes", || daemon.panes().is_empty());
            }
            drop(go_on);
        });
        wait_until("the load to be over", || {
            daemon.with_hub(|_, audience| audience.begin_load().is_some())
        });
        daemon.daemon.shutdown();
        assert_eq!(
            layout::load(dir.path(), "last").unwrap(),
            whole,
            "after the end, held at start {held_up}"
        );
    }
}

/// What another client opens while a load looks for its file is kept as `last` when the load then fails.
#[test]
fn a_load_that_fails_keeps_what_was_opened_meanwhile() {
    let dir = TempDir::new("load-failed");
    let (reached, looking) = channel();
    let (go_on, held) = channel::<()>();
    let held = Mutex::new(held);
    let daemon = start(quiet(), SOON, |hub| {
        hub.layouts_dir = Some(dir.path().into());
        hub.on_load = Some(Arc::new(move || {
            reached.send(()).unwrap();
            let _ = lock(&held).recv();
        }));
    });
    TestClient::attach(&daemon).request(load("none"));
    let mut other = TestClient::attach(&daemon);
    looking.recv_timeout(SOON).expect("the load");
    other.ask(new_pane(WireKind::Shell, vec![])).unwrap();
    daemon.daemon.shared.files.wait(SOON);
    assert!(layout::load(dir.path(), "last").is_err(), "held while the load looks");
    drop(go_on);
    wait_until("the pane to be kept", || {
        layout::load(dir.path(), "last").is_ok_and(|last| last.panes.len() == 1)
    });
}

/// Once a load has gone through, the deck is what was asked for and is kept as `last`.
#[test]
fn a_loaded_layout_is_kept_as_last() {
    let dir = TempDir::new("load-kept");
    save(&dir, "last", &[&temp()], 0);
    save(&dir, "work", &[&temp(), "/"], 1);
    let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
    TestClient::attach(&daemon).ask(load("work")).unwrap();
    daemon.daemon.shared.files.wait(SOON);
    assert_eq!(layout::load(dir.path(), "last").unwrap().panes.len(), 2);
}

/// A pane that a load could not open is not gone from `last` for that: an agent that is missing from `PATH`, or
/// a disk that is not mounted, is there again the next time. Only a pane that somebody opens or closes after it
/// makes the deck what `last` is, and then the whole is in `previous`.
#[test]
fn a_load_that_skipped_a_pane_leaves_last_as_it_was() {
    for opens_one in [false, true] {
        let dir = TempDir::new("load-skipped");
        save(&dir, "last", &[&temp(), "/definitely/not/here"], 0);
        let whole = layout::load(dir.path(), "last").unwrap();
        let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
        let mut client = TestClient::attach(&daemon);
        client.ask(load("last")).unwrap();
        daemon.daemon.shared.files.wait(SOON);
        assert_eq!(layout::load(dir.path(), "last").unwrap(), whole, "after the load");
        if opens_one {
            client.ask(new_pane(WireKind::Shell, vec![])).unwrap();
            wait_until("the deck to be kept", || {
                layout::load(dir.path(), "previous").is_ok_and(|previous| previous == whole)
            });
            daemon.daemon.shared.files.wait(SOON);
            assert_eq!(layout::load(dir.path(), "last").unwrap().panes.len(), 2);
        } else {
            daemon.daemon.shutdown();
            assert_eq!(layout::load(dir.path(), "last").unwrap(), whole, "after the end");
        }
    }
}

/// After an orderly end `panes.json` lists what still runs, and the next daemon has nothing to tell of.
#[test]
fn the_end_takes_the_ended_programs_off_the_list() {
    let dir = TempDir::new("end-list");
    let daemon = start(quiet(), SOON, |hub| hub.state_dir = Some(dir.path().into()));
    TestClient::attach(&daemon)
        .ask(new_pane(WireKind::Shell, vec![]))
        .unwrap();
    let listed = || {
        let json = std::fs::read_to_string(dir.path().join("panes.json")).unwrap();
        let file: serde_json::Value = serde_json::from_str(&json).unwrap();
        file["programs"].as_array().unwrap().len()
    };
    daemon.daemon.shared.files.wait(SOON);
    assert_eq!(listed(), 1);
    daemon.daemon.shutdown();
    assert_eq!(listed(), 0);
}

/// Whether the Hub's lock is to be had, asked from a thread that must not hold it. Another one that
/// has it for a moment is waited for.
fn hub_is_free(shared: &Weak<Shared>) -> bool {
    let shared = shared.upgrade().expect("a daemon that is served");
    let end = Instant::now() + Duration::from_secs(5);
    while shared.hub.try_lock().is_err() {
        if Instant::now() > end {
            return false;
        }
        thread::sleep(Duration::from_millis(1));
    }
    true
}

#[test]
fn a_program_is_started_without_the_hubs_lock() {
    let dir = TempDir::new("start-unlocked");
    save(&dir, "work", &[&temp()], 0);
    let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
    let (tell, told) = channel();
    let shared = Arc::downgrade(&daemon.daemon.shared);
    daemon.with_hub(|hub, _| {
        hub.on_spawn = Some(Arc::new(move || {
            let _ = tell.send(hub_is_free(&shared));
        }));
    });
    let mut client = TestClient::attach(&daemon);
    assert!(client.ask(load("work")).is_ok());
    assert_eq!(told.recv_timeout(SOON), Ok(true), "a layout's pane");
    let pane = client.shell();
    assert_eq!(told.recv_timeout(SOON), Ok(true), "a new pane");
    daemon.with_hub(|hub, _| hub.panes[1].kill());
    client.panes_until("the exit", |panes| panes[1].exited);
    client.ask(restart(pane)).unwrap();
    assert_eq!(told.recv_timeout(SOON), Ok(true), "a restart");
}

#[test]
fn a_program_is_ended_without_the_hubs_lock() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let (tell, told) = channel();
    let watch = |pane: PaneId| {
        let (tell, shared) = (tell.clone(), Arc::downgrade(&daemon.daemon.shared));
        daemon.with_hub(|hub, _| {
            let pane = hub.panes.iter_mut().find(|p| p.id == pane).expect("the pane");
            pane.on_drop = Some(Box::new(move || {
                let _ = tell.send(hub_is_free(&shared));
            }));
        });
    };
    let [closed, restarted, left] = [(); 3].map(|()| client.shell());
    [closed, restarted, left].into_iter().for_each(&watch);
    client.ask(Request::Close { pane: closed }).unwrap();
    assert_eq!(told.recv_timeout(SOON), Ok(true), "a pane that is closed");
    daemon.with_hub(|hub, _| hub.panes[0].kill());
    client.panes_until("the exit", |panes| panes[0].exited);
    client.ask(restart(restarted)).unwrap();
    assert_eq!(told.recv_timeout(SOON), Ok(true), "the old one after a restart");
    daemon.daemon.shutdown();
    assert_eq!(told.recv_timeout(SOON), Ok(true), "one that is left at the end");
}

#[test]
fn a_layout_is_loaded_by_v2s_rules() {
    let dir = TempDir::new("load");
    save(&dir, "work", &[&temp(), "/definitely/not/here", "/"], 1);
    let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
    let mut client = TestClient::attach(&daemon);
    assert!(
        client
            .ask(load("none"))
            .unwrap_err()
            .starts_with("no layout named `none`")
    );
    let loaded = client.ask(load("work"));
    let open = daemon.panes();
    assert_eq!(
        open.iter().map(|p| p.cwd.clone()).collect::<Vec<_>>(),
        [temp(), "/".into()]
    );
    // The focused pane did not open: the one before it. And the next client starts from there.
    let ui = UiState {
        focus: Some(open[0].id),
        grid: true,
        sidebar: false,
    };
    assert_eq!(loaded, Ok(ReplyBody::Loaded { ui }));
    assert_eq!(attached(&mut TestClient::attach(&daemon)).0, ui);

    let refused = client.ask(load("work")).unwrap_err();
    assert!(refused.starts_with("a daemon is running with 2 panes"), "{refused}");
    for pane in ids(&open) {
        client.ask(Request::Close { pane }).unwrap();
    }
    assert!(client.ask(load("work")).is_ok(), "the first load is over");
}

#[test]
fn a_layout_of_endless_texts_harms_no_client() {
    let dir = TempDir::new("endless");
    let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
    let [mut asking, mut other] = [(); 2].map(|()| TestClient::attach(&daemon));
    // Close to all that a layout can hold.
    let huge = "x".repeat(900 << 10);
    let shell = SavedPane {
        kind: "shell".into(),
        cwd: temp().into(),
        name: None,
        session: None,
        command: Vec::new(),
        agent: None,
    };
    let kind = SavedPane {
        kind: huge.clone(),
        ..shell.clone()
    };
    let cwd = SavedPane {
        cwd: format!("/{huge}").into(),
        ..shell.clone()
    };
    // A session id is no reason to refuse the pane that carries it, so a long one goes with the long name.
    let name = SavedPane {
        session: Some("x".repeat(64 << 10)),
        name: Some(huge),
        ..shell
    };
    for (called, pane) in [("kind", kind), ("cwd", cwd), ("name", name)] {
        save_panes(&dir, called, vec![pane], 0);
    }
    // Kept whole, the alerts of so many loads would not fit the first messages of a client.
    for n in 0..21 {
        let ui = UiState {
            focus: None,
            grid: true,
            sidebar: false,
        };
        let loaded = asking.ask(load(["kind", "cwd"][n % 2]));
        assert_eq!(loaded, Ok(ReplyBody::Loaded { ui }), "no pane of it opens");
    }
    let mut late = TestClient::attach(&daemon);
    let log = late.recv_until("Attached", |msg| match msg {
        DaemonMsg::Attached { log, .. } => Some(log),
        _ => None,
    });
    assert_eq!(log.len(), 21);
    assert!(log.iter().all(|entry| entry.body.len() < 300));

    assert!(asking.ask(load("name")).is_ok());
    for client in [&mut asking, &mut other, &mut late] {
        client.sync();
        let names: Vec<_> = client.panes.iter().map(|p| p.name.clone()).collect();
        assert!(names == [Some("x".repeat(24))], "it is cut to what a name can be");
    }
    assert!(
        daemon.reports.try_recv().is_err(),
        "nobody was dropped and nothing left out"
    );
}

#[test]
fn a_layout_is_saved_with_the_view_of_the_client_that_asks() {
    let dir = TempDir::new("save-view");
    let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
    let [mut a, mut b, mut silent] = [(); 3].map(|()| TestClient::attach(&daemon));
    let panes = [(); 3].map(|()| a.shell());
    a.view(Some(panes[1]), true, true);
    a.sync();
    b.view(Some(panes[2]), false, false);
    b.sync();
    let saved = |client: &mut TestClient, name: &str| {
        let file = dir.path().join(format!("{name}.json"));
        let answer = client.ask(Request::SaveLayout { name: name.into() });
        assert_eq!(answer, Ok(ReplyBody::Saved(file.to_str().unwrap().into())));
        let l = layout::load(dir.path(), name).unwrap();
        assert_eq!(l.panes.len(), 3);
        (l.focus, l.grid, l.sidebar)
    };
    assert_eq!(saved(&mut a, "a"), (1, true, true));
    assert_eq!(saved(&mut b, "b"), (2, false, false));
    assert_eq!(saved(&mut silent, "c"), (2, false, false), "the last one reported");
}

/// A client of another version may ask for it. What the daemon keeps there is to stay the last deck.
#[test]
fn no_client_saves_a_layout_as_last() {
    let dir = TempDir::new("save-last");
    let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
    let mut client = TestClient::attach(&daemon);
    client.shell();
    for name in ["last", "Last"] {
        let refused = client.ask(Request::SaveLayout { name: name.into() }).unwrap_err();
        assert!(refused.contains("another name"), "{refused}");
    }
}

#[test]
fn a_restart_keeps_the_remembered_focus() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(exited) = client.run("exit 0") else { return };
    let (middle, last) = (client.shell(), client.shell());
    let focus = || attached(&mut TestClient::attach(&daemon)).0.focus;
    client.view(Some(exited), false, true);
    client.panes_until("the exit", |panes| panes[0].exited);
    let new = pane_of(client.ask(restart(exited)));
    assert_eq!(focus(), Some(new));
    // A report that was on its way brings the old one back for nobody.
    client.view(Some(exited), true, true);
    client.sync();
    assert_eq!(focus(), Some(new));
    // A closed pane's focus goes to the one in its place, then to the last, then nowhere.
    client.ask(Request::Close { pane: new }).unwrap();
    assert_eq!(focus(), Some(middle));
    client.view(Some(last), true, true);
    client.ask(Request::Close { pane: last }).unwrap();
    assert_eq!(focus(), Some(middle));
    client.ask(Request::Close { pane: middle }).unwrap();
    assert_eq!(focus(), None);
}

#[test]
fn a_late_report_leaves_a_client_its_own_focus() {
    let dir = TempDir::new("own-focus");
    let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
    let [mut a, mut b] = [(); 2].map(|()| TestClient::attach(&daemon));
    let other = a.shell();
    let Some(exited) = a.run("exit 0") else { return };
    a.view(Some(exited), false, true);
    a.sync();
    b.view(Some(other), false, true);
    b.panes_until("the exit", |panes| panes.len() == 2 && panes[1].exited);
    let new = pane_of(b.ask(restart(exited)));
    let saved = |client: &mut TestClient| {
        client.ask(Request::SaveLayout { name: "now".into() }).unwrap();
        layout::load(dir.path(), "now").unwrap().focus
    };
    assert_eq!(saved(&mut a), 1, "it follows the restart of another client");
    // This was on its way when the pane was restarted.
    a.view(Some(exited), false, true);
    assert_eq!(saved(&mut a), 1, "its own focus, not the one of the other client");
    assert_eq!(ids(&daemon.panes()), [other, new]);
}

// Screens.

#[test]
fn attach_gets_panes_and_a_full_frame() {
    let daemon = daemon();
    let mut first = TestClient::attach(&daemon);
    let Some(pane) = first.run("printf 'one\\ntwo'; sleep 30") else {
        return;
    };
    daemon.prints(pane, "two");
    let mut client = TestClient::attach(&daemon);
    client.sync();
    assert_eq!(ids(&client.panes), [pane]);
    assert!(client.mirror.get(pane).is_none(), "it has not said what it shows");
    client.show(&[pane], SIZE);
    let picture = client.picture_until(pane, "a frame", |_| true);
    assert!(picture.full);
    assert_eq!(picture.size(), SIZE);
    assert_eq!(picture.rows()[..3], ["one", "two", ""]);
    assert_eq!((picture.frame.cursor, picture.offset), (Some((1, 3)), 0));
    first.sync();
    assert!(first.mirror.get(pane).is_none(), "nor has the other one");
}

#[test]
fn two_clients_see_the_same_pane() {
    let daemon = daemon();
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    let pane = clients[0].shell_of(&daemon);
    for client in &clients {
        client.show(&[pane], SIZE);
    }
    clients[1].type_line(pane, "echo both");
    let pictures = clients.each_mut().map(|client| {
        client.picture_until(pane, "the row", |p| p.has("both"));
        client.picture_settles(&daemon, pane)
    });
    assert_eq!(pictures[0].frame, pictures[1].frame);
}

#[test]
fn detach_keeps_the_pane_running() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(pane) = client.run("i=0; while [ $i -lt 6000 ]; do i=$((i+1)); echo $i; sleep 0.01; done") else {
        return;
    };
    let count = |client: &mut TestClient, from: u32| {
        client.show(&[pane], SIZE);
        let picture = client.picture_until(pane, "the counter", |p| p.last().parse().is_ok_and(|n: u32| n > from));
        picture.last().parse::<u32>().unwrap()
    };
    let before = count(&mut client, 5);
    drop(client);
    wait_until("it to leave", || daemon.members() == 0);
    let mut again = TestClient::attach(&daemon);
    again.sync();
    assert_eq!(ids(&again.panes), [pane]);
    // And it goes on counting.
    count(&mut again, before);
}

/// Prints 50 numbered lines, and one more for each line it reads.
const NUMBERED: &str = "stty -echo; seq -f 'line %g' 50; i=50; while read x; do i=$((i+1)); echo line $i; done";

#[test]
fn a_scrolled_view_stays_on_its_text_over_the_wire() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(pane) = client.run(NUMBERED) else { return };
    client.show(&[pane], (10, 40));
    client.picture_until(pane, "the lines", |p| p.has("line 50"));
    client.scroll(pane, 10);
    let before = client.picture_until(pane, "the step", |p| p.offset > 0);
    // The rows 42 to 50 and the empty one with the cursor, ten rows up.
    assert_eq!((before.offset, before.top().as_str()), (10, "line 32"));
    assert_eq!(before.frame.cursor, None);
    for printed in 1..=30 {
        daemon.feed(pane, "\n");
        // Every picture on the way, not only the last one.
        let picture = client.picture_until(pane, "the offset to grow", |p| {
            assert_eq!(p.rows(), before.rows(), "at {} rows back", p.offset);
            p.offset == 10 + printed
        });
        assert_eq!(picture.history, before.history + printed);
    }
}

#[test]
fn a_step_moves_only_the_view_of_its_client() {
    let daemon = daemon();
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    let Some(pane) = clients[0].run(NUMBERED) else {
        return;
    };
    for client in &mut clients {
        client.show(&[pane], (10, 40));
        client.picture_until(pane, "the lines", |p| p.has("line 50"));
    }
    let [scrolled, other] = &mut clients;
    scrolled.scroll(pane, i32::MAX);
    let top = scrolled.picture_until(pane, "the oldest row", |p| p.offset > 0);
    assert_eq!((top.offset, top.top().as_str()), (top.history, "line 1"));
    // One down counts from the oldest row, however far up the step before went.
    scrolled.scroll(pane, -1);
    scrolled.picture_until(pane, "a step down", |p| {
        p.offset == top.offset - 1 && p.top() == "line 2"
    });
    // What the pane prints next is on the live screen of the other one, and on no screen of this.
    daemon.feed(pane, "\n");
    let live = other.picture_until(pane, "the next line", |p| {
        assert_eq!(p.offset, 0);
        p.has("line 51")
    });
    assert_eq!(live.offset, 0);
    let still = scrolled.picture_until(pane, "the offset to grow", |p| p.offset == top.offset);
    assert!(still.top() == "line 2" && !still.has("line 51"));
    scrolled.scroll(pane, i32::MIN);
    scrolled.picture_until(pane, "the live screen", |p| p.offset == 0 && p.has("line 51"));
}

#[test]
fn a_pane_shown_again_gets_only_what_changed() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(pane) = client.run("stty -echo; echo ready; while read x; do echo more; done") else {
        return;
    };
    let other = client.shell_of(&daemon);
    client.show(&[pane, other], SIZE);
    daemon.prints(pane, "ready");
    let before = client.picture_settles(&daemon, pane);
    client.show(&[other], SIZE);
    client.sync();
    daemon.feed(pane, "\n");
    daemon.prints(pane, "more");
    // Something the client does see has come after it.
    client.type_line(other, "echo seen");
    client.picture_until(other, "a row of the other pane", |p| p.has("seen"));
    assert_eq!(
        client.picture(pane).seq,
        before.seq,
        "nothing of a pane it does not show"
    );
    client.show(&[pane, other], SIZE);
    let after = client.picture_until(pane, "the row it missed", |p| p.has("more"));
    assert_eq!((after.seq, after.full, after.sent), (before.seq + 1, false, 1));
    assert_eq!(after.rows()[..2], ["ready", "more"]);
}

#[test]
fn what_is_printed_right_after_a_look_is_not_missed() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(pane) = client.run("printf ready; sleep 30") else {
        return;
    };
    daemon.prints(pane, "ready");
    daemon.settle();
    // The terminal echoes one letter in one piece. A second change would have the sender look once
    // more whatever it took the first one for.
    let shared = Arc::downgrade(&daemon.daemon.shared);
    let printed = AtomicBool::new(false);
    daemon.on_looked(move |_, _| {
        if !printed.swap(true, Ordering::Relaxed) {
            let shared = shared.upgrade().expect("a daemon that is served");
            let rev = || shared.with_hub(|hub, _| hub.pane(pane).expect("the pane").rev());
            let before = rev();
            shared.with_hub(|hub, _| hub.paste(pane, "Q"));
            wait_until("the change", || rev() > before);
        }
    });
    client.show(&[pane], SIZE);
    client.picture_until(pane, "the change", |p| p.last() == "readyQ");
}

#[test]
fn resync_gets_a_full_frame() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(pane) = client.run("printf ready; sleep 30") else {
        return;
    };
    client.show(&[pane], SIZE);
    client.picture_until(pane, "the text", |p| p.has("ready"));
    // Nothing else is on its way that has the sender look at the pane.
    daemon.settled_turns(0);
    client.sync();
    daemon.settled_turns(0);
    let before = client.picture(pane);
    client.send(&ClientMsg::Resync { pane });
    client.send(&ClientMsg::Resync { pane: 99 });
    let after = client.picture_until(pane, "the next frame", |p| p.seq > before.seq);
    assert!(after.full && after.seq == before.seq + 1);
    assert_eq!(after.frame, before.frame);
    client.sync();
    thread::sleep(2 * view::LOOK_GAP);
    client.sync();
    assert_eq!(client.picture(pane).seq, after.seq, "it is sent once");
}

#[test]
fn a_restarted_pane_is_shown_by_its_new_id() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(old) = client.run("echo old; exit 0") else {
        return;
    };
    client.show(&[old], SIZE);
    client.picture_until(old, "the old one", |p| p.has("old"));
    client.panes_until("the exit", |panes| panes[0].exited);
    let new = pane_of(client.ask(restart(old)));
    assert_ne!(new, old);
    let last = client.picture(old).seq;
    daemon.prompts(new);
    // It types to the new one before it shows it.
    client.type_line(new, "echo new");
    daemon.prints(new, "new");
    client.sync();
    assert!(client.mirror.get(new).is_none(), "it still shows the old one");
    client.show(&[old, new], (30, 90));
    client.picture_until(new, "the new one", |p| p.has("new") && p.size() == (30, 90));
    client.sync();
    assert_eq!(client.picture(old).seq, last, "the old id is left out");
    assert_eq!(daemon.panes()[0].rows, 30);
}

#[test]
fn frames_of_a_closed_pane_stop_with_the_list_that_has_it_no_more() {
    let daemon = daemon();
    let mut watching = TestClient::attach(&daemon);
    let mut closing = TestClient::attach(&daemon);
    for _ in 0..25 {
        let Some(flooding) = closing.run("i=0; while [ $i -lt 10000000 ]; do echo $((i+=1)); done") else {
            return;
        };
        watching.panes_until("the pane", |panes| ids(panes) == [flooding]);
        watching.show(&[flooding], SIZE);
        watching.picture_until(flooding, "a frame", |_| true);
        closing.ask(Request::Close { pane: flooding }).unwrap();
        // That a frame is of a pane in the list is checked for each one that is read.
        watching.panes_until("the list without it", <[_]>::is_empty);
        watching.sync();
    }
}

// Input.

#[test]
fn input_is_echoed_in_a_frame() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let pane = client.shell_of(&daemon);
    client.show(&[pane], SIZE);
    client.type_line(pane, "echo hi");
    // The line that was typed has more on it.
    client.picture_until(pane, "the answer", |p| p.has("hi"));
}

/// Shows what it reads, spelled out by `cat -v`, once its screen says `ready`.
const SPELLED: &str = "stty raw -echo; printf 'ready '; exec cat -v";

#[test]
fn a_key_release_types_nothing() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(pane) = client.run(&format!("seq 50; {SPELLED}")) else {
        return;
    };
    client.show(&[pane], (10, 40));
    client.picture_until(pane, "the program", |p| p.last() == "ready");
    client.scroll(pane, 5);
    client.picture_until(pane, "the step", |p| p.offset == 5);
    let of = |c, kind| {
        let mut key = KeyEvent::from(KeyCode::Char(c));
        key.kind = kind;
        key
    };
    client.key(pane, of('a', KeyEventKind::Release));
    client.sync();
    daemon.feed(pane, "b");
    daemon.prints(pane, "ready b");
    client.sync();
    assert_eq!(client.picture(pane).offset, 5, "nor does it move the view");
    client.key(pane, of('c', KeyEventKind::Press));
    client.key(pane, of('c', KeyEventKind::Release));
    client.key(pane, of('d', KeyEventKind::Repeat));
    client.picture_until(pane, "the others", |p| p.offset == 0 && p.has("ready bcd"));
}

/// A client that shows a pane which runs `script`, once its screen says `ready`.
fn ready(daemon: &Running, script: &str) -> Option<(TestClient, PaneId)> {
    let mut client = TestClient::attach(daemon);
    let pane = client.run(script)?;
    client.show(&[pane], (10, 40));
    client.picture_until(pane, "the program", |p| p.has("ready"));
    Some((client, pane))
}

fn wheel(client: &TestClient, pane: PaneId, up: bool, (row, col): (u16, u16)) {
    client.send(&ClientMsg::Wheel { pane, up, row, col });
}

#[test]
fn a_program_that_asked_for_the_mouse_is_told_of_the_wheel() {
    let daemon = daemon();
    let asked = "stty raw -echo; printf '\\033[?1049h\\033[?1000h\\033[?1006hready '; exec cat -v";
    let Some((mut client, pane)) = ready(&daemon, asked) else {
        return;
    };
    wheel(&client, pane, true, (2, 3));
    client.picture_until(pane, "the report", |p| p.has("ready ^[[<64;4;3M"));
    // A cell beside the screen is the nearest one on it.
    wheel(&client, pane, false, (u16::MAX, u16::MAX));
    client.picture_until(pane, "the other one", |p| p.has("ready ^[[<64;4;3M^[[<65;40;10M"));
}

#[test]
fn the_wheel_is_arrow_keys_for_a_full_screen_that_wants_no_mouse() {
    let daemon = daemon();
    let script = "stty raw -echo; printf '\\033[?1049hready '; exec cat -v";
    let Some((mut client, pane)) = ready(&daemon, script) else {
        return;
    };
    wheel(&client, pane, true, (0, 0));
    client.picture_until(pane, "the arrows", |p| p.has("ready ^[[A^[[A^[[A"));
    wheel(&client, pane, false, (0, 0));
    client.picture_until(pane, "and down", |p| p.has("ready ^[[A^[[A^[[A^[[B^[[B^[[B"));
}

#[test]
fn the_wheel_moves_through_the_history_of_any_other_program() {
    let daemon = daemon();
    let Some((mut client, pane)) = ready(&daemon, &format!("seq 50; {SPELLED}")) else {
        return;
    };
    wheel(&client, pane, true, (0, 0));
    client.picture_until(pane, "the step", |p| p.offset == 3);
    wheel(&client, pane, false, (0, 0));
    client.picture_until(pane, "back", |p| p.offset == 0);
    client.sync();
    assert_eq!(client.picture(pane).last(), "ready", "nothing was typed");
}

/// The rows of a picture with what is marked in brackets.
fn marked(picture: &Picture) -> Vec<String> {
    let row = |row: &crate::frame::Row| {
        let text: String = row
            .runs
            .iter()
            .map(|run| match run.attrs.inverse {
                true => format!("[{}]", run.text),
                false => run.text.clone(),
            })
            .collect();
        text.trim_end().to_string()
    };
    picture.frame.lines.iter().map(row).collect()
}

#[test]
fn a_search_marks_the_match_for_that_client_alone_and_holds_its_view_there() {
    let daemon = daemon();
    let [mut first, mut second] = [(); 2].map(|()| TestClient::attach(&daemon));
    // With no echo a typed line is printed once, so it is known how many rows the output adds.
    let Some(pane) = first.run("seq 1000 1200; stty -echo; printf 'ready '; exec cat") else {
        return;
    };
    daemon.prints(pane, "ready");
    shows(&mut first, pane, (20, 60));
    shows(&mut second, pane, (20, 60));
    let find = |client: &mut TestClient, older| {
        let pattern = "110".into();
        client.send(&ClientMsg::Mark {
            pane,
            op: MarkOp::Find { pattern, older },
        });
        client.recv_until("the answer", |msg| match msg {
            DaemonMsg::Found { at, of, .. } => Some((at, of)),
            _ => None,
        })
    };
    // 1100 to 1109, and 1110.
    assert_eq!(find(&mut first, true), (1, 11));
    let found = first.picture_until(pane, "the match", |p| marked(p).iter().any(|r| r == "1[110]"));
    assert_eq!(find(&mut first, true), (2, 11));
    assert_eq!(find(&mut first, false), (1, 11));
    second.picture_until(pane, "no marks", |p| p.offset == 0 && !marked(p).concat().contains('['));

    // What comes now does not move the first one's view.
    for line in ["1", "2", "3"] {
        second.type_line(pane, line);
    }
    second.picture_until(pane, "what was typed", |p| p.has("3"));
    let held = first.picture_until(pane, "the same text", |p| p.offset == found.offset + 3);
    assert_eq!(marked(&held), marked(&found));
    // A step moves it, and the marks stay on their text.
    first.scroll(pane, 1);
    let stepped = first.picture_until(pane, "one row up", |p| p.offset == held.offset + 1);
    assert_eq!(marked(&stepped)[1..], marked(&held)[..19]);

    first.send(&ClientMsg::Mark {
        pane,
        op: MarkOp::Clear,
    });
    first.picture_until(pane, "the live screen", |p| {
        p.offset == 0 && !marked(p).concat().contains('[')
    });
}

/// What the daemon says was copied.
fn copied(client: &mut TestClient, pane: PaneId) -> String {
    client.send(&ClientMsg::Mark { pane, op: MarkOp::Copy });
    client.recv_until("the text", |msg| match msg {
        DaemonMsg::Copied { text, .. } => Some(text),
        _ => None,
    })
}

#[test]
fn what_is_selected_with_the_keys_or_the_mouse_is_marked_and_sent_back_as_text() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(pane) = client.run("seq 1000 1200; printf 'ready '; exec cat") else {
        return;
    };
    daemon.prints(pane, "ready");
    shows(&mut client, pane, (20, 60));
    let mark = |client: &TestClient, op| client.send(&ClientMsg::Mark { pane, op });

    // The cursor starts on the program's, at the end of `ready `.
    mark(&client, MarkOp::Cursor);
    client.picture_until(pane, "the cursor", |p| p.frame.cursor == Some((19, 6)));
    for motion in [Motion::Up, Motion::LineStart] {
        mark(&client, MarkOp::Move(motion));
    }
    mark(&client, MarkOp::Select { lines: true });
    mark(&client, MarkOp::Move(Motion::Up));
    client.picture_until(pane, "two lines marked", |p| {
        let rows = marked(p);
        rows[17].starts_with("[1199 ") && rows[18].starts_with("[1200 ") && rows[19] == "ready"
    });
    assert_eq!(copied(&mut client, pane), "1199\n1200");
    mark(&client, MarkOp::Clear);
    client.picture_until(pane, "the marks gone", |p| !marked(p).concat().contains('['));

    // With the mouse: dragged above the view, which moves, and let go of when the text is asked for.
    mark(
        &client,
        MarkOp::Press {
            row: 0,
            col: 3,
            unit: PickUnit::Cell,
        },
    );
    mark(&client, MarkOp::Drag { row: -2, col: 0 });
    client.picture_until(pane, "two rows up", |p| {
        p.offset == 2 && marked(p)[0].starts_with("[1180 ")
    });
    assert_eq!(copied(&mut client, pane), "1180\n1181\n1182");
    // The drag has moved the view, which stays there, unheld: output moves it no more than any other.
    client.picture_until(pane, "the same view", |p| {
        p.offset == 2 && marked(p)[2].starts_with("[1182")
    });
    mark(&client, MarkOp::Clear);
    client.picture_until(pane, "the marks gone", |p| !marked(p).concat().contains('['));
    client.scroll(pane, i32::MIN);
    client.picture_until(pane, "the live screen", |p| p.offset == 0);

    // A drag that does not move the view lets it go back to the live screen, the mark staying on its text.
    mark(
        &client,
        MarkOp::Press {
            row: 19,
            col: 0,
            unit: PickUnit::Word,
        },
    );
    client.picture_until(pane, "the word", |p| marked(p)[19] == "[ready]");
    assert_eq!(copied(&mut client, pane), "ready");
    for line in ["a", "b"] {
        client.type_line(pane, line);
    }
    client.picture_until(pane, "no mark after typing", |p| !marked(p).concat().contains('['));
}

#[test]
fn a_client_is_told_when_a_resize_drops_its_selection() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(pane) = client.run("printf 'ready '; exec cat") else {
        return;
    };
    daemon.prints(pane, "ready");
    shows(&mut client, pane, (20, 60));
    let mark = |client: &TestClient, op| client.send(&ClientMsg::Mark { pane, op });
    mark(&client, MarkOp::Cursor);
    mark(&client, MarkOp::Select { lines: true });
    client.picture_until(pane, "the line marked", |p| marked(p)[0].starts_with("[ready "));
    client.show(&[pane], (20, 50));
    client.recv_until("word that the marks are gone", |msg| {
        (msg == DaemonMsg::Unmarked { pane }).then_some(())
    });
    assert_eq!(copied(&mut client, pane), "");
}

#[test]
fn a_pane_that_asked_for_the_kitty_protocol_is_typed_to_in_it() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    // What Codex asks for: disambiguated codes, releases, shifted keys. The releases are not granted.
    let script = "stty raw -echo; printf '\\033[>7u\\033[?uready '; exec cat -v";
    let Some(pane) = client.run(script) else { return };
    daemon.prints(pane, "ready ^[[?5u");
    client.key(
        pane,
        KeyEvent::new(KeyCode::Enter, crossterm::event::KeyModifiers::SHIFT),
    );
    daemon.prints(pane, "ready ^[[?5u^[[13;2u");
}

#[test]
fn shift_enter_types_a_line_feed_where_nothing_was_asked_for() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let script = "stty raw -echo; printf 'ready '; head -c 1 | od -An -tx1; exec cat";
    let Some(pane) = client.run(script) else { return };
    daemon.prints(pane, "ready");
    client.key(
        pane,
        KeyEvent::new(KeyCode::Enter, crossterm::event::KeyModifiers::SHIFT),
    );
    daemon.prints(pane, "ready  0a");
}

#[test]
fn a_paste_is_bracketed_by_the_panes_mode() {
    let script = "stty raw -echo; printf 'ready '; head -c 3 | cat -v; printf ' \\033[?2004hset '; exec cat -v";
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(pane) = client.run(script) else { return };
    client.show(&[pane], SIZE);
    client.picture_until(pane, "the program", |p| p.has("ready"));
    client.paste(pane, "a\nb");
    client.picture_until(pane, "the mode", |p| p.has("ready a^Mb set"));
    client.paste(pane, "a\nb");
    client.picture_until(pane, "the second paste", |p| p.has("ready a^Mb set ^[[200~a^Mb^[[201~"));
}

#[test]
fn typing_brings_the_typists_view_back_to_the_live_screen() {
    let daemon = daemon();
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    let Some(pane) = clients[0].run(NUMBERED) else {
        return;
    };
    for client in &mut clients {
        client.show(&[pane], (10, 40));
        client.picture_until(pane, "the lines", |p| p.has("line 50"));
    }
    let [typist, other] = &mut clients;
    other.scroll(pane, 7);
    let held = other.picture_until(pane, "the step", |p| p.offset == 7);
    for (printed, input) in (1..).zip(["key", "paste"]) {
        typist.scroll(pane, 7);
        typist.picture_until(pane, "the step", |p| p.offset == 7);
        match input {
            "key" => typist.key(pane, KeyCode::Enter.into()),
            _ => typist.paste(pane, "\n"),
        }
        let line = format!("line {}", 50 + printed);
        typist.picture_until(pane, "the live screen", |p| p.offset == 0 && p.has(&line));
        other.picture_until(pane, "the offset to grow", |p| {
            assert_eq!(p.rows(), held.rows(), "the other one's view stays");
            p.offset == 7 + printed
        });
    }
}

#[test]
fn typing_to_a_silent_program_brings_back_the_view_of_that_pane_only() {
    let silent = "stty -echo; seq 50; printf up; sleep 30";
    let daemon = daemon();
    daemon.polled();
    let mut client = TestClient::attach(&daemon);
    let (Some(pane), Some(other)) = (client.run(silent), client.run(silent)) else {
        return;
    };
    client.show(&[pane, other], (10, 40));
    for shown in [pane, other] {
        client.picture_until(shown, "the program", |p| p.last() == "up");
    }
    client.scroll(other, 7);
    client.picture_until(other, "the step", |p| p.offset == 7);
    for (steps, input) in (1..).zip(["key", "paste"]) {
        client.scroll(pane, 7);
        client.picture_until(pane, "the step", |p| p.offset == 7);
        // Nothing else is on its way that has the sender look at the panes.
        daemon.settle();
        daemon.settled_turns(0);
        match input {
            "key" => client.key(pane, KeyCode::Char('a').into()),
            _ => client.paste(pane, "a"),
        }
        client.picture_until(pane, "the live screen", |p| p.offset == 0);
        // The next step in the other one counts from where that was left.
        client.scroll(other, 1);
        let step = client.picture_until(other, "one more step", |p| p.offset != 6 + steps);
        assert_eq!(step.offset, 7 + steps);
    }
}

#[test]
fn input_to_a_pane_that_is_gone_or_has_exited_does_nothing() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(pane) = client.run("seq 50; exit 0") else {
        return;
    };
    client.show(&[pane], (10, 40));
    client.panes_until("the exit", |panes| panes[0].exited);
    // Seven rows from what it has seen, which is to be the end.
    client.picture_settles(&daemon, pane);
    client.scroll(pane, 7);
    let before = client.picture_until(pane, "the step", |p| p.offset == 7);
    for pane in [pane, 99] {
        client.key(pane, KeyCode::Enter.into());
        client.paste(pane, "x");
        client.scroll(99, 3);
    }
    client.sync();
    thread::sleep(2 * view::LOOK_GAP);
    client.sync();
    assert_eq!(client.picture(pane).seq, before.seq, "its view stays where it is");
    assert!(client.mirror.get(99).is_none());
}

// Sizes.

/// Answers each line it reads with the line and the size its terminal has.
const SIZES: &str = "stty -echo; echo ready; while read x; do echo $x $(stty size); done";

#[test]
fn a_view_resizes_the_program_too() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(pane) = client.run(SIZES) else { return };
    let unknown = pane + 1;
    // Asked for, and given: within 2 and 1000, the last one if there are two, and none for a pane
    // that is not there.
    let views = [
        (vec![(pane, 30, 100)], (30, 100)),
        (vec![(unknown, 5, 5), (pane, 1, 5000)], (2, 1000)),
        (vec![(pane, 7, 7), (pane, 40, 0), (pane, 20, 60)], (20, 60)),
        (vec![(pane, u16::MAX, 0)], (1000, 2)),
        (vec![(pane, 12, 34)], (12, 34)),
    ];
    for (view, (rows, cols)) in views {
        client.show_each(view);
        client.picture_until(pane, "the size", |p| p.size() == (rows, cols));
        client.panes_until("the size in the list", |panes| {
            (panes[0].rows, panes[0].cols) == (rows, cols)
        });
        assert_eq!(daemon.sizes(pane), [(rows, cols); 2]);
    }
    daemon.feed(pane, "now\n");
    client.picture_until(pane, "the program's answer", |p| p.has("now 12 34"));
    assert!(client.mirror.get(unknown).is_none());
}

/// Shows `pane` and nothing else at `size`, and returns once the daemon has dealt with that.
fn shows(client: &mut TestClient, pane: PaneId, size: (u16, u16)) {
    client.show(&[pane], size);
    client.sync();
}

#[test]
fn last_input_sets_the_size() {
    let daemon = daemon();
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    let Some(pane) = clients[0].run(SIZES) else { return };
    daemon.prints(pane, "ready");
    let [first, second] = &mut clients;
    shows(first, pane, (20, 60));
    shows(second, pane, (30, 90));

    first.key(pane, KeyCode::Char('x').into());
    first.sync();
    assert_eq!(daemon.sizes(pane), [(20, 60); 2]);

    // What the other one shows changes nothing, nor do its scrolling and the release of a key.
    shows(second, pane, (12, 50));
    second.scroll(pane, 1);
    second.scroll(pane, i32::MIN);
    second.key(
        pane,
        KeyEvent::new_with_kind(
            KeyCode::Char('x'),
            crossterm::event::KeyModifiers::NONE,
            KeyEventKind::Release,
        ),
    );
    second.sync();
    assert_eq!(daemon.sizes(pane), [(20, 60); 2]);

    // Until it types, or pastes.
    second.paste(pane, "y");
    second.sync();
    assert_eq!(daemon.sizes(pane), [(12, 50); 2]);
    first.picture_until(pane, "another's size", |p| p.others_size && p.size() == (12, 50));
    second.picture_until(pane, "its own size", |p| !p.others_size && p.size() == (12, 50));

    // The one that has it is followed as its window changes.
    shows(second, pane, (14, 52));
    assert_eq!(daemon.sizes(pane), [(14, 52); 2]);
    shows(first, pane, (22, 70));
    assert_eq!(daemon.sizes(pane), [(14, 52); 2]);
    first.key(pane, KeyCode::Enter.into());
    first.sync();
    assert_eq!(daemon.sizes(pane), [(22, 70); 2]);
    daemon.feed(pane, "now\n");
    for client in &mut clients {
        client.picture_until(pane, "the program's answer", |p| p.has("now 22 70"));
    }
}

#[test]
fn attaching_showing_a_pane_sets_its_size() {
    let daemon = daemon();
    let mut first = TestClient::attach(&daemon);
    let Some(pane) = first.run(SIZES) else { return };
    shows(&mut first, pane, (20, 60));

    let mut second = TestClient::attach(&daemon);
    second.sync();
    assert_eq!(daemon.sizes(pane), [(20, 60); 2], "it has not said what it shows");
    shows(&mut second, pane, (30, 90));
    assert_eq!(daemon.sizes(pane), [(30, 90); 2]);
    shows(&mut first, pane, (24, 70));
    assert_eq!(daemon.sizes(pane), [(30, 90); 2], "a view alone takes nothing back");
    shows(&mut second, pane, (31, 91));
    assert_eq!(daemon.sizes(pane), [(31, 91); 2]);
}

#[test]
fn a_new_panes_size_is_its_openers_to_set() {
    let daemon = daemon();
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    for client in &mut clients {
        client.show(&[], SIZE);
    }
    let [opener, other] = &mut clients;
    let pane = opener.shell_of(&daemon);
    shows(other, pane, (10, 40));
    assert_eq!(daemon.sizes(pane), [SIZE; 2]);
    shows(opener, pane, (20, 60));
    assert_eq!(daemon.sizes(pane), [(20, 60); 2]);

    // A restarted one starts at the size of who restarted it, and follows that one.
    opener.type_line(pane, "exit");
    other.panes_until("the exit", |panes| panes[0].exited);
    let new = pane_of(other.ask(restart(pane)));
    assert_eq!(
        daemon.sizes(new),
        [(10, 40); 2],
        "what it prints as it starts is laid out for this"
    );
    shows(opener, new, (11, 41));
    assert_eq!(daemon.sizes(new), [(10, 40); 2]);
    shows(other, new, (12, 42));
    assert_eq!(daemon.sizes(new), [(12, 42); 2]);
}

#[test]
fn a_client_that_leaves_hands_the_size_on() {
    let daemon = daemon();
    let [mut first, mut second, mut third] = [(); 3].map(|()| TestClient::attach(&daemon));
    let pane = first.shell_of(&daemon);
    shows(&mut first, pane, (20, 60));
    shows(&mut second, pane, (30, 90));
    shows(&mut third, pane, (12, 50));
    first.key(pane, KeyCode::Char('x').into());
    first.sync();
    assert_eq!(daemon.sizes(pane), [(20, 60); 2]);
    third.show(&[], SIZE);
    third.sync();

    let left = |clients: usize| wait_until("it to leave", || daemon.members() == clients);
    drop(first);
    left(2);
    // The latest of the others had it, and shows it no more.
    wait_until("the size of the one that shows it", || {
        daemon.sizes(pane) == [(30, 90); 2]
    });
    second.panes_until("the size in the list", |panes| {
        (panes[0].rows, panes[0].cols) == (30, 90)
    });
    second.picture_until(pane, "its own size", |p| p.size() == (30, 90) && !p.others_size);
    shows(&mut third, pane, (12, 50));
    assert_eq!(daemon.sizes(pane), [(30, 90); 2]);
    drop(second);
    left(1);
    wait_until("the size of the last one", || daemon.sizes(pane) == [(12, 50); 2]);
    third.picture_until(pane, "its own size", |p| p.size() == (12, 50) && !p.others_size);
    // With nobody left to hand it to the pane keeps what it has.
    drop(third);
    left(0);
    assert_eq!(daemon.sizes(pane), [(12, 50); 2]);
}

#[test]
fn a_size_handed_on_unchanged_is_still_told_to_its_new_owner() {
    let daemon = daemon();
    let mut first = TestClient::attach(&daemon);
    let pane = first.shell_of(&daemon);
    shows(&mut first, pane, SIZE);
    let mut second = TestClient::attach(&daemon);
    shows(&mut second, pane, SIZE);
    shows(&mut first, pane, (20, 60));
    first.picture_until(pane, "another's size", |p| p.others_size);
    shows(&mut first, pane, SIZE);
    // Nothing else moves the pane, so only the change of hands can bring a frame.
    daemon.settle();
    first.sync();
    assert!(first.picture(pane).others_size);
    drop(second);
    first.picture_until(pane, "its own size", |p| !p.others_size);
    assert_eq!(daemon.sizes(pane), [SIZE; 2]);
}

#[test]
fn typing_in_an_exited_pane_takes_its_size() {
    let daemon = daemon();
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    let Some(pane) = clients[0].run("seq 30; echo why it died; exit 3") else {
        return;
    };
    clients[0].panes_until("the exit", |panes| panes[0].exited);
    let [small, big] = &mut clients;
    shows(small, pane, (10, 40));
    shows(big, pane, (30, 90));

    // Neither what it shows nor a step of its scrolling takes the size.
    shows(small, pane, (12, 50));
    small.scroll(pane, 3);
    small.scroll(pane, -3);
    small.sync();
    assert_eq!(daemon.sizes(pane), [(30, 90); 2]);

    // What a deck sends for a key or a paste here: there is no program to type to.
    small.scroll(pane, i32::MIN);
    small.sync();
    assert_eq!(daemon.sizes(pane), [(12, 50); 2]);
    small.picture_until(pane, "the last lines", |p| {
        p.size() == (12, 50) && !p.others_size && p.has("why it died")
    });
    big.picture_until(pane, "another's size", |p| p.others_size && p.size() == (12, 50));
    shows(small, pane, (14, 52));
    assert_eq!(daemon.sizes(pane), [(14, 52); 2], "and it is followed from then on");
}

#[test]
fn each_pane_has_an_owner_of_its_own() {
    let daemon = daemon();
    let [mut first, mut second] = [(); 2].map(|()| TestClient::attach(&daemon));
    let panes = [(); 2].map(|()| first.shell_of(&daemon));
    let [one, two] = panes;
    for (client, size) in [(&mut first, (20, 60)), (&mut second, (30, 90))] {
        client.show(&panes, size);
        client.sync();
    }
    first.key(one, KeyCode::Char('x').into());
    first.sync();
    assert_eq!(daemon.sizes(one), [(20, 60); 2]);
    assert_eq!(daemon.sizes(two), [(30, 90); 2], "it was not typed in");

    first.key(two, KeyCode::Char('x').into());
    first.sync();
    assert_eq!(daemon.sizes(two), [(20, 60); 2]);
    drop(first);
    wait_until("both to be handed on", || {
        panes.map(|pane| daemon.sizes(pane)) == [[(30, 90); 2]; 2]
    });
}

#[test]
fn the_panes_of_a_loaded_layout_are_the_loaders_to_size() {
    let dir = TempDir::new("load-size");
    save(&dir, "work", &[&temp()], 0);
    let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    for client in &mut clients {
        client.show(&[], SIZE);
    }
    let [loader, other] = &mut clients;
    loader.ask(load("work")).unwrap();
    let pane = daemon.panes()[0].id;
    shows(other, pane, (10, 40));
    assert_eq!(daemon.sizes(pane), [SIZE; 2]);
    shows(loader, pane, (20, 60));
    assert_eq!(daemon.sizes(pane), [(20, 60); 2]);
}

#[test]
fn two_clients_resizing_at_once_agree_at_the_end() {
    let daemon = daemon();
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    let Some(pane) = clients[0].run(SIZES) else { return };
    let emu = daemon.emulator(pane);
    for round in 0..100 {
        let sizes = [(10 + round % 7, 40 + round), (20 + round % 5, 50 + round)];
        // In every other round both find the emulator busy, and get it one after the other.
        let held = (round % 2 == 0).then(|| emu.lock().unwrap());
        thread::scope(|scope| {
            for (client, size) in clients.iter_mut().zip(sizes) {
                scope.spawn(move || {
                    client.paste(pane, "");
                    client.show(&[pane], size);
                });
            }
        });
        if held.is_some() {
            thread::sleep(Duration::from_millis(2));
        }
        drop(held);
        clients.iter_mut().for_each(TestClient::sync);
        let [listed, given] = daemon.sizes(pane);
        assert!(sizes.contains(&listed), "round {round}: {listed:?}");
        assert_eq!(given, listed, "round {round}");
        daemon.feed(pane, &format!("r{round}\n"));
        let (rows, cols) = listed;
        let answer = format!("r{round} {rows} {cols}");
        for client in &mut clients {
            client.picture_until(pane, "the program's answer", |p| p.size() == listed && p.has(&answer));
        }
    }
}

#[test]
fn a_new_size_is_in_the_list_at_once() {
    let daemon = daemon();
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    let pane = clients[0].shell_of(&daemon);
    clients.iter_mut().for_each(TestClient::sync);
    let emu = daemon.emulator(pane);
    // As long as the emulator is busy nothing happens on the pane that anybody is woken for.
    let held = emu.lock().unwrap();
    for (who, size) in [(0, (30, 90)), (1, SIZE)] {
        clients[who].show(&[pane], size);
        for client in &mut clients {
            client.panes_until("the size", |panes| (panes[0].rows, panes[0].cols) == size);
        }
    }
    drop(held);
    clients.iter_mut().for_each(TestClient::sync);
    assert_eq!(daemon.sizes(pane), [SIZE; 2]);
}

#[test]
fn a_size_taken_or_handed_on_is_in_the_list_at_once() {
    let daemon = daemon();
    let [mut first, mut second, mut third] = [(); 3].map(|()| TestClient::attach(&daemon));
    let pane = first.shell_of(&daemon);
    shows(&mut first, pane, (20, 60));
    shows(&mut second, pane, (30, 90));
    third.show(&[], SIZE);
    let listed = |client: &mut TestClient, size| {
        client.panes_until("the size", |panes| {
            panes.first().is_some_and(|p| (p.rows, p.cols) == size)
        });
    };
    listed(&mut third, (30, 90));
    let emu = daemon.emulator(pane);
    // As long as the emulator is busy nothing happens on the pane that anybody is woken for. Whatever
    // was still to be told is told before that.
    second.sync();
    daemon.settle();
    let held = emu.lock().unwrap();
    first.key(pane, KeyCode::Char('x').into());
    listed(&mut third, (20, 60));
    drop(held);

    // The one that typed has waited for the pane, and only now reads that it is to leave.
    first.sync();
    daemon.settle();
    let held = emu.lock().unwrap();
    drop(first);
    listed(&mut third, (30, 90));
    drop(held);
    wait_until("the size", || daemon.sizes(pane) == [(30, 90); 2]);
}

// Busy panes, floods, and clients that do not read.

#[test]
fn a_busy_pane_does_not_stall_the_others() {
    let daemon = daemon();
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    let [busy, other, hidden] = [(); 3].map(|()| clients[0].shell_of(&daemon));
    for client in clients.iter_mut().rev() {
        client.show(&[busy, other], SIZE);
        client.picture_until(busy, "the busy one", |_| true);
        client.picture_until(other, "the other one", |_| true);
    }
    let [emu, momentary] = [busy, other].map(|pane| daemon.emulator(pane));
    let held = emu.lock().unwrap();
    let held_for_a_moment = momentary.lock().unwrap();
    let from = Instant::now();
    daemon.feed(busy, "echo late\n");
    // The size of the busy one has to wait. That of the other one, which is only busy for now, does
    // not wait for it, nor does the first picture of one that keeps its size.
    let (rows, cols) = SIZE;
    clients[0].show_each(vec![(busy, 30, 90), (other, 30, 90), (hidden, rows, cols)]);
    clients[0].picture_until(hidden, "the one that was hidden", |_| true);
    drop(held_for_a_moment);
    let mut round = 0;
    while from.elapsed() < Duration::from_secs(1) {
        round += 1;
        let asked = Instant::now();
        clients[1].sync();
        assert!(asked.elapsed() < Duration::from_millis(200), "{:?}", asked.elapsed());
        daemon.feed(other, &format!("echo round {round}\n"));
        for client in &mut clients {
            client.picture_until(other, "a row of the other one", |p| {
                p.size() == (30, 90) && p.has(&format!("round {round}"))
            });
        }
    }
    assert_eq!(clients[0].picture(busy).size(), SIZE);
    drop(held);
    for client in &mut clients {
        client.picture_until(busy, "the busy one", |p| p.size() == (30, 90) && p.has("late"));
    }
    assert_eq!(daemon.sizes(busy), [(30, 90); 2]);
}

/// A client, number 77, that no thread serves: its test does what they would.
fn unserved(daemon: &Running) -> Client {
    let at = endpoint();
    let listener = Listener::bind(at.path()).unwrap();
    let its_end = Conn::connect(at.path()).unwrap();
    in_thread(move || while read_frame(&its_end, FRAME_MAX).is_ok() {});
    let conn = listener.accept().unwrap();
    let watch = daemon.reaper.watch(77, conn.clone(), Instant::now() + SOON);
    let client = Client::new(77, conn, watch.unwrap(), channel().0);
    client.said_hello();
    client
}

#[test]
fn nothing_is_kept_of_a_pane_that_is_not_there() {
    let daemon = daemon();
    let mut other = TestClient::attach(&daemon);
    let pane = other.shell();
    // Its sender would sweep it up, but may be in the middle of a write for long.
    let client = unserved(&daemon);
    for asked in [pane, 98, 99] {
        daemon.carry_out(&client, ClientMsg::Scroll { pane: asked, by: 3 });
        daemon.carry_out(&client, ClientMsg::Resync { pane: asked });
        let text = "x".into();
        daemon.carry_out(&client, ClientMsg::Paste { pane: asked, text });
    }
    assert_eq!(client.view().known(), [pane]);
}

#[test]
fn the_first_pane_that_can_be_looked_at_says_when() {
    let daemon = daemon();
    let mut other = TestClient::attach(&daemon);
    let panes = [(); 3].map(|()| other.shell_of(&daemon));
    let client = unserved(&daemon);
    daemon.with_hub(|hub, _| hub.panes.iter().for_each(|p| p.watch(77, client.watcher())));
    let mut sender = Sender::new(&daemon, &client);
    let emu = daemon.emulator(panes[1]);
    let _held = emu.lock().unwrap();
    let end = Instant::now() + SOON;
    for rows in (2..12).step_by(2).cycle() {
        // The first and the last pane are drawn, and have changed again when it is too early for the
        // next time. The one between them is busy, which is over sooner. They are small, for all of it
        // to take less than that time.
        let change = |rows| daemon.with_hub(|hub, _| [0, 2].map(|i| hub.panes[i].resize(rows, 10)));
        change(rows);
        let from = Instant::now();
        sender.draw().unwrap();
        change(rows + 1);
        let again = sender.draw().unwrap().until.expect("a time to look again");
        let latest = Instant::now() + BUSY_PAUSE;
        if latest < from + view::LOOK_GAP {
            assert!(again <= latest, "{:?} late", again - latest);
            return;
        }
        // This thread was held up for too long to tell the two apart.
        assert!(Instant::now() < end, "it never takes less than {:?}", view::LOOK_GAP);
        thread::sleep(view::LOOK_GAP);
    }
}

#[test]
fn a_busy_pane_is_asked_for_a_turn() {
    let daemon = daemon();
    let mut other = TestClient::attach(&daemon);
    let pane = other.shell_of(&daemon);
    // One that has nothing new, and is not to be put off with the busy one.
    let Some(quiet) = other.run("sleep 60") else { return };
    let client = unserved(&daemon);
    let watch = |id: PaneId| {
        daemon.with_hub(|hub, _| {
            let pane = hub.pane(id).expect("the pane");
            pane.watch(77, client.watcher());
            pane.screen().clone()
        })
    };
    let mut sender = Sender::new(&daemon, &client);
    watch(quiet);
    // Its blank picture goes out, and the client has it from here on.
    sender.draw().unwrap();
    let screen = watch(pane);
    let emu = daemon.emulator(pane);
    let _held = emu.lock().unwrap();
    // Takes down what may have been asked for before.
    screen.give_a_turn();
    let again = sender.draw().unwrap();
    assert_eq!(
        again.panes,
        HashSet::from([pane]),
        "the busy one is to be tried again, and no other"
    );
    assert!(again.until.is_some());
    // The reader puts its next change off for it: without that it would find the pane busy each time
    // while the program floods its screen.
    let from = Instant::now();
    screen.give_a_turn();
    assert!(from.elapsed() >= TURN_WITHIN, "{:?}", from.elapsed());
}

/// A program that prints without pause until `stop` is there, and then its last line. It gives up when the
/// folder of `stop` is gone.
fn flood(stop: &Path) -> String {
    let line = "x".repeat(60);
    let dir = stop.parent().expect("a folder").display();
    let stop = stop.display();
    let prints = format!("i=$((i+1)); echo $i {line}");
    format!("i=0; while [ -d '{dir}' ] && [ ! -e '{stop}' ]; do {prints}; done; printf 'the end'; sleep 30")
}

#[test]
fn a_flooding_pane_still_gets_drawn() {
    let dir = TempDir::new("flood");
    let stop = dir.path().join("stop");
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(pane) = client.run(&flood(&stop)) else { return };
    client.show(&[pane], SIZE);
    let first = client.picture_until(pane, "a frame", |_| true).seq;
    let from = Instant::now();
    let last = client.picture_until(pane, "a second of it", |_| from.elapsed() >= Duration::from_secs(1));
    let (frames, took) = (last.seq - first, from.elapsed());
    // One more than fits: the first of them may have waited for this to begin.
    let most = took.as_secs_f64() * 60.0 + 1.0;
    assert!(frames >= 5 && frames as f64 <= most, "{frames} frames in {took:?}");
    std::fs::write(&stop, "").unwrap();
    client.picture_until(pane, "the last line", |p| p.last() == "the end");
    client.picture_settles(&daemon, pane);
}

#[test]
fn an_idle_sender_is_not_woken() {
    let daemon = daemon();
    daemon.polled();
    let mut client = TestClient::attach(&daemon);
    let panes = [(); 2].map(|()| client.shell_of(&daemon));
    client.show(&panes, SIZE);
    for pane in panes {
        client.picture_until(pane, "the prompt", |p| !p.last().is_empty());
    }
    daemon.settle();
    let turns = daemon.settled_turns(0);
    thread::sleep(Duration::from_secs(1));
    assert_eq!(served(&daemon, 0).turns(), turns);
    // And it is not asleep for good.
    client.type_line(panes[1], "echo awake");
    client.picture_until(panes[1], "the answer", |p| p.has("awake"));
}

#[test]
fn a_pane_is_watched_by_those_who_show_it() {
    let daemon = daemon();
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    let panes = [(); 2].map(|()| clients[0].shell_of(&daemon));
    let watched = |client: u64| {
        let by = |pane| daemon.with_hub(|hub, _| hub.pane(pane).unwrap().is_watched_by(client));
        panes.map(by)
    };
    let [one, other] = &mut clients;
    one.show(&panes, SIZE);
    one.sync();
    assert_eq!([watched(0), watched(1)], [[true, true], [false, false]]);
    other.show(&panes[..1], SIZE);
    other.sync();
    one.show(&panes[1..], SIZE);
    one.sync();
    assert_eq!([watched(0), watched(1)], [[false, true], [true, false]]);
    let [one, _other] = clients;
    drop(one);
    wait_until("it to leave", || daemon.members() == 1);
    assert_eq!([watched(0), watched(1)], [[false, false], [true, false]]);
}

#[test]
fn a_flood_does_not_spin_the_sender() {
    let dir = TempDir::new("spin");
    let daemon = daemon();
    daemon.polled();
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    let Some(flooding) = clients[0].run(&flood(&dir.path().join("stop"))) else {
        return;
    };
    let quiet = clients[1].shell_of(&daemon);
    let [watching, elsewhere] = &mut clients;
    watching.show(&[flooding, quiet], SIZE);
    watching.picture_until(flooding, "a frame", |_| true);
    elsewhere.show(&[quiet], SIZE);
    elsewhere.picture_until(quiet, "the prompt", |p| !p.last().is_empty());
    let unmoved = daemon.settled_turns(1);
    let before = served(&daemon, 0).turns();
    let rev = daemon.rev(flooding);
    let from = Instant::now();
    // On a loaded machine there are fewer changes in a second than on another.
    watching.picture_until(flooding, "a second of it, and enough of it", |_| {
        from.elapsed() >= Duration::from_secs(1) && daemon.rev(flooding) >= rev + 200
    });
    let turns = (served(&daemon, 0).turns() - before) as f64 / from.elapsed().as_secs_f64();
    assert!(turns <= 8.0 * 60.0, "{turns} turns a second");
    assert_eq!(served(&daemon, 1).turns(), unmoved, "one that does not show it");
}

#[test]
fn what_a_closed_pane_left_running_wakes_nobody() {
    let dir = TempDir::new("left-over");
    let daemon = daemon();
    daemon.polled();
    let mut client = TestClient::attach(&daemon);
    // The loop is a job with a group of its own, so it does not end with the pane, whose terminal it has open.
    // It ends with the folder, or after a minute.
    let there = dir.path().display();
    let prints = format!("i=0; while [ -d '{there}' ] && [ $i -lt 3000 ]; do echo out; sleep 0.02; i=$((i+1)); done");
    let script = format!("set -m; (trap '' HUP; {prints}) & echo $! > '{there}/job'; sleep 30");
    let Some(pane) = client.run(&script) else { return };
    client.show(&[pane], SIZE);
    client.picture_until(pane, "its output", |p| p.has("out"));
    let job = || {
        std::fs::read_to_string(dir.path().join("job"))
            .ok()?
            .trim()
            .parse()
            .ok()
    };
    wait_until("its pid", || job().is_some());
    let emulator = daemon.with_hub(|hub, _| Arc::downgrade(&hub.pane(pane).expect("the pane").emu_for_test()));
    client.ask(Request::Close { pane }).unwrap();
    let endings = daemon.with_hub(|hub, _| hub.endings().clone());
    assert_eq!(endings.wait(SOON), 0, "the program of the pane is gone");
    wait_until("its screen to go", || emulator.upgrade().is_none());
    daemon.settled_turns(0);
    assert!(testing::is_there(job().unwrap()), "the job goes on");
}

#[test]
fn a_client_that_never_reads_gets_the_latest_picture_at_last() {
    const LINES: u32 = 5000;
    // Little history, which saves most of the work.
    let daemon = start(quiet(), SOON, |hub| hub.history = 100);
    let mut other = TestClient::attach(&daemon);
    // Rows so long that a few pictures of them fill a socket, over a second or so.
    let script = format!(
        "x=$(printf '%0150d' 0); i=0; while [ $i -lt {LINES} ]; do i=$((i+1)); echo $i $x; \
         [ $((i % 50)) = 0 ] && sleep 0.01; done; printf '\\033]0;printed\\007'; sleep 30"
    );
    let stuck = welcomed(&daemon);
    let Some(pane) = other.run(&script) else { return };
    let ui = UiState {
        focus: None,
        grid: false,
        sidebar: true,
    };
    let panes = vec![(pane, 100, 200)];
    write_frame(&stuck, &ClientMsg::View { panes, ui }).unwrap();
    let last = format!("{LINES} {}", "0".repeat(150));
    daemon.is_titled(pane, "printed");
    // It reads on.
    let mut late = TestClient::over(stuck);
    let picture = late.picture_until(pane, "the last line", |p| p.last() == last);
    assert!(picture.seq < 30, "{} frames", picture.seq);
    late.picture_settles(&daemon, pane);
    late.sync();
    assert!(daemon.reports.try_recv().is_err(), "it was not dropped");
}

#[test]
fn a_panic_while_drawing_leaves_other_clients_served() {
    let daemon = daemon();
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    let pane = clients[0].shell_of(&daemon);
    let [broken, other] = &mut clients;
    other.show(&[pane], SIZE);
    other.picture_until(pane, "the pane", |_| true);
    // While it has the emulator, which is everybody's.
    daemon.on_look(|client, _| assert_ne!(client, 0, "asked for by a test"));
    broken.show(&[pane], SIZE);
    broken.drain();
    assert_eq!(daemon.reported(), dropped(0, Why::Panicked));
    wait_until("it to leave", || daemon.members() == 1);
    other.type_line(pane, "echo still here");
    other.picture_until(pane, "the answer", |p| p.has("still here"));
    assert!(!daemon.panes()[0].exited, "the pane goes on as well");
    let mut next = TestClient::attach(&daemon);
    next.show(&[pane], SIZE);
    next.picture_until(pane, "the pane", |p| p.has("still here"));
    assert!(daemon.reports.try_recv().is_err(), "it is reported once");
}

#[test]
fn a_frame_too_large_is_reported_once_and_dropped() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    // Writes each word it reads over the one before.
    let Some(pane) = client.run("stty -echo; printf one; while read x; do printf '\\033[H%s' $x; done") else {
        return;
    };
    let other = client.shell_of(&daemon);
    daemon.prints(pane, "one");
    // As if the pictures of the pane took more than a message holds, for as long as they say `one`.
    let made = Arc::new(AtomicU64::new(0));
    let count = made.clone();
    daemon.on_frame(move |_, frame| {
        if frame.pane == pane {
            count.fetch_add(1, Ordering::Relaxed);
            if let Some((_, row)) = frame.lines.first_mut()
                && row.runs[0].text.starts_with("one")
            {
                row.runs[0].text = "x".repeat(FRAME_MAX);
            }
        }
    });
    client.show(&[pane, other], SIZE);
    let skipped = Report::MessageSkipped {
        client: 0,
        message: "Frame",
    };
    assert_eq!(daemon.reported(), skipped);
    // It is not tried again at every look: a picture too large to send is expensive to copy.
    assert_eq!(made.load(Ordering::Relaxed), 1);
    // The others go on while it waits.
    client.type_line(other, "echo fine");
    client.picture_until(other, "the other pane", |p| p.has("fine"));
    assert!(client.mirror.get(pane).is_none());
    // It is tried again without being asked for, and refused without another word.
    wait_until("a second try", || made.load(Ordering::Relaxed) >= 2);
    client.sync();
    assert!(daemon.reports.try_recv().is_err(), "it is reported once");
    // Asked for again it is tried without waiting for the retry gap, and still no word.
    let before = made.load(Ordering::Relaxed);
    client.send(&ClientMsg::Resync { pane });
    wait_until("a try after the ask", || made.load(Ordering::Relaxed) > before);
    client.sync();
    assert!(daemon.reports.try_recv().is_err(), "still once");
    // The frames here are read past the mirror, which would not take them: a client that lost
    // one asks for a whole picture before building on anything.
    let next = || loop {
        match client.inbox.recv_timeout(SOON).expect("the next frame") {
            DaemonMsg::Frame(frame) if frame.pane == pane => return frame,
            _ => {}
        }
    };
    // A picture that fits is taken whole: the hashes it was built on were dropped with the
    // frames the client never got.
    daemon.feed(pane, "two\n");
    let frame = next();
    assert!(frame.full, "a whole picture, not a part of one");
    let produced = made.load(Ordering::Relaxed);
    assert_eq!(frame.seq, produced, "a frame for every try, and no more");
    // It is whole from here on, and a change too large for the wire is reported again.
    daemon.feed(pane, "one\n");
    wait_until("one more try", || made.load(Ordering::Relaxed) > produced);
    client.sync();
    assert_eq!(daemon.reported(), skipped);
}

#[test]
fn a_message_does_not_wait_for_all_the_frames() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let mut panes = Vec::new();
    for _ in 0..4 {
        let Some(pane) = client.run("printf ready; sleep 30") else {
            return;
        };
        daemon.prints(pane, "ready");
        panes.push(pane);
    }
    let member = Arc::downgrade(&served(&daemon, 0));
    // Something is queued for it at each of its first frames, as it is made.
    daemon.on_frame(move |_, frame| {
        if let Some(client) = member.upgrade()
            && frame.seq == 1
        {
            client.reply(1000 + frame.pane as u32, Ok(ReplyBody::Done));
        }
    });
    client.show(&panes, SIZE);
    let mut heard = Vec::new();
    client.recv_until("all of them", |msg| {
        match msg {
            DaemonMsg::Frame(frame) if frame.seq == 1 => heard.push(frame.pane),
            DaemonMsg::Reply { id, .. } => heard.push(u64::from(id)),
            _ => {}
        }
        (heard.len() == 8).then_some(())
    });
    let expected: Vec<u64> = panes.iter().flat_map(|&p| [p, 1000 + p]).collect();
    assert_eq!(heard, expected);
}

#[test]
fn a_pane_whose_screen_broke_is_left_alone() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let [broken, broken_too, other] = [(); 3].map(|()| client.shell_of(&daemon));
    for pane in [broken, broken_too] {
        let emu = daemon.emulator(pane);
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            let _held = emu.lock().unwrap();
            panic!("{PANIC}");
        }));
        assert!(panicked.is_err() && emu.is_poisoned());
    }
    client.show(&[broken, broken_too, other], (30, 90));
    // Nobody waits for them to be free to give them their size.
    client.sync();
    client.picture_until(other, "the other pane", |p| {
        p.size() == (30, 90) && !p.last().is_empty()
    });
    // It is not a busy one, which would be tried again and again.
    let turns = daemon.settled_turns(0);
    thread::sleep(Duration::from_millis(300));
    assert_eq!(served(&daemon, 0).turns(), turns);
    assert!(client.mirror.get(broken).is_none());
}

#[test]
fn what_is_kept_of_a_closed_pane_is_dropped() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let panes = [(); 3].map(|()| client.shell_of(&daemon));
    client.show(&panes, SIZE);
    for pane in panes {
        client.picture_until(pane, "the pane", |_| true);
    }
    let known = || {
        let mut known = served(&daemon, 0).view().known();
        known.sort_unstable();
        known
    };
    // One of them is not shown when it is closed. What it is about stays until then.
    client.show(&panes[1..], SIZE);
    client.sync();
    assert_eq!(known(), panes);
    client.ask(Request::Close { pane: panes[0] }).unwrap();
    client.ask(Request::Close { pane: panes[1] }).unwrap();
    wait_until("both to be forgotten", || known() == [panes[2]]);
}

// All of it together.

/// Numbers that look random and are the same for the same seed.
struct Dice(u64);

impl Dice {
    /// One of `0..sides`.
    fn roll(&mut self, sides: u64) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % sides
    }
}

/// What the shells of [`traffic`] are told to print: text, screens of it, colours, wide characters,
/// jumps of the cursor, a cleared screen and the alternate one.
const OUTPUT: [&str; 10] = [
    "echo short",
    "seq 40",
    "seq -f 'a longer line, so that it wraps on a narrow screen: %g' 12",
    "printf '\\033[3;4Hthere\\033[1;1Hhere'",
    "printf '\\033[2J\\033[H'",
    "printf '\\033[31mred \\033[1;44mbold\\033[0m plain\\n'",
    "printf '\\346\\274\\242\\345\\255\\227 wide\\n'",
    "printf '\\033[?1049h'; seq 5",
    "printf '\\033[?1049l'",
    "printf '\\033[?25l'; seq 3; printf '\\033[?25h'",
];

/// Two clients and two panes, and a few hundred steps of whatever can happen to them. In the end each
/// client has the picture that the pane's emulator gives at the offset the client is at.
fn traffic(seed: u64) {
    let mut dice = Dice(seed);
    let daemon = daemon();
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    // Hundreds of steps of two clients and two shells: on a busy machine one answer can be long in coming.
    clients.iter_mut().for_each(|client| client.patience = 4 * SOON);
    let panes = [(); 2].map(|()| clients[0].shell_of(&daemon));
    for step in 0..400 {
        let pane = panes[dice.roll(2) as usize];
        let client = &mut clients[dice.roll(2) as usize];
        let size = |dice: &mut Dice| (2 + dice.roll(40) as u16, 2 + dice.roll(100) as u16);
        match dice.roll(12) {
            0..=3 => daemon.feed(pane, &format!("{}\n", OUTPUT[dice.roll(10) as usize])),
            4 => {
                // In one piece: of a line typed key by key, one that is fed in between leaves a part.
                client.paste(pane, "echo pasted");
                client.key(pane, KeyCode::Enter.into());
            }
            5 | 6 => client.scroll(pane, dice.roll(61) as i32 - 30),
            7 => client.scroll(pane, [i32::MAX, i32::MIN][dice.roll(2) as usize]),
            8 | 9 => {
                let mut shown: Vec<_> = panes.iter().filter(|_| dice.roll(4) > 0).copied().collect();
                shown.sort_by_key(|_| dice.roll(2));
                let sized = shown.into_iter().map(|pane| {
                    let (rows, cols) = size(&mut dice);
                    (pane, rows, cols)
                });
                client.show_each(sized.collect());
            }
            10 => client.send(&ClientMsg::Resync { pane }),
            _ => thread::sleep(Duration::from_millis(dice.roll(8))),
        }
        if step % 50 == 49 {
            clients.iter_mut().for_each(TestClient::sync);
            panes.iter().for_each(|&pane| daemon.catches_up(pane, step));
        }
    }
    for client in &clients {
        client.show(&panes, (6 + dice.roll(20) as u16, 30 + dice.roll(60) as u16));
    }
    clients.iter_mut().for_each(TestClient::sync);
    for pane in panes {
        // The normal screen again, which has a history. The marks are not in what is typed for them.
        daemon.feed(pane, "printf '\\033[?1049l\\033[2J\\033[H'; seq 60; echo al''most\n");
        daemon.prints(pane, "almost");
        for (client, offset) in clients.iter().zip([0, 7]) {
            client.scroll(pane, i32::MIN);
            client.scroll(pane, offset);
        }
    }
    clients.iter_mut().for_each(TestClient::sync);
    for pane in panes {
        daemon.feed(pane, "seq 9; echo qui''et\n");
        daemon.prints(pane, "quiet");
    }
    for (client, scrolled) in clients.iter_mut().zip([false, true]) {
        for pane in panes {
            let picture = client.picture_settles(&daemon, pane);
            assert_eq!(picture.offset > 0, scrolled, "{} rows back", picture.offset);
        }
    }
    for pane in panes {
        let [listed, given] = daemon.sizes(pane);
        assert_eq!(listed, given);
        daemon.feed(pane, "echo $(stty size)\n");
        daemon.prints(pane, &format!("{} {}", listed.0, listed.1));
    }
}

#[test]
fn random_traffic_leaves_every_client_with_the_right_picture() {
    let now = Utc::now().timestamp_subsec_nanos();
    for seed in [2611, u64::from(now)] {
        if let Err(panic) = catch_unwind(|| traffic(seed)) {
            let text = panic.downcast_ref::<String>().map(String::as_str);
            let what = text
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or_default();
            panic!("with seed {seed}: {what}");
        }
    }
}

// The end.

#[test]
fn shutdown_ends_every_thread() {
    let polled = Arc::new(());
    let held = polled.clone();
    let poll = move |panes: &[PaneInfo]| {
        let _ = &held;
        NullStats.collect(panes)
    };
    let daemon = start(polling(Duration::from_secs(3600), poll), SOON, |_| {});
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    clients.iter_mut().for_each(TestClient::sync);
    let silent = connect(&daemon);
    wait_until("the silent one to be taken", || daemon.threads.running() == 8);
    let from = Instant::now();
    daemon.daemon.shutdown();
    let took = from.elapsed();
    assert!(took < Duration::from_secs(1), "{took:?}");
    assert_eq!(daemon.threads.running(), 0);
    assert_eq!(Arc::strong_count(&daemon.daemon.shared), 1, "no thread has it");
    assert_eq!(Arc::strong_count(&polled), 1, "the stats thread has ended");
    for client in &mut clients {
        let last = client.drain().pop();
        assert!(matches!(last, Some(DaemonMsg::Bye { .. })), "{last:?}");
    }
    assert_closed(&silent);
    assert!(!daemon.at.path().exists());
    assert!(Conn::connect(daemon.at.path()).is_err());
}

#[test]
fn a_daemon_removes_no_socket_but_its_own() {
    let daemon = daemon();
    let path = daemon.at.path();
    if crate::platform::socket_id(path).is_none() {
        return;
    }
    // Somebody else listens there by now. What wakes the daemon's own thread goes there too.
    let aside = path.with_file_name("aside");
    std::fs::rename(path, &aside).unwrap();
    let _other = Listener::bind(path).unwrap();
    daemon.begin_end("a test is over");
    Conn::connect(&aside).unwrap();
    daemon.daemon.wait();
    daemon.daemon.remove_socket();
    assert!(path.exists());
}

/// Says hello on `conn`, and gives the answer, or `None` when it was closed without one.
fn greet(conn: &Conn) -> Option<HandshakeAnswer> {
    // A daemon that has closed it may have answered before.
    let _ = write_frame(conn, &hello(PROTO_MAJOR, PROTO_MINOR));
    next_frame(conn).ok().map(|answer| decode(&answer).unwrap())
}

/// Deadlines that leave a client that is slow on a loaded machine the time to say hello at the end.
fn patient() -> Deadlines {
    Deadlines {
        hello: SOON,
        bye: SOON,
        threads: 2 * SOON,
        first_client: Duration::from_secs(3600),
    }
}

#[test]
fn a_connection_to_a_leaving_daemon_gets_leaving() {
    let daemon = start_within(patient(), quiet(), |_| {});
    let last = TestClient::attach(&daemon);
    let late = connect(&daemon);
    wait_until("it to be taken", || daemon.threads.running() == 6);
    last.send(&ClientMsg::Detach);
    wait_until("the daemon to leave", || daemon.is_ending());
    assert_eq!(greet(&late), Some(HandshakeAnswer::Leaving));
    assert_closed(&late);
    daemon.daemon.wait();
    assert!(!daemon.at.path().exists());
}

#[test]
fn who_says_hello_as_the_end_is_decided_gets_leaving() {
    let daemon = start_within(patient(), quiet(), |_| {});
    let late = connect(&daemon);
    wait_until("it to be taken", || daemon.threads.running() == 4);
    daemon.with_hub(|_, _| {
        write_frame(&late, &hello(PROTO_MAJOR, PROTO_MINOR)).unwrap();
        // For its thread to get as far as it can without the Hub. Nothing tells when it has: were this too
        // short, an answer that was looked for too early would go unnoticed, and nothing else.
        thread::sleep(Duration::from_millis(200));
        daemon.end.raise();
    });
    daemon.wake_for_the_end();
    let answer = next_frame(&late).unwrap();
    assert_eq!(decode::<HandshakeAnswer>(&answer).unwrap(), HandshakeAnswer::Leaving);
}

#[test]
fn the_end_begins_in_the_step_that_decides_it() {
    let daemon = daemon();
    let _last = TestClient::attach(&daemon);
    let decided = daemon.with_hub(|hub, audience| {
        audience.leave(0);
        // Whoever has the Hub next finds the end begun.
        (daemon.leave_if_empty(hub, audience), daemon.is_ending())
    });
    daemon.wake_for_the_end();
    assert_eq!(decided, (true, true));
}

#[test]
fn linger_zero_exits_on_the_last_transition() {
    let limit = Duration::from_secs(10);
    let [early, late] = [Duration::ZERO, limit];
    let ends = |panes, clients, had_client, since| is_over(panes, clients, had_client, since, limit);
    assert!(ends(0, 0, true, early));
    // Somebody is there, or something to look at. A program that has exited leaves its pane.
    for (panes, clients) in [(1, 0), (0, 1), (2, 3)] {
        assert!(!ends(panes, clients, true, late), "{panes} panes, {clients} clients");
    }
    // The one that started it may be on its way.
    assert!(!ends(0, 0, false, early));
    assert!(!ends(0, 0, false, limit - Duration::from_millis(1)));
    assert!(ends(0, 0, false, late));
    assert_eq!(Deadlines::default().first_client, limit);
}

#[test]
fn a_daemon_without_a_pane_ends_when_its_last_client_leaves() {
    let daemon = daemon();
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    // No time makes it end, only one that leaves.
    let pane = clients[0].shell();
    clients[0].ask(Request::Close { pane }).unwrap();
    clients[0].send(&ClientMsg::Detach);
    wait_until("one to leave", || {
        daemon.with_hub(|_, audience| audience.clients()) == 1
    });
    assert!(!daemon.is_ending());
    clients[1].sync();
    // One that vanishes has left as well.
    drop(clients);
    daemon.daemon.wait();
    assert!(!daemon.at.path().exists());
    assert_eq!(daemon.reported(), Report::Ended);
}

#[test]
fn who_attaches_learns_how_much_history_there_is() {
    let daemon = daemon();
    let mut first = TestClient::attach(&daemon);
    let Some(pane) = first.run("i=0; while [ $i -lt 90 ]; do i=$((i+1)); echo $i; done; exec sleep 60") else {
        return;
    };
    daemon.prints(pane, "90");
    // Printing is no news, so those who are attached are not told.
    let mut next = TestClient::attach(&daemon);
    next.sync();
    assert_eq!(next.panes[0].history, daemon.truth(pane, 0).1);
    assert!(next.panes[0].history > 60);
}

#[test]
fn an_exited_pane_keeps_the_daemon() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some(pane) = client.run("exit 4") else {
        return;
    };
    // The list that has it can come before the answer to the start.
    client.panes_until("the exit code", |panes| panes.iter().any(|p| p.exit_code == Some(4)));
    drop(client);
    wait_until("it to leave", || daemon.threads.running() == 3);
    assert!(!daemon.is_ending());
    let mut again = TestClient::attach(&daemon);
    again.sync();
    assert_eq!(ids(&again.panes), [pane]);
}

/// A daemon that waits `first_client` for one.
fn waiting(first_client: Duration) -> Running {
    let deadlines = Deadlines {
        first_client,
        ..patient()
    };
    start_within(deadlines, quiet(), |_| {})
}

#[test]
fn a_daemon_that_nobody_comes_to_ends_by_itself() {
    let limit = Duration::from_millis(200);
    let daemon = waiting(limit);
    wait_until("the daemon to give up", || daemon.is_ending());
    assert!(daemon.started.elapsed() >= limit);
    daemon.daemon.wait();
    assert!(!daemon.at.path().exists());
    assert_eq!(daemon.reported(), Report::Ended);
}

#[test]
fn who_never_attached_ends_only_a_daemon_that_waited_long() {
    for (limit, over) in [(Duration::from_secs(3600), false), (Duration::from_secs(3), true)] {
        let daemon = waiting(limit);
        let stranger = connect(&daemon);
        wait_until("it to be taken", || daemon.threads.running() == 4);
        if over {
            wait_until("the time to be over", || daemon.started.elapsed() > limit + SILENCE);
            assert!(!daemon.is_ending(), "it may still say who it is");
        }
        stranger.interrupt();
        if over {
            wait_until("the daemon to leave", || daemon.is_ending());
        } else {
            wait_until("it to leave", || daemon.threads.running() == 3);
            assert!(!daemon.is_ending());
        }
    }
}

#[test]
fn a_daemon_somebody_came_to_outlives_the_wait_for_the_first() {
    let limit = Duration::from_secs(3);
    for leaves in [false, true] {
        let daemon = waiting(limit);
        let mut client = TestClient::attach(&daemon);
        if leaves {
            client.shell();
            drop(client);
        }
        wait_until("the time to be over", || daemon.started.elapsed() > limit + SILENCE);
        assert!(!daemon.is_ending());
        TestClient::attach(&daemon).sync();
    }
}

#[test]
fn a_program_that_is_being_started_keeps_the_daemon() {
    let (reached, starting) = channel();
    let (go_on, held) = channel::<()>();
    let held = Mutex::new(held);
    let hold = move || {
        reached.send(()).unwrap();
        let _ = lock(&held).recv();
    };
    let daemon = start(quiet(), SOON, |hub| hub.on_spawn = Some(Arc::new(hold)));
    let mut client = TestClient::attach(&daemon);
    client.request(new_pane(WireKind::Shell, vec![]));
    starting.recv_timeout(SOON).expect("the start of the program");
    // The one that asked for it is gone, and is told nothing more. Another one comes and goes.
    drop(client);
    wait_until("nobody to be told", || {
        raise(&daemon, 1);
        daemon.members() == 0
    });
    TestClient::attach(&daemon).send(&ClientMsg::Detach);
    wait_until("it to leave", || daemon.with_hub(|_, audience| audience.clients()) == 1);
    assert!(!daemon.is_ending());
    drop(go_on);
    wait_until("the pane", || daemon.panes().len() == 1);
    wait_until("both to leave", || daemon.threads.running() == 3);
    assert!(!daemon.is_ending());
}

#[test]
fn who_comes_as_the_last_one_leaves_is_served_or_told() {
    let (mut served, mut told) = (0, 0);
    for round in 0..60 {
        let daemon = start_within(patient(), quiet(), |_| {});
        let last = TestClient::attach(&daemon);
        let next = connect(&daemon);
        wait_until("it to be taken", || daemon.threads.running() == 6);
        let (both, leaving) = (Barrier::new(2), &last.conn);
        let answer = thread::scope(|scope| {
            scope.spawn(|| {
                both.wait();
                write_frame(leaving, &ClientMsg::Detach).unwrap();
            });
            both.wait();
            thread::sleep(Duration::from_micros(20 * round));
            greet(&next)
        });
        match answer {
            Some(HandshakeAnswer::Leaving) => {
                told += 1;
                daemon.daemon.wait();
            }
            Some(HandshakeAnswer::Welcome { .. }) => {
                served += 1;
                wait_until("the other one to leave", || daemon.threads.running() == 5);
                assert!(!daemon.is_ending());
                let _ = next_frame(&next).expect("its first message");
            }
            other => panic!("neither served nor told: {other:?}"),
        }
    }
    assert_eq!(served + told, 60);
}

#[test]
fn a_connection_to_a_daemon_that_was_stopped_gets_leaving() {
    let daemon = start_within(patient(), quiet(), |_| {});
    let late = connect(&daemon);
    wait_until("it to be taken", || daemon.threads.running() == 4);
    daemon.begin_end("a test is over");
    assert_eq!(greet(&late), Some(HandshakeAnswer::Leaving));
}

#[test]
fn who_was_not_accepted_yet_at_the_end_gets_leaving() {
    let daemon = daemon();
    // A listener that nobody has accepted from, in place of the daemon's own.
    let at = endpoint();
    let listener = Listener::bind(at.path()).unwrap();
    let late = [(); 3].map(|()| Conn::connect(at.path()).unwrap());
    daemon.begin_end("a test is over");
    daemon.daemon.shared.accept(listener);
    for conn in &late {
        assert_eq!(greet(conn), Some(HandshakeAnswer::Leaving));
        assert_closed(conn);
    }
}

#[test]
fn who_is_accepted_as_the_end_begins_gets_leaving() {
    let daemon = daemon();
    // The first thing the end does that an accepted connection meets.
    daemon.reaper.end(Instant::now() + SOON);
    let late = connect(&daemon);
    assert_eq!(greet(&late), Some(HandshakeAnswer::Leaving));
    assert_closed(&late);
}

#[test]
fn a_pane_that_starts_after_the_end_is_refused_and_ended() {
    let dir = TempDir::new("late-pane");
    let (started, ended) = (dir.path().join("started"), dir.path().join("ended"));
    let script = format!(
        "trap 'echo > {}; exit' HUP; echo > {}; while [ -e {} ]; do sleep 0.05; done",
        ended.display(),
        started.display(),
        dir.path().display()
    );
    let Some((_, args)) = testing::script(&script, None) else {
        return;
    };
    let (reached, starting) = channel();
    let (go_on, held) = channel::<()>();
    let held = Mutex::new(held);
    let hold = move || {
        reached.send(()).unwrap();
        let _ = lock(&held).recv();
    };
    let deadlines = Deadlines {
        threads: Duration::from_millis(400),
        ..Deadlines::default()
    };
    let daemon = start_within(deadlines, quiet(), |hub| hub.on_spawn = Some(Arc::new(hold)));
    let mut client = TestClient::attach(&daemon);
    client.request(new_pane(WireKind::Shell, args));
    starting.recv_timeout(SOON).expect("the start of the program");
    daemon.daemon.shutdown();
    assert!(matches!(daemon.reported(), Report::ThreadsLeft(_)));
    assert!(!started.exists());
    drop(go_on);
    wait_until("the thread to end", || daemon.threads.running() == 0);
    assert!(daemon.panes().is_empty());
    if started.exists() {
        wait_until("the program to be told to end", || ended.exists());
    }
}

#[test]
fn a_client_that_does_not_read_its_bye_does_not_hold_up_the_end() {
    let daemon = daemon();
    let stuck = welcomed(&daemon);
    served(&daemon, 0).reply(1, Err("x".repeat(BLOCKING)));
    // Its sender is stuck by now: how long the encoding takes is not what is measured.
    read_up_to_a_body_of(&stuck, BLOCKING);
    let from = Instant::now();
    daemon.daemon.shutdown();
    let took = from.elapsed();
    assert!(
        (Deadlines::default().bye..Duration::from_secs(1)).contains(&took),
        "{took:?}"
    );
}

#[test]
fn kill_server_says_bye_and_ends_the_daemon() {
    let daemon = start_within(patient(), quiet(), |_| {});
    let mut clients = [(); 2].map(|()| TestClient::attach(&daemon));
    let pid = clients[0].shell();
    let program = daemon.panes()[0].pid;
    assert!(program.is_some(), "pane {pid} runs");
    let asked = clients[0].request(Request::KillServer);
    let answers = clients[0].drain();
    let [.., answer, bye] = &answers[..] else {
        panic!("{answers:?}");
    };
    let done = DaemonMsg::Reply {
        id: asked,
        result: Ok(ReplyBody::Done),
    };
    assert_eq!(*answer, done);
    let expected = DaemonMsg::Bye {
        reason: "the daemon was told to end".into(),
    };
    assert_eq!(*bye, expected);
    assert_eq!(clients[1].drain().pop(), Some(expected));
    daemon.daemon.wait();
    assert!(daemon.panes().is_empty());
    assert!(!Path::new(daemon.at.path()).exists());
}

#[test]
fn shutdown_during_a_flood_ends_every_thread() {
    let dir = TempDir::new("flooded-end");
    // The client that reads has the time to take its goodbye also on a busy machine; the one that does not is
    // cut off after it.
    let deadlines = Deadlines {
        bye: Duration::from_secs(3),
        ..patient()
    };
    // Little history: to re-wrap a lot of it takes longer than is waited for at the end.
    let daemon = start_within(deadlines, quiet(), |hub| hub.history = 100);
    let mut reading = TestClient::attach(&daemon);
    let stuck = welcomed(&daemon);
    let script = flood(&dir.path().join("stop"));
    let (Some(one), Some(two)) = (reading.run(&script), reading.run(&script)) else {
        return;
    };
    let ui = UiState {
        focus: None,
        grid: true,
        sidebar: true,
    };
    reading.show(&[one, two], SIZE);
    for pane in [one, two] {
        reading.picture_until(pane, "a frame", |_| true);
    }
    // Large enough for its sender to be in the middle of one for good before long.
    let panes = vec![(one, 200, 500), (two, 200, 500)];
    write_frame(&stuck, &ClientMsg::View { panes, ui }).unwrap();
    wait_until("its size", || daemon.sizes(two) == [(200, 500); 2]);
    daemon.settled_turns(1);
    // The other one goes on with pictures that take no time to make. It types, to have the sizes back.
    reading.paste(one, "");
    reading.paste(two, "");
    reading.show(&[one, two], SIZE);
    for pane in [one, two] {
        wait_until("the small size", || daemon.sizes(pane) == [SIZE; 2]);
        let before = reading.picture(pane).seq;
        // This has failed for a reason that is not known: whether the pane, its sender or the client stood still.
        let state = || (daemon.rev(pane), daemon.sizes(pane), served(&daemon, 0).turns());
        let from = state();
        let small = |p: &Picture| p.size() == SIZE && p.seq > before + 3;
        let seen = catch_unwind(AssertUnwindSafe(|| reading.picture_until(pane, "small frames", small)));
        assert!(
            seen.is_ok(),
            "pane {pane}: rev, sizes and turns were {from:?} and are {:?}, seq was {before} and is {}",
            state(),
            reading.picture(pane).seq
        );
    }
    let from = Instant::now();
    daemon.daemon.shutdown();
    let took = from.elapsed();
    assert!(took < SOON, "{took:?}");
    assert_eq!(daemon.threads.running(), 0);
    assert_eq!(Arc::strong_count(&daemon.daemon.shared), 1, "no thread has it");
    let last = reading.drain().pop();
    assert!(
        matches!(last, Some(DaemonMsg::Bye { .. })),
        "nothing follows it: {last:?}"
    );
}

/// The agents of the next limits message on `conn` that has `done` of them, as a client of protocol 2.1
/// reads it.
fn limits_of_2_1(conn: &Conn, done: usize) -> Vec<crate::proto::tests::of_2_1::Agent> {
    loop {
        let body = next_frame(conn).expect("the daemon goes on");
        if !crate::proto::is_limits(&body) {
            continue;
        }
        let read: crate::proto::tests::of_2_1::Limits = decode(&body).expect("limits that 2.1 can read");
        if read.agents.len() == done {
            return read.agents.iter().map(|a| a.agent).collect();
        }
    }
}

#[test]
fn a_client_of_2_1_and_one_of_today_are_each_sent_what_they_read() {
    use crate::proto::WireAgent;
    use crate::proto::tests::of_2_1::Agent;
    let daemon = start(quiet(), SOON, |_| {});
    let older = connect(&daemon);
    write_frame(&older, &hello(PROTO_MAJOR, 1)).unwrap();
    let answer: HandshakeAnswer = decode(&next_frame(&older).unwrap()).unwrap();
    assert!(matches!(answer, HandshakeAnswer::Welcome { .. }), "{answer:?}");
    let mut client = TestClient::attach(&daemon);
    let Some((_, args)) = testing::script("sleep 30", None) else {
        return;
    };
    for kind in [WireKind::Claude, WireKind::Agy, WireKind::Opencode] {
        client.request(new_pane(kind, args.clone()));
    }
    let agents = client.recv_until("three agents", |msg| match msg {
        DaemonMsg::Limits(view) if view.agents.len() == 3 => Some(view.agents),
        _ => None,
    });
    let agents: Vec<_> = agents.iter().map(|a| a.agent).collect();
    assert_eq!(agents, [WireAgent::Claude, WireAgent::Agy, WireAgent::Opencode]);
    assert_eq!(limits_of_2_1(&older, 1), [Agent::Claude]);
    // And what one of 2.1 gets on attaching to these panes.
    let late = connect(&daemon);
    write_frame(&late, &hello(PROTO_MAJOR, 1)).unwrap();
    next_frame(&late).unwrap();
    assert_eq!(limits_of_2_1(&late, 1), [Agent::Claude]);
}

/// The variants of the daemon's messages that `conn` is sent before the next limits, which is the last state.
fn variants_until_limits(conn: &Conn) -> Vec<u32> {
    let mut variants = Vec::new();
    loop {
        let body = next_frame(conn).expect("the daemon goes on");
        variants.push(decode(&body).expect("a variant"));
        if crate::proto::is_limits(&body) {
            return variants;
        }
    }
}

#[test]
fn what_a_program_says_of_itself_reaches_the_clients_that_can_read_it() {
    use crate::proto::{PaneReportView, StatusView};
    let daemon = start(quiet(), SOON, |_| {});
    let mut client = TestClient::attach(&daemon);
    let report = "printf '\\033]7501;state=blocked\\007'; sleep 30";
    let Some((_, args)) = testing::script(report, None) else {
        return;
    };
    // Not `run`, which reads up to the answer: the report can come before it.
    client.request(new_pane(WireKind::Shell, args));
    let reports: Vec<PaneReportView> = client.recv_until("the report", |msg| match msg {
        DaemonMsg::Reports(reports) if !reports.is_empty() => Some(reports),
        _ => None,
    });
    let pane = reports[0].pane;
    assert!(
        matches!(&reports[..], [r] if matches!(&r.status, Some(StatusView::NeedsYou { what, .. }) if what == "input")),
        "{reports:?}"
    );
    // One that attaches now has them among the states, and one that cannot read them is sent none.
    for (minor, sent) in [(PROTO_MINOR, true), (REPORT_MINOR - 1, false)] {
        let late = connect(&daemon);
        write_frame(&late, &hello(PROTO_MAJOR, minor)).unwrap();
        next_frame(&late).unwrap();
        let variants = variants_until_limits(&late);
        assert_eq!(variants.contains(&11), sent, "2.{minor}: {variants:?}");
    }
    client.request(Request::Close { pane });
    client.recv_until("no report any more", |msg| match msg {
        DaemonMsg::Reports(reports) if reports.is_empty() => Some(()),
        _ => None,
    });
}

#[test]
fn the_state_a_program_reports_beats_the_one_read_of_its_session() {
    use crate::model::{Agent, Snapshot};
    use crate::proto::StatusView;
    let poll = |panes: &[PaneInfo]| {
        let now = Utc::now();
        let session = Session::new(Agent::Claude, "abc", Path::new("/tmp"), now, Status::Idle);
        Update {
            snapshot: Snapshot {
                at: now,
                sessions: vec![session],
            },
            links: panes.iter().map(|p| (p.id, 0)).collect(),
            alerts: vec![],
            limits: vec![],
        }
    };
    let daemon = start(polling(Duration::from_millis(50), poll), SOON, |_| {});
    let mut client = TestClient::attach(&daemon);
    let Some((_, args)) = testing::script("printf '\\033]7501;state=working\\007'; sleep 30", None) else {
        return;
    };
    client.request(new_pane(WireKind::Shell, args));
    client.recv_until("the reported state on the session", |msg| match msg {
        DaemonMsg::Stats(stats) => {
            let status = stats.sessions.first().map(|s| &s.status);
            matches!(status, Some(StatusView::Working { .. })).then_some(())
        }
        _ => None,
    });
}

/// Reads until the reports have `pane` marked as finished, or not.
fn finished(client: &mut TestClient, pane: PaneId, marked: bool) {
    client.recv_until("the mark", |msg| match msg {
        DaemonMsg::Reports(reports) => {
            let has = reports.iter().any(|r| r.pane == pane && r.finished);
            (has == marked).then_some(())
        }
        _ => None,
    });
}

#[test]
fn a_finish_is_marked_until_a_client_has_the_pane_before_its_user() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    // Each line typed is one piece of work, done at once.
    let script = "while read x; do printf '\\033]7501;state=working\\007\\033]7501;state=done\\007%s-done\\n' $x; done";
    if client.run(script).is_none() {
        return;
    }
    let pane = daemon.panes()[0].id;
    client.view(Some(pane), false, true);
    let work = |what: &str| {
        daemon.feed(pane, &format!("{what}\n"));
        daemon.prints(pane, &format!("{what}-done"));
    };
    // Looked at: nothing to mark.
    wait_until("the view", || daemon.with_hub(|hub, _| hub.is_looked_at(pane)));
    work("one");
    daemon.settle();
    assert_eq!(daemon.with_hub(|hub, _| hub.log.len()), 0);
    // The terminal is left for another window.
    client.send(&ClientMsg::Looking(false));
    wait_until("to be told", || !daemon.with_hub(|hub, _| hub.is_looked_at(pane)));
    work("two");
    finished(&mut client, pane, true);
    client.send(&ClientMsg::Looking(true));
    finished(&mut client, pane, false);
    // Typing into a pane is looking at it, whatever was said before.
    client.send(&ClientMsg::Looking(false));
    wait_until("to be told", || !daemon.with_hub(|hub, _| hub.is_looked_at(pane)));
    work("three");
    finished(&mut client, pane, true);
    client.send(&ClientMsg::Paste { pane, text: " ".into() });
    finished(&mut client, pane, false);
}

#[test]
fn what_a_program_copies_is_sent_to_the_clients() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    let Some((_, args)) = testing::script("printf '\\033]52;c;aGk=\\007'; sleep 30", None) else {
        return;
    };
    client.request(new_pane(WireKind::Shell, args));
    let text = client.recv_until("the text", |msg| match msg {
        DaemonMsg::Clipboard { text, .. } => Some(text),
        _ => None,
    });
    assert_eq!(text, "hi");
}

// Commands of their own.

/// The words of a command that runs `script`, which finds `words` as its `$1` and on.
fn words_of(script: &str, words: &[&str]) -> Option<Vec<String>> {
    let (program, mut args) = testing::script(script, None)?;
    args.extend(["_"].iter().chain(words).map(|w| w.to_string()));
    Some([program].into_iter().chain(args).collect())
}

fn new_command(argv: &[String], agent: Option<&str>) -> Request {
    Request::NewCommand {
        cwd: temp(),
        argv: argv.to_vec(),
        agent: agent.map(String::from),
        name: None,
        env: vec![],
        size: SIZE,
    }
}

/// A client of protocol 2.`minor`.
fn client_of(daemon: &Running, minor: u16) -> TestClient {
    let conn = connect(daemon);
    write_frame(&conn, &hello(PROTO_MAJOR, minor)).unwrap();
    next_frame(&conn).unwrap();
    TestClient::over(conn)
}

/// What the screen of `pane` shows, read until it has `needle`.
fn prints(client: &mut TestClient, pane: PaneId, needle: &str) {
    client.show(&[pane], SIZE);
    client.picture_until(pane, needle, |p| p.rows().iter().any(|row| row.contains(needle)));
}

#[test]
fn any_command_runs_in_a_pane_with_its_words_and_its_exit_code() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    // Each word arrives as it was given: no shell of stalldeck's has been at it.
    let Some(argv) = words_of("printf '<%s>' \"$@\"; exit 3", &["a b", "$HOME;*"]) else {
        return;
    };
    let asked = client.request(new_command(&argv, None));
    let (mut commands, mut answer) = (None, None);
    while commands.is_none() || answer.is_none() {
        match client.recv().expect("still there") {
            DaemonMsg::Commands(all) if !all.is_empty() => commands = Some(all),
            DaemonMsg::Reply { id, result } if id == asked => answer = Some(result),
            _ => {}
        }
    }
    let pane = pane_of(answer.unwrap());
    let commands = commands.unwrap();
    assert_eq!((commands.len(), commands[0].pane, &commands[0].argv), (1, pane, &argv));
    prints(&mut client, pane, "<a b><$HOME;*>");
    client.panes_until("its exit code", |panes| {
        panes
            .iter()
            .any(|p| p.id == pane && p.exit_code == Some(3) && p.kind == WireKind::Command)
    });

    // A restart runs the same words again, in a pane that is told of as well.
    let again = pane_of(client.ask(restart(pane)));
    client.panes_until("the new pane", |panes| ids(panes) == [again]);
    prints(&mut client, again, "<a b><$HOME;*>");
    assert_eq!(
        daemon.with_hub(|hub, _| hub.commands().map(|(id, r)| (id, r.argv.clone())).collect::<Vec<_>>()),
        [(again, argv)]
    );
}

#[test]
fn a_command_that_cannot_be_one_is_refused() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    for argv in [vec![], vec![String::new()], vec!["a".to_string(); 101]] {
        assert!(client.ask(new_command(&argv, None)).is_err(), "{}", argv.len());
    }
    let no_such = vec!["/nonexistent/program".to_string()];
    let refused = client.ask(new_command(&no_such, None)).unwrap_err();
    assert!(refused.contains("/nonexistent/program"), "{refused}");
    // Nor is the kind one that a plain new pane can have.
    let refused = client.ask(new_pane(WireKind::Command, vec![])).unwrap_err();
    assert!(refused.contains("needs its command"), "{refused}");
    assert!(daemon.with_hub(|hub, _| hub.panes.is_empty()));
}

#[test]
fn a_layout_with_commands_runs_them_only_once_they_are_confirmed() {
    let dir = TempDir::new("confirm");
    let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
    let mut client = TestClient::attach(&daemon);
    let Some(argv) = words_of("echo ran-\"$1\"; exec cat", &["it"]) else {
        return;
    };
    let command = SavedPane {
        kind: "command".into(),
        cwd: temp().into(),
        name: Some("dev".into()),
        session: None,
        command: argv.clone(),
        agent: None,
    };
    save_panes(&dir, "work", vec![command.clone()], 0);

    let Ok(ReplyBody::Confirm(commands)) = client.ask(load("work")) else {
        panic!("it asks first");
    };
    assert_eq!(commands.len(), 1);
    assert_eq!(
        (&commands[0].argv, &commands[0].cwd, commands[0].name.as_deref()),
        (&argv, &temp(), Some("dev"))
    );
    assert!(daemon.with_hub(|hub, _| hub.panes.is_empty()), "nothing has run");

    let confirmed = |commands| Request::LoadConfirmed {
        name: "work".into(),
        resume: false,
        env: vec![],
        size: SIZE,
        commands,
    };
    // What was read is not what the file has any more.
    let mut other = command.clone();
    other.command.push("more".into());
    save_panes(&dir, "work", vec![other], 0);
    let refused = client.ask(confirmed(commands.clone())).unwrap_err();
    assert!(refused.contains("has changed"), "{refused}");
    assert!(daemon.with_hub(|hub, _| hub.panes.is_empty()));

    save_panes(&dir, "work", vec![command], 0);
    assert!(matches!(client.ask(confirmed(commands)), Ok(ReplyBody::Loaded { .. })));
    let pane = daemon.with_hub(|hub, _| hub.panes[0].id);
    prints(&mut client, pane, "ran-it");

    // And the layout that is saved of it has the words, not a line.
    let saved = client.ask(Request::SaveLayout { name: "again".into() });
    assert!(matches!(saved, Ok(ReplyBody::Saved(_))), "{saved:?}");
    let again = layout::load(dir.path(), "again").unwrap();
    assert_eq!(
        (again.panes[0].kind.as_str(), &again.panes[0].command),
        ("command", &argv)
    );
}

#[test]
fn an_older_client_is_shown_a_shell_and_is_refused_a_layout_with_commands() {
    let dir = TempDir::new("confirm-old");
    let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
    let mut old = client_of(&daemon, COMMAND_MINOR - 1);
    let Some(argv) = words_of("exec cat", &[]) else {
        return;
    };
    let command = SavedPane {
        kind: "command".into(),
        cwd: temp().into(),
        name: None,
        session: None,
        command: argv.clone(),
        agent: None,
    };
    save_panes(&dir, "work", vec![command], 0);
    let refused = old.ask(load("work")).unwrap_err();
    assert!(refused.contains("cannot show"), "{refused}");
    assert!(daemon.with_hub(|hub, _| hub.panes.is_empty()));

    // What a newer client starts it is told of as a shell, and it hears nothing it cannot read.
    let mut new = TestClient::attach(&daemon);
    pane_of(new.ask(new_command(&argv, None)));
    let mut kinds = Vec::new();
    old.recv_until("the pane", |msg| {
        assert!(!matches!(msg, DaemonMsg::Commands(_)), "{msg:?}");
        match msg {
            DaemonMsg::Panes(panes) if !panes.is_empty() => {
                kinds = panes.iter().map(|p| p.kind).collect();
                Some(())
            }
            _ => None,
        }
    });
    assert_eq!(kinds, [WireKind::Shell]);

    // One that attaches now is told what runs before it is told of the panes.
    let mut late = client_of(&daemon, COMMAND_MINOR);
    let first = late.recv_until("the panes", |msg| match msg {
        DaemonMsg::Commands(_) => Some(true),
        DaemonMsg::Panes(_) => Some(false),
        _ => None,
    });
    assert!(first, "the commands come first");
}

#[test]
fn a_pane_that_is_moved_keeps_its_new_place_in_the_list_and_in_a_layout() {
    let dir = TempDir::new("move");
    let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
    let mut client = TestClient::attach(&daemon);
    let mut open = |name: &str| {
        let pane = client.shell();
        client.ask(rename(pane, name)).unwrap();
        pane
    };
    let (first, second, third) = (open("one"), open("two"), open("three"));
    let moved = |pane, up| Request::Move { pane, up };

    assert_eq!(client.ask(moved(third, true)), Ok(ReplyBody::Done));
    client.panes_until("the third second", |panes| ids(panes) == [first, third, second]);
    assert_eq!(client.ask(moved(first, false)), Ok(ReplyBody::Done));
    client.panes_until("the first second", |panes| ids(panes) == [third, first, second]);
    // At either end it stays where it is.
    for (pane, up) in [(third, true), (second, false)] {
        assert_eq!(client.ask(moved(pane, up)), Ok(ReplyBody::Done));
    }
    assert_eq!(client.ask(moved(0, true)), Err(GONE.into()));

    let saved = client.ask(Request::SaveLayout { name: "order".into() });
    assert!(matches!(saved, Ok(ReplyBody::Saved(_))), "{saved:?}");
    let names: Vec<_> = layout::load(dir.path(), "order")
        .unwrap()
        .panes
        .into_iter()
        .map(|p| p.name.unwrap_or_default())
        .collect();
    assert_eq!(names, ["three", "one", "two"]);
}
