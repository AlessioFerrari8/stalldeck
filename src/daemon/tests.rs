//! Daemons in this process, each on an endpoint of its own, with clients that speak the protocol.
//! Their panes run the test shell, whatever kind they are.

use super::keeper::ROUND_GAP;
use super::*;
use crate::hub::testing::{needs_you_update, stats, wait_until};
use crate::hub::{LOG_CAP, LogLevel};
use crate::layout::{self, Layout, SavedPane};
use crate::limits::tap::{parse_payload, write_state};
use crate::platform::testing::{self, Endpoint, TempDir, endpoint, in_thread};
use crate::proto::{
    ClientMsg, Depth, FRAME_MAX, FrameError, HandshakeAnswer, Hello, LimitsView, LogEntryView, PRE_WELCOME_MAX,
    PROTO_MAJOR, PROTO_MINOR, PaneId, PaneMeta, ReplyBody, Request, TermCaps, UiState, WireKind, decode, read_frame,
    write_frame,
};
use crate::pty::Kind;
use crate::stats::{AlertMsg, NullStats, Options, PaneInfo, StatsSource, Update, start_with};
use chrono::Utc;
use std::io::{Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Barrier, Weak};

/// The name that makes the thread which is asked to give it to a pane panic, with the Hub locked.
pub const PANIC: &str = "panic with the Hub locked";

/// As long as a pane has this name, each round of the keeper panics, with the Hub locked.
pub const PANIC_ROUND: &str = "panic in each round";

/// The program of a pane with this name ends between two steps of the keeper (see [`end_unseen`]).
pub const ENDS_UNSEEN: &str = "ends unseen";

/// Runs in each round of the keeper, right after the clients were told: ends the program of a pane
/// called [`ENDS_UNSEEN`] that they have just heard has hung up, and has its exit code be known
/// before the round goes on.
pub fn end_unseen(hub: &mut Hub, audience: &Audience) {
    let told = |id: PaneId| audience.told_panes().iter().find(|p| p.id == id);
    for pane in &mut hub.panes {
        if pane.name.as_deref() == Some(ENDS_UNSEEN) && told(pane.id).is_some_and(|p| p.exited && p.exit_code.is_none())
        {
            pane.kill();
            wait_until("the program to end", || pane.exit_code().is_some());
        }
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
        deadlines: Deadlines {
            hello,
            // What has to be quick is measured where it is tested.
            threads: SOON,
            ..Deadlines::default()
        },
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
        let conn = welcomed(daemon);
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
        }
    }

    fn send(&self, msg: &ClientMsg) {
        write_frame(&self.conn, msg).unwrap();
    }

    /// The next message, or `None` when the daemon has closed the connection.
    fn recv(&mut self) -> Option<DaemonMsg> {
        match self.inbox.recv_timeout(SOON) {
            Ok(msg) => {
                if let DaemonMsg::Panes(panes) = &msg {
                    self.panes = panes.clone();
                }
                Some(msg)
            }
            Err(RecvTimeoutError::Disconnected) => None,
            Err(RecvTimeoutError::Timeout) => panic!("nothing came"),
        }
    }

    /// Reads until `pick` finds what it looks for.
    fn recv_until<T>(&mut self, what: &str, mut pick: impl FnMut(DaemonMsg) -> Option<T>) -> T {
        let end = Instant::now() + SOON;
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

    /// Opens a shell that waits for input.
    fn shell(&mut self) -> PaneId {
        let opened = self.ask(new_pane(WireKind::Shell, vec![]));
        pane_of(opened)
    }

    fn view(&self, focus: Option<PaneId>, grid: bool, sidebar: bool) {
        let ui = UiState { focus, grid, sidebar };
        self.send(&ClientMsg::View { panes: vec![], ui });
    }

    /// Returns once the daemon has handled all that was sent so far.
    fn sync(&mut self) {
        assert!(self.ask(Request::RecentDirs).is_ok());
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
    // Version 2.300, then what cannot be the rest of a `Hello`.
    send_raw(&conn, &[&[2, 0xac, 2][..], &[0xff; 12]].concat());
    let HandshakeAnswer::Refused { reason } = decode(&next_frame(&conn).unwrap()).unwrap() else {
        panic!("not refused");
    };
    let pid = format!("process {}", std::process::id());
    for part in [&format!("{PROTO_MAJOR}.{PROTO_MINOR}"), "2.300", &pid] {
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
    send_raw(&broken, &[1, 0, 0xff, 0xff, 0xff]);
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
    for _ in 0..15 {
        let (clients, last) = attach_among_alerts(&daemon, raised);
        raised = last;
        for mut client in clients {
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
    // It lets go of the terminal a while before it ends, so the code comes later than the exit.
    let Some(pane) = client.run("read x; exec <&- >&- 2>&-; sleep 0.4; exit 3") else {
        return;
    };
    let pid = client.panes[0].pid;
    assert!(pid.is_some() && !client.panes[0].exited);
    daemon.with_hub(|hub, _| hub.paste(pane, "\n"));
    client.panes_until("the exit", |panes| panes[0].exited);
    assert_eq!(client.panes[0].exit_code, None);
    client.panes_until("the exit code", |panes| panes[0].exit_code == Some(3));
    assert_eq!((client.panes[0].id, client.panes[0].pid), (pane, pid));
}

#[test]
fn an_exit_code_that_comes_right_after_a_round_is_told() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    // It hangs up and goes on running, until it is ended behind the back of the round.
    let Some((_, args)) = testing::script("exec sleep 30 <&- >&- 2>&-", None) else {
        return;
    };
    let mut req = new_pane(WireKind::Shell, args);
    if let Request::NewPane { name, .. } = &mut req {
        *name = Some(ENDS_UNSEEN.into());
    }
    pane_of(client.ask(req));
    client.panes_until("the exit", |panes| panes[0].exited);
    assert_eq!(client.panes[0].exit_code, None);
    client.panes_until("the exit code", |panes| panes[0].exit_code.is_some());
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
    // It has hung up long ago, so its end is nothing that anybody is woken for.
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
    let mut client = TestClient::attach(&daemon);
    // An agent's screen is scanned again when it has changed, and the last scan is the last round.
    if client
        .run_as(WireKind::Codex, "echo ready; sleep 0.2; echo set; sleep 30")
        .is_none()
    {
        return;
    }
    wait_until("the last scan", || {
        daemon.with_hub(|hub, _| hub.panes[0].rev() >= 2 && hub.scan_due(Instant::now()).is_none())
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
    let id = late.request(Request::RecentDirs);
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
            title: "api needs you".into(),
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
        client.request(Request::RecentDirs);
        client.request(rename(pane, "too late"));
        audience.member(0).expect("a member").close();
    });
    client.drain();
    wait_until("it to leave", || daemon.members() == 0);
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
    let asked = late.request(Request::RecentDirs);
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

#[test]
fn no_variable_a_client_sends_reaches_a_program() {
    let dir = TempDir::new("variables");
    save(&dir, "work", &[&temp()], 0);
    let daemon = start(quiet(), SOON, |hub| hub.layouts_dir = Some(dir.path().into()));
    let mut client = TestClient::attach(&daemon);
    // Written for the shell of the tests, which has a twin on no other system.
    if testing::script("", None).is_none() {
        return;
    }
    let sent = vec![("STALLDECK_TEST".to_string(), "x".to_string())];
    let mut requests = [new_pane(WireKind::Shell, vec![]), restart(1), load("work")];
    for req in &mut requests {
        let (Request::NewPane { env, .. } | Request::Restart { env, .. } | Request::LoadLayout { env, .. }) = req
        else {
            panic!("{req:?} starts nothing");
        };
        *env = sent.clone();
    }
    for req in requests {
        let what = format!("{req:?}");
        client.ask(req).unwrap();
        let pane = client.panes[0].id;
        let ask = "printf '\\033]2;[%s]\\007' \"$STALLDECK_TEST\"\n";
        daemon.with_hub(|hub, _| hub.paste(pane, ask));
        client.panes_until("the title", |panes| panes[0].title.starts_with('['));
        assert_eq!(client.panes[0].title, "[]", "{what}");
        daemon.with_hub(|hub, _| hub.paste(pane, "exit\n"));
        client.panes_until("the exit", |panes| panes[0].exited);
        // The restart needs the pane, the layout needs that there is none.
        if what.starts_with("Restart") {
            client.ask(Request::Close { pane }).unwrap();
        }
    }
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
    };
    let kind = SavedPane {
        kind: huge.clone(),
        ..shell.clone()
    };
    let cwd = SavedPane {
        cwd: format!("/{huge}").into(),
        ..shell.clone()
    };
    let session = SavedPane {
        session: Some(huge.clone()),
        ..shell.clone()
    };
    let name = SavedPane {
        name: Some(huge),
        ..shell
    };
    for (called, pane) in [("kind", kind), ("cwd", cwd), ("session", session), ("name", name)] {
        save_panes(&dir, called, vec![pane], 0);
    }
    // Kept whole, the alerts of so many loads would not fit the first messages of a client.
    for n in 0..21 {
        let ui = UiState {
            focus: None,
            grid: true,
            sidebar: false,
        };
        let loaded = asking.ask(load(["kind", "cwd", "session"][n % 3]));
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

#[test]
fn recent_folders_are_offered() {
    let daemon = daemon();
    let mut client = TestClient::attach(&daemon);
    client.shell();
    assert_eq!(client.ask(Request::RecentDirs), Ok(ReplyBody::Dirs(vec![temp()])));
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
fn nobody_is_taken_once_the_end_has_begun() {
    let daemon = daemon();
    let late = connect(&daemon);
    wait_until("it to be taken", || daemon.threads.running() == 4);
    daemon.begin_end("a test is over");
    let _ = write_frame(&late, &hello(PROTO_MAJOR, PROTO_MINOR));
    assert!(next_frame(&late).is_err(), "it was welcomed");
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
    let daemon = daemon();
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
