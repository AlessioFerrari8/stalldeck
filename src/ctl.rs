//! `stalldeck ls` and `stalldeck kill-server`: clients without a deck, which ask the daemon something
//! and leave. Neither starts a daemon.

use crate::hub::{LedgerEntry, plain, summary};
use crate::model::{project_name, table};
use crate::platform::{self, SocketId};
use crate::proto::{
    ClientMsg, DaemonMsg, Depth, FRAME_MAX, HandshakeAnswer, Hello, PROTO_MAJOR, PROTO_MINOR, PaneMeta, Request,
    StatsView, TermCaps, decode, read_frame, write_frame,
};
use crate::pty::Kind;
use crate::runtime::{self, LEAVING, Place, RETRY, looked_in, no_daemon};
use crate::transport::Conn;
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

/// How long a daemon is given to answer.
const ANSWER: Duration = Duration::from_secs(5);
/// How long it is given to end: it waits for its clients, its threads and its programs, each with a
/// limit, and all of them together take less.
const END: Duration = Duration::from_secs(10);
/// The longest answer to a question that is read, in bytes.
const TYPED_MAX: u64 = 1024;

/// A connection to a daemon.
struct Link<'a> {
    place: &'a Place,
    conn: Conn,
    /// Which socket it was made to. `None` when that was gone right after.
    socket: Option<SocketId>,
    /// The daemon's process, once it has welcomed this client.
    pid: Option<u32>,
    /// What the daemon sends, from a thread that reads it: a read has no time limit of its own. The
    /// thread does not read on before the last message was taken, so what waits while a user thinks
    /// about an answer waits in the daemon, which keeps only the newest of it.
    inbox: Receiver<Vec<u8>>,
}

impl Drop for Link<'_> {
    fn drop(&mut self) {
        self.conn.interrupt();
    }
}

impl<'a> Link<'a> {
    /// Attaches to the daemon at `place`, which has `answer` to say yes. `None` when there is none, also
    /// when there was one that is leaving: it is gone then, and nobody has taken its place.
    fn open(place: &'a Place, answer: Duration) -> Result<Option<Link<'a>>> {
        if !place.is_there()? {
            return Ok(None);
        }
        let until = Instant::now() + END;
        while let Some(conn) = place.find_daemon(LEAVING)? {
            let mut link = Link::over(place, conn)?;
            // A daemon that is leaving can have answered and closed the connection already.
            let _ = write_frame(&link.conn, &hello());
            let Some(answer) = link.next(answer)? else {
                return Err(link.closed());
            };
            match decode(&answer)? {
                HandshakeAnswer::Welcome { pid, .. } => {
                    link.pid = Some(pid);
                    return Ok(Some(link));
                }
                HandshakeAnswer::Refused { reason } => bail!("{}", plain(&reason, FRAME_MAX)),
                HandshakeAnswer::Leaving => {
                    let limit = until.saturating_duration_since(Instant::now());
                    if wait_until_gone(place, link.socket, limit)? == Now::Nobody {
                        break;
                    }
                }
            }
        }
        Ok(None)
    }

    /// Has a thread read what the daemon sends on `conn`.
    fn over(place: &'a Place, conn: Conn) -> Result<Link<'a>> {
        let socket = platform::socket_id(place.socket());
        let (tell, inbox) = sync_channel(0);
        let reader = conn.clone();
        let read = move || {
            while let Ok(body) = read_frame(&reader, FRAME_MAX) {
                if tell.send(body).is_err() {
                    return;
                }
            }
        };
        thread::Builder::new()
            .spawn(read)
            .context("cannot start a thread to read from the daemon")?;
        Ok(Link {
            place,
            conn,
            socket,
            pid: None,
            inbox,
        })
    }

    /// The next body, or `None` when the daemon has closed the connection.
    fn next(&self, limit: Duration) -> Result<Option<Vec<u8>>> {
        match self.inbox.recv_timeout(limit) {
            Ok(body) => Ok(Some(body)),
            Err(RecvTimeoutError::Disconnected) => Ok(None),
            Err(RecvTimeoutError::Timeout) => {
                bail!("the daemon does not answer ({})", looked_in(self.place.socket()))
            }
        }
    }

    fn recv(&self, limit: Duration) -> Result<Option<DaemonMsg>> {
        let body = self.next(limit)?;
        Ok(body.map(|body| decode(&body)).transpose()?)
    }

    fn closed(&self) -> anyhow::Error {
        let looked_in = looked_in(self.place.socket());
        anyhow::anyhow!("the daemon closed the connection ({looked_in})")
    }
}

/// The first message. No pane is shown on this terminal, so its colours do not matter.
fn hello() -> Hello {
    Hello {
        proto: PROTO_MAJOR,
        minor: PROTO_MINOR,
        client: env!("CARGO_PKG_VERSION").into(),
        term: TermCaps {
            depth: Depth::Mono,
            ink: (255, 255, 255),
            background: (0, 0, 0),
        },
    }
}

/// Prints the panes of the daemon at `place`. That there is no daemon is an error.
pub fn ls(place: &Place, out: &mut dyn Write) -> Result<()> {
    let Some(link) = Link::open(place, ANSWER)? else {
        bail!(no_daemon(place.socket()));
    };
    let panes = loop {
        match link.recv(ANSWER)? {
            Some(DaemonMsg::Panes(panes)) => break panes,
            Some(_) => {}
            None => return Err(link.closed()),
        }
    };
    let _ = write_frame(&link.conn, &ClientMsg::Detach);
    // Whoever reads the list may have had enough of it (`stalldeck ls | head -1`).
    let _ = out.write_all(list(&panes).as_bytes());
    Ok(())
}

/// One aligned line per pane: its number, kind, name or project, folder, whether it runs, process, size
/// in columns and rows, and rows of history.
fn list(panes: &[PaneMeta]) -> String {
    if panes.is_empty() {
        return "no panes are open\n".into();
    }
    let row = |(i, pane): (usize, &PaneMeta)| {
        let project = || project_name(Path::new(&pane.cwd));
        let state = match (pane.exited, pane.exit_code) {
            (false, _) => "running".into(),
            (true, Some(code)) => format!("exited ({code})"),
            (true, None) => "exited".into(),
        };
        [
            (i + 1).to_string(),
            Kind::from(pane.kind).label().into(),
            plain(&pane.name.clone().unwrap_or_else(project), usize::MAX),
            plain(&pane.cwd, usize::MAX),
            state,
            pane.pid.map_or("pid ?".into(), |pid| format!("pid {pid}")),
            format!("{}x{}", pane.cols, pane.rows),
            format!("history {}", pane.history),
        ]
    };
    let rows: Vec<[String; 8]> = panes.iter().enumerate().map(row).collect();
    table(&rows, &[0]).iter().map(|line| format!("{line}\n")).collect()
}

/// Ends the daemon at `place` with all its panes. Unless `yes`, it asks first when programs still run,
/// and takes the answer from `input`. Returns whether that daemon is gone, which is so too when there was
/// none: whoever asks for this wants that.
pub fn kill_server(place: &Place, yes: bool, input: &mut dyn BufRead, out: &mut dyn Write) -> Result<bool> {
    let Some(mut link) = Link::open(place, ANSWER)? else {
        let _ = writeln!(out, "{}", no_daemon(place.socket()));
        return Ok(true);
    };
    let mut ledger = BTreeMap::new();
    let mut running = 0;
    // The first messages end with the limits.
    loop {
        match link.recv(ANSWER)?.ok_or_else(|| link.closed())? {
            DaemonMsg::Panes(panes) => running = panes.iter().filter(|p| !p.exited).count(),
            DaemonMsg::Stats(stats) => ledger = ledger_of(stats),
            DaemonMsg::Limits(_) => break,
            _ => {}
        }
    }
    if running > 0 && !yes {
        if !confirm(running, input, out)? {
            writeln!(out, "nothing was ended")?;
            return Ok(false);
        }
        // Nothing was read while the user was asked. The daemon may have dropped this client for that,
        // have ended, or be another one by now. The old connection is let go of only after this: a
        // daemon whose panes were closed meanwhile stays as long as it has a client.
        match Link::open(place, ANSWER)? {
            Some(next) if next.pid == link.pid => link = next,
            Some(_) => {
                writeln!(
                    out,
                    "the daemon this was about is gone and another one runs now, so nothing was ended"
                )?;
                return Ok(false);
            }
            // It has ended by itself, which is as good.
            None => {
                let _ = write_summary(out, &summary(&ledger));
                let _ = writeln!(out, "daemon stopped");
                return Ok(true);
            }
        }
    }
    end(&link, ledger, out)?;
    Ok(true)
}

/// Has the daemon end, waits until it is gone, and prints what its sessions cost, of which `ledger` is the
/// last that is known.
fn end(link: &Link, mut ledger: BTreeMap<String, LedgerEntry>, out: &mut dyn Write) -> Result<()> {
    let kill = ClientMsg::Req {
        id: 1,
        req: Request::KillServer,
    };
    let told = write_frame(&link.conn, &kill);
    while let Some(msg) = link.recv(END)? {
        match msg {
            DaemonMsg::Stats(stats) => ledger = ledger_of(stats),
            DaemonMsg::Reply { result: Err(e), .. } => bail!("the daemon goes on: {e}"),
            _ => {}
        }
    }
    // Before the wait: whatever comes of it, nothing else will print them.
    let _ = write_summary(out, &summary(&ledger));
    if let Err(e) = wait_until_gone(link.place, link.socket, END) {
        told.context("the daemon could not be told to end")?;
        return Err(e);
    }
    let _ = writeln!(out, "daemon stopped");
    Ok(())
}

/// Who is where a daemon was that is gone.
#[derive(Debug, PartialEq, Eq)]
enum Now {
    Nobody,
    AnotherDaemon,
}

/// Waits until the daemon is gone that had `socket`. A daemon that ends has said so before that, and has
/// its lock to the last. Another one may be there to take it first, and shows by a socket of its own: it
/// makes that with the lock held. This is seen without connecting, which can still get to the one that
/// ends, or would make this command the first client of the other, which ends when that leaves.
fn wait_until_gone(place: &Place, socket: Option<SocketId>, limit: Duration) -> Result<Now> {
    let until = Instant::now() + limit;
    loop {
        if runtime::lock(&place.pid_file(), Duration::ZERO)?.is_some() {
            return Ok(Now::Nobody);
        }
        let there = platform::socket_id(place.socket());
        if there.is_some() && there != socket {
            return Ok(Now::AnotherDaemon);
        }
        ensure!(
            Instant::now() < until,
            "the daemon is ending, and is still there after {END:?} ({})",
            looked_in(place.socket())
        );
        thread::sleep(RETRY);
    }
}

fn ledger_of(stats: StatsView) -> BTreeMap<String, LedgerEntry> {
    stats
        .ledger
        .into_iter()
        .map(|(key, entry)| (key, entry.into()))
        .collect()
}

/// Asks whether to end `running` programs. Only a yes is one: not an empty line, nor no line at all.
fn confirm(running: usize, input: &mut dyn BufRead, out: &mut dyn Write) -> Result<bool> {
    let (programs, them) = if running == 1 {
        ("program is", "it")
    } else {
        ("programs are", "them")
    };
    write!(out, "{running} {programs} still running. End {them}? [y/N] ")?;
    out.flush()?;
    let mut typed = String::new();
    // What is no text is no yes.
    let read = input.take(TYPED_MAX).read_line(&mut typed);
    if !typed.ends_with('\n') {
        writeln!(out)?;
    }
    let typed = typed.trim().to_ascii_lowercase();
    Ok(read.is_ok() && (typed == "y" || typed == "yes"))
}

/// Prints what each session cost, or nothing when there was none.
pub fn write_summary(out: &mut dyn Write, summary: &[String]) -> std::io::Result<()> {
    if summary.is_empty() {
        return Ok(());
    }
    writeln!(out, "stalldeck · cost by session (API-equivalent)")?;
    summary.iter().try_for_each(|line| writeln!(out, "  {line}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::testing::{Endpoint, endpoint, in_thread, mode_of, set_mode};
    use crate::proto::{LedgerView, LimitsView, PaneId, WireKind};
    use crate::transport::Listener;
    use chrono::{TimeZone, Utc};
    use std::io::BufReader;
    use std::path::PathBuf;
    use std::sync::mpsc::{Receiver, Sender, channel};

    const SOON: Duration = Duration::from_secs(15);

    /// A daemon that does what a test's script says. It has its lock until the script is over.
    struct Scripted {
        place: Place,
        done: Receiver<()>,
        _at: Endpoint,
    }

    /// Where a scripted daemon listens.
    struct Door {
        listener: Listener,
        socket: PathBuf,
    }

    impl Door {
        fn open(socket: &Path) -> Door {
            Door {
                listener: Listener::bind(socket).unwrap(),
                socket: socket.to_path_buf(),
            }
        }

        /// The next client, which has said hello.
        fn next(&self) -> Conn {
            let conn = self.listener.accept().unwrap();
            read_frame(&conn, FRAME_MAX).unwrap();
            conn
        }

        /// The next client, welcomed by the process `pid`.
        fn welcome(&self, pid: u32) -> Conn {
            let conn = self.next();
            write_frame(&conn, &welcome(pid)).unwrap();
            conn
        }

        fn remove(&self) {
            std::fs::remove_file(&self.socket).unwrap();
        }

        /// Has another daemon take the place of this one. From outside it looks as if the lock had never
        /// been free. The old listener stays open, so that the new socket's file is not taken for its own.
        fn replaced(&self) -> Door {
            self.remove();
            Door::open(&self.socket)
        }
    }

    fn scripted_at_the_door(play: impl FnOnce(Door) + Send + 'static) -> Scripted {
        let at = endpoint();
        let place = Place::find(&|_| None, Some(at.path())).unwrap();
        let door = Door::open(at.path());
        let lock = runtime::lock(&place.pid_file(), Duration::ZERO).unwrap().unwrap();
        let done = in_thread(move || {
            play(door);
            drop(lock);
        });
        Scripted { place, done, _at: at }
    }

    /// A daemon of one client, which has not said hello yet.
    fn scripted(play: impl FnOnce(Conn) + Send + 'static) -> Scripted {
        scripted_at_the_door(|door| {
            let conn = door.listener.accept().unwrap();
            door.remove();
            play(conn);
        })
    }

    fn welcome(pid: u32) -> HandshakeAnswer {
        HandshakeAnswer::Welcome {
            proto: PROTO_MAJOR,
            minor: PROTO_MINOR,
            daemon: "0".into(),
            pid,
        }
    }

    /// What a user types at the question, once `meanwhile` is over.
    struct Typed<F>(Option<F>, &'static [u8]);

    impl<F: FnOnce()> Read for Typed<F> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if let Some(meanwhile) = self.0.take() {
                meanwhile();
            }
            self.1.read(buf)
        }
    }

    /// The first messages of a daemon with one pane, in which a program runs.
    fn first(cost: f64) -> [DaemonMsg; 3] {
        let limits = DaemonMsg::Limits(LimitsView { agents: vec![] });
        [DaemonMsg::Panes(vec![pane(1)]), costs(&[("site", None, cost)]), limits]
    }

    /// The next message is the request to end.
    fn is_told_to_end(conn: &Conn) {
        let asked: ClientMsg = decode(&read_frame(conn, FRAME_MAX).unwrap()).unwrap();
        let kill = Request::KillServer;
        assert!(matches!(asked, ClientMsg::Req { req, .. } if req == kill));
    }

    fn pane(id: PaneId) -> PaneMeta {
        PaneMeta {
            id,
            kind: WireKind::Shell,
            cwd: "/work/site".into(),
            name: None,
            title: "a title".into(),
            pid: Some(4242),
            exited: false,
            exit_code: None,
            rows: 24,
            cols: 80,
            history: 120,
            last_session: None,
            spawned_at: Utc::now(),
            workspace: None,
        }
    }

    /// The costs of `sessions` (project, model, cost), each of a million tokens.
    fn costs(sessions: &[(&str, Option<&str>, f64)]) -> DaemonMsg {
        let at = Utc.with_ymd_and_hms(2026, 12, 11, 10, 0, 0).unwrap();
        let entry = |(project, model, cost): &(&str, Option<&str>, f64)| {
            let view = LedgerView {
                kind: WireKind::Claude,
                project: project.to_string(),
                name: None,
                model: model.map(String::from),
                cost: Some(*cost),
                tokens: 1_000_000,
                first_seen: at,
                last_seen: at,
            };
            (project.to_string(), view)
        };
        DaemonMsg::Stats(StatsView {
            at,
            sessions: vec![],
            links: vec![],
            ledger: sessions.iter().map(entry).collect(),
            levels: vec![],
        })
    }

    fn tell(conn: &Conn, msgs: &[DaemonMsg]) {
        msgs.iter().for_each(|msg| write_frame(conn, msg).unwrap());
    }

    /// Runs `kill-server` with `typed`. What came of it, and what was printed.
    fn kill(daemon: &Scripted, yes: bool, typed: &str) -> (Result<bool>, String) {
        kill_with(daemon, yes, &mut typed.as_bytes())
    }

    fn kill_with(daemon: &Scripted, yes: bool, input: &mut dyn BufRead) -> (Result<bool>, String) {
        let mut out = Vec::new();
        let done = kill_server(&daemon.place, yes, input, &mut out);
        (done, String::from_utf8(out).unwrap())
    }

    #[test]
    fn a_daemon_that_does_not_answer_is_given_up() {
        let (let_go, held) = std::sync::mpsc::channel::<()>();
        let daemon = scripted(move |conn| {
            let _ = held.recv();
            drop(conn);
        });
        let refused = Link::open(&daemon.place, Duration::from_millis(100)).err().unwrap();
        let dir = daemon.place.socket().parent().unwrap().display();
        assert_eq!(
            refused.to_string(),
            format!("the daemon does not answer (looked in {dir})")
        );
        drop(let_go);
        daemon.done.recv_timeout(SOON).unwrap();
        assert_eq!(ANSWER, Duration::from_secs(5));
    }

    #[test]
    fn a_daemon_that_closes_the_connection_is_an_error() {
        for welcomes in [false, true] {
            let daemon = scripted(move |conn| {
                if welcomes {
                    read_frame(&conn, FRAME_MAX).unwrap();
                    write_frame(&conn, &welcome(1)).unwrap();
                }
            });
            let mut out = Vec::new();
            let refused = ls(&daemon.place, &mut out).unwrap_err().to_string();
            assert!(refused.contains("closed the connection (looked in "), "{refused}");
            assert!(out.is_empty());
        }
    }

    #[test]
    fn a_refusal_is_told_without_what_a_terminal_would_do() {
        let daemon = scripted(|conn| {
            let reason = "end it with `stalldeck kill-server`\u{1b}[31m".into();
            write_frame(&conn, &HandshakeAnswer::Refused { reason }).unwrap();
        });
        let refused = ls(&daemon.place, &mut Vec::new()).unwrap_err().to_string();
        assert!(refused.starts_with("end it with `stalldeck kill-server`"), "{refused}");
        assert!(!refused.contains('\u{1b}'), "{refused:?}");
    }

    #[test]
    fn a_daemon_that_is_leaving_is_none() {
        for lists in [true, false] {
            let daemon = scripted(|conn| {
                write_frame(&conn, &HandshakeAnswer::Leaving).unwrap();
                // It is not gone at once.
                thread::sleep(Duration::from_millis(150));
            });
            let none = no_daemon(daemon.place.socket());
            if lists {
                let refused = ls(&daemon.place, &mut Vec::new()).unwrap_err();
                assert_eq!(refused.to_string(), none);
            } else {
                let (done, out) = kill(&daemon, false, "");
                assert!(done.unwrap());
                assert_eq!(out, format!("{none}\n"));
                let held = runtime::lock(&daemon.place.pid_file(), Duration::ZERO).unwrap();
                assert!(held.is_some(), "it is gone by then");
            }
            daemon.done.recv_timeout(SOON).unwrap();
        }
    }

    #[test]
    fn a_daemon_whose_socket_is_gone_is_not_none() {
        let at = endpoint();
        let place = Place::find(&|_| None, Some(at.path())).unwrap();
        let _alive = runtime::lock(&place.pid_file(), Duration::ZERO).unwrap().unwrap();
        let dir = at.path().parent().unwrap().display();
        let mut out = Vec::new();
        let refused = kill_server(&place, true, &mut &b""[..], &mut out).unwrap_err();
        assert_eq!(
            refused.to_string(),
            format!("a daemon is running but its socket is gone ({dir})")
        );
        assert!(out.is_empty());
    }

    #[test]
    fn a_directory_others_can_write_to_is_refused() {
        let at = endpoint();
        let dir = at.path().parent().unwrap();
        set_mode(dir, 0o777).unwrap();
        if mode_of(dir).is_none() {
            return;
        }
        let place = Place::find(&|_| None, Some(at.path())).unwrap();
        let refused = ls(&place, &mut Vec::new()).unwrap_err().to_string();
        assert!(refused.starts_with(&format!("refusing {}", dir.display())), "{refused}");
    }

    #[test]
    fn kill_server_prints_the_last_costs() {
        let daemon = scripted_at_the_door(|door| {
            let asked = door.welcome(1);
            tell(&asked, &first(1.0));
            let conn = door.welcome(1);
            is_told_to_end(&conn);
            let model = Some("opus\u{1b}[2J\n");
            tell(&conn, &[costs(&[("site\u{1b}", model, 1.5), ("lib", None, 2.25)])]);
            door.remove();
            drop(conn);
            thread::sleep(Duration::from_millis(150));
        });
        let (done, out) = kill(&daemon, false, "Yes\n");
        assert!(done.unwrap());
        let held = runtime::lock(&daemon.place.pid_file(), Duration::ZERO).unwrap();
        assert!(held.is_some(), "it is gone by then");
        assert_eq!(
            out,
            "1 program is still running. End it? [y/N] stalldeck · cost by session (API-equivalent)\n  \
             claude  lib         —        1.0M tok  $2.25\n  \
             claude  site        opus[2J  1.0M tok  $1.50\n  \
             total   2 sessions           2.0M tok  $3.75\n\
             daemon stopped\n"
        );
        daemon.done.recv_timeout(SOON).unwrap();
    }

    #[test]
    fn a_daemon_is_gone_when_its_lock_is_free_or_somebody_else_listens() {
        let at = endpoint();
        let place = Place::find(&|_| None, Some(at.path())).unwrap();
        let held = runtime::lock(&place.pid_file(), Duration::ZERO).unwrap().unwrap();
        let door = Door::open(at.path());
        let socket = platform::socket_id(at.path());
        let gone = |socket| wait_until_gone(&place, socket, Duration::from_millis(80));
        assert!(gone(socket).is_err(), "its own socket is still there");
        door.remove();
        assert!(gone(socket).is_err(), "it has its lock");
        let _next = Door::open(at.path());
        if socket.is_some() {
            assert_eq!(gone(socket).unwrap(), Now::AnotherDaemon);
            assert_eq!(gone(None).unwrap(), Now::AnotherDaemon);
        }
        drop(held);
        assert_eq!(gone(socket).unwrap(), Now::Nobody);
    }

    #[test]
    fn a_daemon_that_has_been_replaced_is_gone() {
        let (let_go, held) = channel::<()>();
        let daemon = scripted_at_the_door(move |door| {
            let conn = door.welcome(1);
            tell(&conn, &first(1.0));
            is_told_to_end(&conn);
            let _next = door.replaced();
            drop(conn);
            let _ = held.recv();
        });
        let from = Instant::now();
        let (done, out) = kill(&daemon, true, "");
        assert!(done.unwrap(), "{out}");
        assert!(from.elapsed() < END / 2, "{:?}", from.elapsed());
        assert!(out.contains("$1.00\n") && out.ends_with("daemon stopped\n"), "{out}");
        drop(let_go);
        daemon.done.recv_timeout(SOON).unwrap();
    }

    #[test]
    fn who_is_told_that_a_daemon_leaves_gets_to_the_next_one() {
        let daemon = scripted_at_the_door(|door| {
            let late = door.next();
            write_frame(&late, &HandshakeAnswer::Leaving).unwrap();
            let next = door.replaced();
            // `ls` leaves once it has the panes: whatever came after them could find nobody there.
            tell(&next.welcome(2), &[DaemonMsg::Panes(vec![pane(1)])]);
        });
        let from = Instant::now();
        let mut out = Vec::new();
        ls(&daemon.place, &mut out).unwrap();
        assert!(from.elapsed() < END / 2, "{:?}", from.elapsed());
        assert!(out.starts_with(b"1  shell  site  /work/site"), "{out:?}");
        daemon.done.recv_timeout(SOON).unwrap();
    }

    /// Runs `kill-server` against a daemon, process 1, that welcomes it and then does what `meanwhile` says
    /// as the user is asked. They say yes when it lets go of the last thing it is given.
    fn kill_after(meanwhile: impl FnOnce(Door, Conn, Sender<()>) + Send + 'static) -> (Result<bool>, String) {
        let ((ask, asked), (answer, answered)) = (channel(), channel::<()>());
        let daemon = scripted_at_the_door(move |door| {
            let conn = door.welcome(1);
            tell(&conn, &first(1.0));
            asked.recv_timeout(SOON).unwrap();
            meanwhile(door, conn, answer);
        });
        let think = move || {
            ask.send(()).unwrap();
            let _ = answered.recv_timeout(SOON);
        };
        let from = Instant::now();
        let ran = kill_with(&daemon, false, &mut BufReader::new(Typed(Some(think), b"y\n")));
        assert!(from.elapsed() < END / 2, "{:?}: {ran:?}", from.elapsed());
        daemon.done.recv_timeout(SOON).unwrap();
        ran
    }

    #[test]
    fn a_daemon_that_dropped_the_client_while_the_user_was_asked_is_ended() {
        let (done, out) = kill_after(|door, conn, answer| {
            drop((conn, answer));
            is_told_to_end(&door.welcome(1));
            door.remove();
        });
        assert!(done.unwrap());
        assert!(out.contains("$1.00\n") && out.ends_with("daemon stopped\n"), "{out}");
    }

    /// The daemon may have lost its last pane meanwhile, and would end without a client.
    #[test]
    fn who_was_asked_stays_until_the_answer_has_a_connection() {
        let (done, _) = kill_after(|door, conn, answer| {
            drop(answer);
            let next = door.next();
            let old = conn.clone();
            let left = in_thread(move || read_frame(&old, FRAME_MAX).is_err());
            assert!(left.recv_timeout(Duration::from_millis(100)).is_err(), "it has left");
            write_frame(&next, &welcome(1)).unwrap();
            assert_eq!(left.recv_timeout(SOON), Ok(true));
            is_told_to_end(&next);
            door.remove();
        });
        assert!(done.unwrap());
    }

    #[test]
    fn a_daemon_the_user_was_not_asked_about_is_not_ended() {
        let (done, out) = kill_after(|door, conn, answer| {
            let next = door.replaced();
            drop((conn, answer));
            let other = next.welcome(2);
            assert!(read_frame(&other, FRAME_MAX).is_err(), "it is told nothing");
        });
        assert!(!done.unwrap());
        assert!(out.ends_with("another one runs now, so nothing was ended\n"), "{out}");
    }

    #[test]
    fn a_daemon_that_ended_while_the_user_was_asked_is_stopped() {
        let (done, out) = kill_after(|door, conn, answer| {
            door.remove();
            drop((conn, answer));
        });
        assert!(done.unwrap());
        assert!(out.contains("$1.00\n") && out.ends_with("daemon stopped\n"), "{out}");
    }

    #[test]
    fn only_a_yes_is_one() {
        let ask = |typed: &[u8]| {
            let mut out = Vec::new();
            let yes = confirm(2, &mut &*typed, &mut out).unwrap();
            (yes, String::from_utf8(out).unwrap())
        };
        let asked = "2 programs are still running. End them? [y/N] ";
        for yes in ["y\n", "Y\n", " yes \r\n", "YES\n"] {
            assert_eq!(ask(yes.as_bytes()), (true, asked.into()), "{yes:?}");
        }
        let long = "y".repeat(5000);
        for no in ["\n", "n\n", "no\n", "yy\n", "yes please\n", "\ny\n"] {
            assert_eq!(ask(no.as_bytes()), (false, asked.into()), "{no:?}");
        }
        // What does not end its line has the next text begin on one of its own.
        for no in [&b""[..], b"\xff\n", long.as_bytes()] {
            let (yes, out) = ask(no);
            assert!(!yes && out == format!("{asked}\n"), "{out:?}");
        }
    }

    #[test]
    fn the_list_has_a_line_for_each_pane() {
        assert_eq!(list(&[]), "no panes are open\n");
        let named = PaneMeta {
            kind: WireKind::Claude,
            name: Some("api\u{1b}[2J\nx".into()),
            exited: true,
            exit_code: Some(3),
            ..pane(7)
        };
        let gone = PaneMeta {
            cwd: "/work/si\u{1b}te\n".into(),
            pid: None,
            exited: true,
            history: 0,
            cols: 100,
            ..pane(9)
        };
        let out = list(&[pane(4), named, gone]);
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "{out}");
        assert_eq!(
            lines[0],
            "1  shell   site     /work/site  running     pid 4242  80x24   history 120"
        );
        assert!(lines[1].starts_with("2  claude  api"), "{out}");
        assert!(
            lines[1].ends_with("/work/site  exited (3)  pid 4242  80x24   history 120"),
            "{out}"
        );
        assert!(
            lines[2].ends_with("/work/site  exited      pid ?     100x24  history 0"),
            "{out}"
        );
        assert!(!out.contains(['\u{1b}', '\t']) && !out.contains("title"), "{out:?}");
    }
}
