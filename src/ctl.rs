//! `stalldeck ls` and `stalldeck kill-server`: clients without a deck, which ask the daemon something
//! and leave. Neither starts a daemon.

use crate::client::{Effect, End, Incoming, Link, Opened, Remote, no_answer};
use crate::hub::plain;
use crate::model::{Status, project_name, table};
use crate::platform::{self, SocketId};
use crate::proto::{DaemonMsg, Depth, PaneMeta, Request, TermCaps};
use crate::pty::Kind;
use crate::runtime::{self, LEAVING, Place, RETRY, looked_in, no_daemon};
use anyhow::{Context, Result, anyhow, bail, ensure};
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// How long a daemon is given to answer.
pub const ANSWER: Duration = Duration::from_secs(5);
/// How long it is given to end: it waits for its clients, its threads and its programs, each with a
/// limit, and all of them together take less.
pub const END: Duration = Duration::from_secs(10);
/// The longest answer to a question that is read, in bytes.
const TYPED_MAX: u64 = 1024;

/// A terminal that shows no pane, so that its colours do not matter. A deck sends these two as well: see
/// [`TermCaps`].
pub const TERM: TermCaps = TermCaps {
    depth: Depth::Mono,
    ink: (255, 255, 255),
    background: (0, 0, 0),
};

/// Attaches to the daemon at `place`, which has `answer` to say yes. `None` when there is none, also
/// when there was one that is leaving: it is gone then, and nobody has taken its place.
fn open(place: &Place, answer: Duration) -> Result<Option<Link>> {
    if !place.is_there()? {
        return Ok(None);
    }
    let until = Instant::now() + END;
    while let Some(conn) = place.find_daemon(LEAVING)? {
        match Link::open(conn, place.socket(), TERM, answer, Arc::default())? {
            Opened::Attached(link) => return Ok(Some(link)),
            Opened::Leaving(socket) => {
                let limit = until.saturating_duration_since(Instant::now());
                if wait_until_gone(place, socket, limit)? == Now::Nobody {
                    break;
                }
            }
        }
    }
    Ok(None)
}

/// What comes next, which has to come before `until`: one deadline for a whole answer, not one for
/// each message of it.
fn next(link: &mut Link, place: &Place, until: Instant) -> Result<Incoming> {
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(no_answer(place.socket(), Some(link.pid)));
    }
    link.recv(left).ok_or_else(|| no_answer(place.socket(), Some(link.pid)))
}

/// The error for a connection that ended too early.
fn ended(place: &Place, end: &End) -> anyhow::Error {
    anyhow!("{end} ({})", looked_in(place.socket()))
}

/// Prints the panes of the daemon at `place`. That there is no daemon is an error.
pub fn ls(place: &Place, out: &mut dyn Write) -> Result<()> {
    let Some(mut link) = open(place, ANSWER)? else {
        bail!(no_daemon(place.socket()));
    };
    let until = Instant::now() + ANSWER;
    let (mut remote, mut panes) = (Remote::new(), Vec::new());
    loop {
        match next(&mut link, place, until)? {
            // The first messages end with the limits, after what each agent is doing.
            Incoming::Msg(DaemonMsg::Limits(_)) => break,
            Incoming::Msg(DaemonMsg::Panes(listed)) => panes = listed,
            Incoming::End(end) => return Err(ended(place, &end)),
            incoming => {
                remote.take(incoming);
            }
        }
    }
    link.detach(ANSWER);
    // Whoever reads the list may have had enough of it (`stalldeck ls | head -1`).
    let _ = out.write_all(list(&panes, &remote).as_bytes());
    Ok(())
}

/// One aligned line per pane: its number, kind, name or project, folder, what it is doing, process,
/// size in columns and rows, and rows of history.
fn list(panes: &[PaneMeta], remote: &Remote) -> String {
    if panes.is_empty() {
        return "no panes are open\n".into();
    }
    let row = |(i, pane): (usize, &PaneMeta)| {
        let project = || project_name(Path::new(&pane.cwd));
        let report = remote.report(pane.id);
        let failed = report.is_some_and(|r| r.failed);
        let state = match (pane.exited, pane.exit_code) {
            _ if report.is_some_and(|r| r.finished) => if failed { "failed" } else { "done" }.into(),
            (false, _) => match remote.status(pane.id, pane.busy) {
                Some(Status::Idle) if failed => "failed".into(),
                status => status.map_or("running", Status::label).into(),
            },
            (true, Some(code)) => format!("exited ({code})"),
            (true, None) => "exited".into(),
        };
        [
            (i + 1).to_string(),
            match remote.command(pane.id) {
                Some(command) => command.label(),
                None => Kind::from(pane.kind).label().into(),
            },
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
    let Some(mut link) = open(place, ANSWER)? else {
        let _ = writeln!(out, "{}", no_daemon(place.socket()));
        return Ok(true);
    };
    let mut remote = Remote::new();
    let until = Instant::now() + ANSWER;
    loop {
        match next(&mut link, place, until)? {
            // The first messages end with the limits.
            Incoming::Msg(DaemonMsg::Limits(_)) => break,
            Incoming::End(end) => return Err(ended(place, &end)),
            incoming => {
                remote.take(incoming);
            }
        }
    }
    let running = remote.panes.iter().filter(|p| !p.state.exited).count();
    if running > 0 && !yes {
        if !confirm(running, input, out)? {
            writeln!(out, "nothing was ended")?;
            return Ok(false);
        }
        // Only a little was read while the user was asked. The daemon may have dropped this client for that,
        // have ended, or be another one by now. The old connection is let go of only after this: a
        // daemon whose panes were closed meanwhile stays as long as it has a client.
        match open(place, ANSWER)? {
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
                let _ = write_summary(out, &remote.summary());
                let _ = writeln!(out, "daemon stopped");
                return Ok(true);
            }
        }
    }
    end(place, link, remote, END, out)?;
    Ok(true)
}

/// Has the daemon end, waits until it is gone, for which it has `limit`, and prints what its sessions cost.
/// `remote` is what is known of it so far.
fn end(place: &Place, mut link: Link, mut remote: Remote, limit: Duration, out: &mut dyn Write) -> Result<()> {
    let (_, kill) = remote.request(Request::KillServer);
    // `finish` says what came of it.
    let _ = link.send(kill);
    let until = Instant::now() + END;
    let over = loop {
        match remote.take(next(&mut link, place, until)?) {
            Some(Effect::Reply { result: Err(e), .. }) => bail!("the daemon goes on: {e}"),
            Some(Effect::End(end)) => break end,
            _ => {}
        }
    };
    let told = link.finish(END);
    // Before the wait: whatever comes of it, nothing else will print them.
    let _ = write_summary(out, &remote.summary());
    // Something unreadable is no goodbye: a daemon that stays could have sent anything.
    if matches!(over, End::Broken) {
        return Err(ended(place, &End::Broken));
    }
    if let Err(e) = wait_until_gone(place, link.socket, limit) {
        told.context("the daemon could not be told to end")?;
        return Err(e.context(ended(place, &over).to_string()));
    }
    let _ = writeln!(out, "daemon stopped");
    Ok(())
}

/// Who is where a daemon was that is gone.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Now {
    Nobody,
    AnotherDaemon,
}

/// Waits until the daemon is gone that had `socket`. A daemon that ends has said so before that, and has
/// its lock to the last. Another one may be there to take it first, and shows by a socket of its own: it
/// makes that with the lock held. This is seen without connecting, which can still get to the one that
/// ends, or would make this command the first client of the other, which ends when that leaves.
pub(crate) fn wait_until_gone(place: &Place, socket: Option<SocketId>, limit: Duration) -> Result<Now> {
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
    use crate::model::{Agent, Session};
    use crate::platform::testing::{Endpoint, endpoint, in_thread, mode_of, set_mode};
    use crate::proto::{
        ClientMsg, FRAME_MAX, HandshakeAnswer, LedgerView, LimitsView, PROTO_MAJOR, PROTO_MINOR, PaneId,
        PaneReportView, SessionView, StatsView, StatusView, WireKind, decode, read_frame, write_frame,
    };
    use crate::transport::{Conn, Listener};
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
            busy: None,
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
        let refused = open(&daemon.place, Duration::from_millis(100))
            .err()
            .unwrap()
            .to_string();
        assert!(refused.contains("does not answer"), "{refused}");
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
        let gone = format!("a daemon is running but its socket is gone ({dir}), so nothing can reach it");
        assert!(refused.to_string().starts_with(&gone), "{refused}");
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
    fn a_daemon_that_refuses_to_end_says_why() {
        let daemon = scripted_at_the_door(|door| {
            let conn = door.welcome(1);
            tell(&conn, &first(1.0));
            let ClientMsg::Req { id, .. } = decode(&read_frame(&conn, FRAME_MAX).unwrap()).unwrap() else {
                panic!("it is asked nothing");
            };
            let result = Err("not now".into());
            tell(&conn, &[DaemonMsg::Reply { id, result }]);
            // It is still there, and the client does not wait for it.
            assert!(read_frame(&conn, FRAME_MAX).is_err());
        });
        let (done, out) = kill(&daemon, true, "");
        assert_eq!(done.unwrap_err().to_string(), "the daemon goes on: not now");
        assert_eq!(out, "");
        daemon.done.recv_timeout(SOON).unwrap();
    }

    #[test]
    fn a_daemon_that_could_not_be_told_to_end_is_an_error_that_says_so() {
        let (let_go, held) = channel::<()>();
        let (left, gone) = channel();
        let daemon = scripted(move |conn| {
            read_frame(&conn, FRAME_MAX).unwrap();
            write_frame(&conn, &welcome(1)).unwrap();
            tell(&conn, &[costs(&[("site", None, 1.0)])]);
            drop(conn);
            left.send(()).unwrap();
            // It goes on without this client.
            let _ = held.recv();
        });
        let link = open(&daemon.place, SOON).unwrap().unwrap();
        gone.recv_timeout(SOON).unwrap();
        let mut out = Vec::new();
        let limit = Duration::from_millis(100);
        let refused = end(&daemon.place, link, Remote::new(), limit, &mut out).unwrap_err();
        assert_eq!(refused.to_string(), "the daemon could not be told to end");
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.ends_with("$1.00\n"),
            "the costs come all the same, and no more: {out}"
        );
        drop(let_go);
        daemon.done.recv_timeout(SOON).unwrap();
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

    /// Its socket can still be there for a moment, and whoever connected again would be sent away again.
    #[test]
    fn who_is_told_that_a_daemon_leaves_does_not_come_back_to_it() {
        let daemon = scripted_at_the_door(|door| {
            let conn = door.next();
            write_frame(&conn, &HandshakeAnswer::Leaving).unwrap();
            thread::sleep(Duration::from_millis(150));
            door.remove();
        });
        let refused = ls(&daemon.place, &mut Vec::new()).unwrap_err();
        assert_eq!(refused.to_string(), no_daemon(daemon.place.socket()));
        daemon.done.recv_timeout(SOON).unwrap();
    }

    #[test]
    fn who_is_told_that_a_daemon_leaves_gets_to_the_next_one() {
        let daemon = scripted_at_the_door(|door| {
            let late = door.next();
            write_frame(&late, &HandshakeAnswer::Leaving).unwrap();
            let next = door.replaced();
            // `ls` leaves once it has the limits: whatever came after them could find nobody there.
            tell(&next.welcome(2), &first(1.0));
        });
        let from = Instant::now();
        let mut out = Vec::new();
        ls(&daemon.place, &mut out).unwrap();
        assert!(from.elapsed() < END / 2, "{:?}", from.elapsed());
        assert!(out.starts_with(b"1  shell  site  /work/site"), "{out:?}");
        daemon.done.recv_timeout(SOON).unwrap();
    }

    #[test]
    fn ls_says_what_each_agent_is_doing() {
        let daemon = scripted(|conn| {
            read_frame(&conn, FRAME_MAX).unwrap();
            write_frame(&conn, &welcome(1)).unwrap();
            let claude = |id, busy| PaneMeta {
                kind: WireKind::Claude,
                busy,
                ..pane(id)
            };
            let at = Utc.with_ymd_and_hms(2026, 12, 11, 10, 0, 0).unwrap();
            let session = |id: &str, status| {
                let session = Session::new(Agent::Claude, id, Path::new("/work/site"), at, status);
                SessionView::from(&session)
            };
            let needs_you = Status::NeedsYou {
                what: "Bash: ls".into(),
                since: at,
            };
            let panes = DaemonMsg::Panes(vec![claude(1, None), claude(2, Some(true)), claude(3, None)]);
            let stats = DaemonMsg::Stats(StatsView {
                at,
                sessions: vec![session("a", needs_you), session("b", Status::Idle)],
                links: vec![(1, 0), (2, 1)],
                ledger: vec![],
                levels: vec![],
            });
            let limits = DaemonMsg::Limits(LimitsView { agents: vec![] });
            tell(&conn, &[panes, stats, limits]);
        });
        let mut out = Vec::new();
        ls(&daemon.place, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        let states: Vec<_> = out.lines().collect();
        assert!(states[0].contains("  needs you  "), "{out}");
        // Its files say idle, and it prints.
        assert!(states[1].contains("  working  "), "{out}");
        assert!(states[2].contains("  running  "), "nothing is known of it: {out}");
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
    fn the_list_says_what_a_program_says_of_itself() {
        let report = |pane, status, failed| PaneReportView {
            pane,
            status: Some(status),
            failed,
            finished: false,
        };
        let mut remote = Remote::new();
        let asks = StatusView::NeedsYou {
            what: "input".into(),
            since: Utc::now(),
        };
        remote.apply(DaemonMsg::Reports(vec![
            report(4, asks, false),
            report(9, StatusView::Idle, true),
        ]));
        let out = list(&[pane(4), pane(9)], &remote);
        let lines: Vec<&str> = out.lines().collect();
        assert!(lines[0].contains("needs you"), "{out}");
        assert!(lines[1].contains("failed"), "{out}");
        remote.apply(DaemonMsg::Reports(vec![PaneReportView {
            pane: 4,
            status: None,
            failed: false,
            finished: true,
        }]));
        assert!(list(&[pane(4)], &remote).contains("done"));
        let gone = PaneMeta {
            exited: true,
            exit_code: Some(0),
            pid: None,
            ..pane(4)
        };
        let out = list(&[gone], &remote);
        assert!(out.contains("done") && !out.contains("exited"), "{out}");
    }

    #[test]
    fn the_list_has_a_line_for_each_pane() {
        assert_eq!(list(&[], &Remote::new()), "no panes are open\n");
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
        let out = list(&[pane(4), named, gone], &Remote::new());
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

    #[test]
    fn an_answer_is_given_one_deadline_and_not_one_for_each_message() {
        let daemon = scripted(|conn| {
            read_frame(&conn, FRAME_MAX).unwrap();
            write_frame(&conn, &welcome(1)).unwrap();
            // It keeps talking, and never says what was asked.
            for _ in 0..40 {
                if write_frame(&conn, &DaemonMsg::Bell).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(5));
            }
        });
        let mut link = open(&daemon.place, SOON).unwrap().unwrap();
        let until = Instant::now() + Duration::from_millis(100);
        let from = Instant::now();
        let mut heard = 0;
        let refused = loop {
            match next(&mut link, &daemon.place, until) {
                Ok(_) => heard += 1,
                Err(e) => break e,
            }
        };
        assert!(heard > 0, "the bells were received");
        assert!(from.elapsed() < Duration::from_secs(1), "{:?}", from.elapsed());
        // The process it named itself in its welcome.
        let rid = format!("end process {} to be rid of it", link.pid);
        assert!(refused.to_string().contains(&rid), "{refused}");
        drop(link);
        daemon.done.recv_timeout(SOON).unwrap();
    }

    #[test]
    fn a_daemon_that_answers_with_nonsense_is_not_taken_for_gone() {
        let daemon = scripted_at_the_door(|door| {
            let conn = door.welcome(1);
            tell(&conn, &first(1.0));
            is_told_to_end(&conn);
            let mut raw = &conn;
            let nonsense = [0xffu8];
            let _ = raw.write_all(&(nonsense.len() as u32).to_be_bytes());
            let _ = raw.write_all(&nonsense);
            // It goes on for a while, as a daemon that keeps running would.
            thread::sleep(Duration::from_millis(300));
        });
        let from = Instant::now();
        let (done, out) = kill(&daemon, true, "");
        let refused = done.unwrap_err().to_string();
        assert!(
            refused.starts_with("the daemon sent something that this stalldeck cannot read (looked in "),
            "{refused}"
        );
        assert!(from.elapsed() < END / 2, "{:?}", from.elapsed());
        assert!(out.contains("$1.00\n"), "the costs still come: {out}");
        daemon.done.recv_timeout(SOON).unwrap();
    }
}
