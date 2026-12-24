//! The mirror, fed by hand, and the link, against a daemon in this process or a stand-in for one that
//! does what a test needs.

use super::link::AHEAD;
use super::*;
use crate::daemon::{Config, Daemon, Deadlines, Report};
use crate::frame::{Attrs, Frame, Rgbish, Row, Run};
use crate::hub::testing::{context_update, needs_you_update, stats, wait_until};
use crate::hub::{Hub, LOG_CAP, LogLevel, View};
use crate::limits::LimitAgent;
use crate::model::{Agent, Status};
use crate::platform::testing::{self, Endpoint, endpoint, in_thread};
use crate::platform::{self, SocketId};
use crate::proto::{
    ClientMsg, DaemonOpts, Depth, FRAME_MAX, FrameMsg, HandshakeAnswer, Hello, LogEntryView, PRE_WELCOME_MAX,
    PROTO_MAJOR, PROTO_MINOR, PaneMeta, PaneReportView, ReplyBody, Request, SessionView, StatsView, StatusView,
    TermCaps, UiState, WireKind, WireLevel, WireWindow, check_hello, decode, read_frame, write_frame,
};
use crate::pty::Kind;
use crate::stats::Update;
use crate::transport::{Conn, Listener};
use crate::wake::Wake;
use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

/// How long something that must happen may take on a loaded machine.
const SOON: Duration = Duration::from_secs(15);

fn at(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 22, 9, minute, 0).unwrap()
}

// The mirror.

fn meta(id: PaneId) -> PaneMeta {
    PaneMeta {
        id,
        kind: WireKind::Claude,
        cwd: format!("/work/{id}"),
        name: None,
        title: String::new(),
        pid: Some(4242),
        exited: false,
        exit_code: None,
        rows: 3,
        cols: 4,
        history: 0,
        last_session: None,
        spawned_at: at(0),
        workspace: None,
        busy: None,
    }
}

/// A row of one run, as wide as `text` has characters.
fn row(text: &str) -> Row {
    Row {
        runs: vec![Run {
            text: text.into(),
            fg: Rgbish::Default,
            bg: Rgbish::Default,
            attrs: Attrs::default(),
            width: u16::try_from(text.chars().count()).unwrap(),
            wide: false,
        }],
    }
}

/// A frame of pane 7, of three rows and four columns, with `lines` of it.
fn part(seq: u64, lines: &[(u16, &str)]) -> FrameMsg {
    FrameMsg {
        pane: 7,
        seq,
        rows: 3,
        cols: 4,
        others_size: false,
        full: false,
        lines: lines.iter().map(|&(y, text)| (y, row(text))).collect(),
        cursor: None,
        history: 0,
        offset: 0,
    }
}

fn full(seq: u64, texts: [&str; 3]) -> FrameMsg {
    let lines: Vec<(u16, &str)> = (0..).zip(texts).collect();
    FrameMsg {
        full: true,
        ..part(seq, &lines)
    }
}

/// A mirror that has a picture of pane 7 out of a frame with the number 1.
fn mirror() -> Remote {
    let mut remote = Remote::new();
    assert_eq!(remote.apply(DaemonMsg::Panes(vec![meta(7)])), None);
    assert_eq!(remote.apply(DaemonMsg::Frame(full(1, ["aaaa", "bbbb", "cccc"]))), None);
    remote
}

impl Remote {
    fn frame(&mut self, msg: FrameMsg) -> Option<Effect> {
        self.apply(DaemonMsg::Frame(msg))
    }

    fn picture(&self, pane: PaneId) -> &Picture {
        self.pane(pane).unwrap().picture.as_ref().unwrap()
    }

    fn rows(&self, pane: PaneId) -> Vec<String> {
        rows(&self.picture(pane).frame)
    }
}

/// The text of each row, without what is blank at its end.
fn rows(frame: &Frame) -> Vec<String> {
    let text = |row: &Row| row.runs.iter().map(|r| r.text.as_str()).collect::<String>();
    frame.lines.iter().map(|r| text(r).trim_end().to_string()).collect()
}

const RESYNC: Option<Effect> = Some(Effect::Resync(7));

#[test]
fn a_full_frame_replaces_the_picture() {
    let mut remote = mirror();
    // Whatever its number and its size.
    let msg = FrameMsg {
        rows: 2,
        cols: 5,
        others_size: true,
        cursor: Some((1, 4)),
        history: 40,
        offset: 30,
        lines: vec![(1, row("world")), (0, row("hello"))],
        ..full(90, [""; 3])
    };
    assert_eq!(remote.frame(msg), None);
    let picture = remote.picture(7);
    let frame = Frame {
        rows: 2,
        cols: 5,
        lines: vec![row("hello"), row("world")],
        cursor: Some((1, 4)),
    };
    assert_eq!(picture.frame, frame);
    assert_eq!((picture.offset, picture.others_size), (30, true));
    assert_eq!(remote.pane(7).unwrap().state.history, 40);
    assert_eq!(remote.frame(full(3, ["dddd"; 3])), None, "also one that goes back");
    assert_eq!(remote.rows(7), ["dddd"; 3]);
    assert!(!remote.picture(7).others_size);
}

#[test]
fn a_partial_frame_changes_only_its_rows() {
    let mut remote = mirror();
    assert_eq!(remote.frame(part(2, &[(1, "BBBB")])), None);
    assert_eq!(remote.rows(7), ["aaaa", "BBBB", "cccc"]);
    // One without rows still says where the view is.
    let moved = FrameMsg {
        others_size: true,
        cursor: Some((2, 3)),
        history: 9,
        offset: 5,
        ..part(3, &[])
    };
    assert_eq!(remote.frame(moved), None);
    assert_eq!(remote.rows(7), ["aaaa", "BBBB", "cccc"]);
    let picture = remote.picture(7);
    assert_eq!(
        (picture.frame.cursor, picture.offset, picture.others_size),
        (Some((2, 3)), 5, true)
    );
    assert_eq!(remote.pane(7).unwrap().state.history, 9);
    assert_eq!(remote.frame(part(4, &[(0, "AAAA"), (2, "CCCC")])), None);
    assert_eq!(remote.rows(7), ["AAAA", "BBBB", "CCCC"]);
}

#[test]
fn a_partial_frame_for_another_size_asks_for_a_resync() {
    let sizes = [(4, 4, "BBBB"), (2, 4, "BBBB"), (3, 5, "BBBBB"), (3, 3, "BBB")];
    for (rows, cols, text) in sizes {
        let mut remote = mirror();
        let msg = FrameMsg {
            rows,
            cols,
            ..part(2, &[(1, text)])
        };
        assert_eq!(remote.frame(msg), RESYNC, "{rows}x{cols}");
        assert_eq!(remote.rows(7), ["aaaa", "bbbb", "cccc"]);
    }
    let mut remote = Remote::new();
    remote.apply(DaemonMsg::Panes(vec![meta(7)]));
    assert_eq!(remote.frame(part(1, &[(1, "BBBB")])), RESYNC, "a part of nothing");
    assert!(remote.pane(7).unwrap().picture.is_none());
}

#[test]
fn a_row_outside_the_screen_is_ignored_and_asks_for_a_resync() {
    let outside = [
        part(2, &[(0, "AAAA"), (3, "DDDD")]),
        part(2, &[(u16::MAX, "DDDD")]),
        part(2, &[(0, "AAAA"), (1, "too wide")]),
        part(2, &[(1, "BBB")]),
        FrameMsg {
            lines: (0..4).map(|y| (y, row("AAAA"))).collect(),
            ..full(2, [""; 3])
        },
        full(2, ["AAAA", "BBBB", "CC"]),
        // A row that is missing, and one that is there twice in its place.
        FrameMsg {
            full: true,
            ..part(2, &[(0, "AAAA"), (2, "CCCC")])
        },
        FrameMsg {
            full: true,
            ..part(2, &[(0, "AAAA"), (0, "AAAA"), (2, "CCCC")])
        },
    ];
    for msg in outside {
        let mut remote = mirror();
        let what = format!("{msg:?}");
        assert_eq!(remote.frame(msg), RESYNC, "{what}");
        assert_eq!(remote.rows(7), ["aaaa", "bbbb", "cccc"], "{what}");
        assert_eq!(remote.frame(full(3, ["dddd"; 3])), None, "{what}");
        assert_eq!(remote.rows(7), ["dddd"; 3], "{what}");
    }
}

#[test]
fn a_run_that_lies_about_its_width_does_not_get_in() {
    let mut lying = row("abcd");
    lying.runs[0].text = "abcdef".into();
    let msg = FrameMsg {
        lines: vec![(0, lying)],
        ..part(2, &[])
    };
    assert_eq!(mirror().frame(msg), RESYNC);
}

#[test]
fn a_cursor_outside_the_screen_is_not_shown() {
    for (cursor, shown) in [
        ((2, 3), Some((2, 3))),
        ((3, 0), None),
        ((0, 4), None),
        ((u16::MAX, u16::MAX), None),
    ] {
        let mut remote = mirror();
        let msg = FrameMsg {
            cursor: Some(cursor),
            ..part(2, &[])
        };
        assert_eq!(remote.frame(msg), None);
        assert_eq!(remote.picture(7).frame.cursor, shown);
    }
}

#[test]
fn a_seq_that_goes_back_asks_for_a_resync() {
    for seq in [0, 1, 3, u64::MAX] {
        let mut remote = mirror();
        assert_eq!(remote.frame(part(seq, &[(1, "BBBB")])), RESYNC, "{seq} after 1");
        assert_eq!(remote.rows(7), ["aaaa", "bbbb", "cccc"]);
    }
    let mut remote = mirror();
    remote.frame(full(u64::MAX, ["dddd"; 3]));
    assert_eq!(remote.frame(part(0, &[(1, "BBBB")])), RESYNC, "after the last there is");
}

#[test]
fn one_resync_is_asked_at_a_time() {
    let mut remote = mirror();
    remote.apply(DaemonMsg::Panes(vec![meta(7), meta(8)]));
    assert_eq!(remote.frame(part(3, &[])), RESYNC);
    // What was on its way builds on the one that is missing, or is broken itself.
    for msg in [part(4, &[(0, "xxxx")]), part(5, &[(9, "xxxx")])] {
        assert_eq!(remote.frame(msg), None);
    }
    remote.apply(DaemonMsg::Panes(vec![meta(8), meta(7)]));
    assert_eq!(remote.frame(part(6, &[])), None, "a new list is no picture");
    let other = FrameMsg {
        pane: 8,
        ..part(3, &[])
    };
    assert_eq!(remote.frame(other), Some(Effect::Resync(8)), "each pane has its own");
    assert_eq!(remote.frame(full(8, ["dddd"; 3])), None);
    assert_eq!(remote.frame(part(9, &[(0, "eeee")])), None);
    assert_eq!(remote.rows(7), ["eeee", "dddd", "dddd"]);
    assert_eq!(remote.frame(part(11, &[])), RESYNC, "the next time it is asked again");
}

#[test]
fn a_whole_picture_that_is_bad_is_asked_for_again() {
    let mut remote = mirror();
    assert_eq!(remote.frame(part(3, &[])), RESYNC);
    assert_eq!(
        remote.frame(full(4, ["AAAA", "BB", "C"])),
        RESYNC,
        "a broken whole picture may be the answer that was waited for: it is asked again"
    );
    assert_eq!(remote.frame(part(5, &[])), None, "and one ask at a time once more");
    assert_eq!(remote.frame(full(6, ["AAAA", "BBBB", "CCCC"])), None);
    assert_eq!(remote.rows(7), ["AAAA", "BBBB", "CCCC"]);
    // What could not be read at all may have been the whole picture too.
    assert_eq!(remote.take(Incoming::BrokenFrame(7)), RESYNC);
    assert_eq!(
        remote.take(Incoming::BrokenFrame(7)),
        RESYNC,
        "as often as one arrives broken"
    );
    assert_eq!(remote.take(Incoming::BrokenFrame(9)), None, "nobody has that pane");
}

#[test]
fn a_picture_that_was_lost_takes_those_that_build_on_it_with_it() {
    let mut remote = mirror();
    assert_eq!(remote.take(Incoming::BrokenFrame(7)), RESYNC);
    // Its number was not read, so the next one has another than the one after the last.
    assert_eq!(remote.frame(part(3, &[(0, "AAAA")])), None);
    assert_eq!(remote.rows(7), ["aaaa", "bbbb", "cccc"]);
    assert_eq!(remote.frame(full(4, ["dddd"; 3])), None);
    assert_eq!(remote.take(Incoming::BrokenFrame(7)), RESYNC);
    assert_eq!(remote.take(Incoming::BrokenFrame(9)), None, "nobody has that pane");
}

#[test]
fn a_frame_of_an_unknown_pane_is_dropped() {
    let mut remote = mirror();
    for msg in [full(1, ["dddd"; 3]), part(2, &[])] {
        assert_eq!(remote.frame(FrameMsg { pane: 9, ..msg }), None);
    }
    assert!(remote.pane(9).is_none());
    assert_eq!(remote.rows(7), ["aaaa", "bbbb", "cccc"]);
}

#[test]
fn panes_keep_their_picture_when_the_list_changes() {
    let mut remote = mirror();
    let order = |remote: &Remote| remote.panes.iter().map(|p| p.state.id).collect::<Vec<_>>();
    let renamed = PaneMeta {
        name: Some("api".into()),
        history: 12,
        ..meta(7)
    };
    remote.apply(DaemonMsg::Panes(vec![meta(5), renamed, meta(9)]));
    assert_eq!(order(&remote), [5, 7, 9]);
    let state = &remote.pane(7).unwrap().state;
    assert_eq!((state.name.as_deref(), state.history), (Some("api"), 12));
    assert_eq!(remote.rows(7), ["aaaa", "bbbb", "cccc"]);
    assert!(remote.pane(5).unwrap().picture.is_none() && remote.pane(9).unwrap().picture.is_none());
    remote.frame(FrameMsg {
        pane: 9,
        ..full(1, ["9999"; 3])
    });
    remote.apply(DaemonMsg::Panes(vec![meta(9), meta(7)]));
    assert_eq!(order(&remote), [9, 7]);
    assert_eq!(remote.rows(9), ["9999"; 3]);
    assert_eq!(remote.frame(part(2, &[(0, "AAAA")])), None, "the next part still fits");
    assert_eq!(remote.rows(7), ["AAAA", "bbbb", "cccc"]);
    // One that is gone is gone with its picture.
    remote.apply(DaemonMsg::Panes(vec![meta(9)]));
    remote.apply(DaemonMsg::Panes(vec![meta(9), meta(7)]));
    assert!(remote.pane(7).unwrap().picture.is_none());
}

fn alert(n: usize) -> LogEntryView {
    LogEntryView {
        at: at(0),
        pane: Some(7),
        level: WireLevel::Bad,
        title: format!("alert {n}"),
        body: "body".into(),
    }
}

/// What a daemon says of itself, with `log`.
fn attached(log: Vec<LogEntryView>) -> DaemonMsg {
    DaemonMsg::Attached {
        ui: UiState {
            focus: Some(7),
            grid: true,
            sidebar: false,
        },
        log,
        process_data: false,
        layouts_dir: Some("/c/layouts".into()),
    }
}

fn titles(remote: &Remote) -> Vec<&str> {
    remote.log.iter().map(|e| e.title.as_str()).collect()
}

#[test]
fn the_backlog_is_not_unread_and_a_new_alert_is() {
    let mut remote = Remote::new();
    assert!(
        remote.process_data,
        "nothing is said to be missing before the daemon has said so"
    );
    let view = View {
        focus: Some(7),
        grid: true,
        sidebar: false,
    };
    assert_eq!(
        remote.apply(attached(vec![alert(1), alert(2)])),
        Some(Effect::Attached(view))
    );
    assert_eq!(titles(&remote), ["alert 1", "alert 2"]);
    assert!(!remote.process_data);
    assert_eq!(remote.layouts_dir.as_deref(), Some(Path::new("/c/layouts")));
    let Some(Effect::Alert(entry)) = remote.apply(DaemonMsg::Alert(alert(3))) else {
        panic!("no alert");
    };
    assert_eq!((entry.title.as_str(), entry.pane), ("alert 3", Some(7)));
    assert_eq!((entry.level, entry.at.to_utc()), (LogLevel::Bad, at(0)));
    assert_eq!(remote.log.back(), Some(&entry));
    assert_eq!(remote.apply(DaemonMsg::Bell), Some(Effect::Bell));
    assert_eq!(titles(&remote), ["alert 1", "alert 2", "alert 3"]);
}

#[test]
fn the_log_keeps_the_last_hundred() {
    let mut remote = Remote::new();
    remote.apply(attached((0..LOG_CAP + 2).map(alert).collect()));
    assert_eq!((remote.log.len(), titles(&remote)[0]), (LOG_CAP, "alert 2"));
    remote.apply(DaemonMsg::Alert(alert(500)));
    assert_eq!((remote.log.len(), titles(&remote)[0]), (LOG_CAP, "alert 3"));
    assert_eq!(remote.log.back().unwrap().title, "alert 500");
}

/// A session `id` of the last poll, whose agent is in `cwd` and was last active at `minute`.
fn session(id: &str, cwd: &str, status: StatusView, minute: u32) -> SessionView {
    let model = crate::model::Session::new(Agent::Claude, id, Path::new(cwd), at(minute), Status::Idle);
    SessionView {
        status,
        ..(&model).into()
    }
}

fn poll(sessions: Vec<SessionView>, links: &[(PaneId, u32)]) -> DaemonMsg {
    DaemonMsg::Stats(StatsView {
        at: at(30),
        levels: vec![("claude:b".into(), 2)],
        links: links.to_vec(),
        ledger: vec![],
        sessions,
    })
}

#[test]
fn a_session_is_found_through_its_link() {
    let mut remote = Remote::new();
    remote.apply(DaemonMsg::Panes([5, 6, 7, 8, 9].map(meta).to_vec()));
    assert!(remote.session(5).is_none(), "before the first poll");
    let needs = StatusView::NeedsYou {
        what: "Bash".into(),
        since: at(3),
    };
    let limited = StatusView::RateLimited {
        kind: "session".into(),
        reset_at: Some(at(50)),
    };
    let sessions = vec![
        session("a", "/work/a", StatusView::Idle, 1),
        session("b", "/work/b", needs, 2),
        session("c", "/work/c", limited, 3),
    ];
    // Pane 9 is linked to a session that is not there.
    remote.apply(poll(sessions, &[(5, 1), (6, 2), (7, 0), (9, 3)]));
    let found = [5, 6, 7, 8, 9].map(|pane| remote.session(pane).map(|s| s.id.as_str()));
    assert_eq!(found, [Some("b"), Some("c"), Some("a"), None, None]);
    let level = |pane| remote.ctx_level(remote.session(pane).unwrap());
    assert_eq!((level(5), level(6)), (2, 0));
    assert_eq!(remote.needs_you(), 1);
    assert_eq!(remote.waiting(), [(0, 0, Some(at(3))), (1, 1, None)]);
    assert_eq!(crate::app::next_waiting(&remote.waiting(), 0), Some(1));
    remote.apply(DaemonMsg::Panes(vec![meta(7), meta(5)]));
    assert_eq!(remote.waiting(), [(1, 0, Some(at(3)))], "by its place in the new list");
}

#[test]
fn recent_directories_are_listed_once_and_the_latest_first() {
    let mut remote = Remote::new();
    assert!(remote.recent_dirs().is_empty());
    let started = |id, minute| PaneMeta {
        spawned_at: at(minute),
        ..meta(id)
    };
    remote.apply(DaemonMsg::Panes(vec![started(5, 10), started(6, 11), started(7, 12)]));
    let dirs = |remote: &Remote| -> Vec<String> {
        let dirs = remote.recent_dirs();
        dirs.iter().map(|d| d.display().to_string()).collect()
    };
    assert_eq!(dirs(&remote), ["/work/7", "/work/6", "/work/5"]);
    let sessions = vec![
        // The pane counts from this, although it is older than its start.
        session("a", "/work/elsewhere", StatusView::Idle, 1),
        session("b", "/work/5", StatusView::Idle, 20),
        session("c", "/work/gone", StatusView::Idle, 11),
    ];
    remote.apply(poll(sessions, &[(7, 0)]));
    assert_eq!(
        dirs(&remote),
        ["/work/5", "/work/6", "/work/gone", "/work/7", "/work/elsewhere"],
        "at one time the pane comes first"
    );
}

/// The poll in `hub` as the daemon sends it.
fn stats_of(hub: &Hub) -> DaemonMsg {
    let update = hub.update.as_ref().unwrap();
    DaemonMsg::Stats(StatsView {
        at: update.snapshot.at,
        sessions: update.snapshot.sessions.iter().map(Into::into).collect(),
        links: update.links.iter().map(|(&pane, &i)| (pane, i as u32)).collect(),
        ledger: hub.ledger.iter().map(|(key, e)| (key.clone(), e.into())).collect(),
        levels: hub
            .ctx_levels
            .iter()
            .map(|(key, &level)| (key.clone(), level))
            .collect(),
    })
}

#[test]
fn totals_and_ledger_come_from_the_last_stats() {
    let mut hub = hub();
    let Some(pane) = run(&mut hub, "sleep 60") else { return };
    let mut remote = Remote::new();
    assert_eq!((remote.totals(), remote.ledger_rows().len()), ((0.0, 0), 0));
    assert!(remote.summary().is_empty());
    // Two sessions one after the other in one pane. The last one has a price now that it did not have
    // at first, and fills its context.
    let later = |mut update: Update| {
        update.snapshot.at += TimeDelta::minutes(1);
        update
    };
    let mut unpriced = context_update(pane, 1000);
    unpriced.snapshot.sessions[0].cost_usd = None;
    for update in [
        needs_you_update(pane, Utc::now()),
        later(unpriced),
        later(context_update(pane, 180_000)),
    ] {
        hub.absorb(update);
        remote.apply(DaemonMsg::Panes(hub.pane_states().iter().map(PaneMeta::from).collect()));
        remote.apply(stats_of(&hub));
        assert_eq!(remote.totals(), hub.totals());
        assert_eq!(remote.ledger_rows(), hub.ledger_rows());
        assert_eq!(remote.summary(), hub.summary());
        let theirs = hub.session(&hub.panes[0]).unwrap();
        assert_eq!(remote.session(pane), Some(theirs));
        assert_eq!(remote.ctx_level(theirs), hub.ctx_level(theirs));
        assert_eq!(remote.recent_dirs(), hub.recent_dirs());
    }
    assert_eq!(remote.ledger_rows().len(), 2);
    assert_eq!(remote.totals(), (0.1, 180_100));
    let ctx = remote.session(pane).unwrap();
    assert!(remote.ctx_level(ctx) > 0, "the context is nearly full");
    let summary = remote.summary();
    remote.apply(DaemonMsg::Panes(vec![]));
    assert_eq!(remote.summary(), summary, "a closed pane still counts");
}

#[test]
fn the_limits_and_the_options_are_the_ones_last_sent() {
    let mut remote = Remote::new();
    assert!(remote.options.is_none() && remote.limits.agents.is_empty());
    remote.apply(DaemonMsg::Options(opts()));
    assert_eq!(remote.options, Some(opts()));
    let mut limits = crate::proto::tests::limits();
    remote.apply(DaemonMsg::Limits(limits.clone()));
    assert_eq!(remote.limits, limits.clone().into());
    limits.agents[0]
        .windows
        .retain(|(window, _)| *window == WireWindow::Weekly);
    remote.apply(DaemonMsg::Limits(limits));
    assert!(remote.limits.agents[0].five_hour.is_none() && remote.limits.agents[0].weekly.is_some());
}

#[test]
fn an_unknown_reply_is_ignored() {
    let mut remote = Remote::new();
    let reply = |id| DaemonMsg::Reply {
        id,
        result: Ok(ReplyBody::Pane(8)),
    };
    assert_eq!(remote.apply(reply(1)), None, "nothing was asked");
    let (first, msg) = remote.request(Request::KillServer);
    let kill = Request::KillServer;
    assert_eq!(msg, ClientMsg::Req { id: first, req: kill });
    let (second, _) = remote.request(Request::Close { pane: 7 });
    assert_ne!(first, second);
    assert_eq!(remote.apply(reply(second + 1)), None);
    let refused = Err("that pane is closed".to_string());
    let answer = DaemonMsg::Reply {
        id: second,
        result: refused.clone(),
    };
    assert_eq!(
        remote.apply(answer),
        Some(Effect::Reply {
            id: second,
            result: refused
        })
    );
    assert_eq!(remote.apply(reply(second)), None, "it was answered already");
    let result = Ok(ReplyBody::Pane(8));
    assert_eq!(remote.apply(reply(first)), Some(Effect::Reply { id: first, result }));
}

#[test]
fn the_text_of_an_error_comes_without_what_a_terminal_would_do() {
    let mut remote = Remote::new();
    let (id, _) = remote.request(Request::Close { pane: 7 });
    let answer = DaemonMsg::Reply {
        id,
        result: Err("that pane is closed\u{1b}[2J\n".into()),
    };
    assert_eq!(
        remote.apply(answer),
        Some(Effect::Reply {
            id,
            result: Err("that pane is closed[2J".into()),
        })
    );
}

#[test]
fn a_ledger_too_large_to_add_up_does_not_wrap() {
    let entry = |project: &str| crate::proto::LedgerView {
        kind: WireKind::Claude,
        project: project.to_string(),
        name: None,
        model: None,
        cost: Some(1.0),
        tokens: u64::MAX,
        first_seen: at(0),
        last_seen: at(0),
    };
    let mut remote = Remote::new();
    remote.apply(DaemonMsg::Stats(StatsView {
        at: at(0),
        sessions: vec![],
        links: vec![],
        ledger: vec![("a".into(), entry("a")), ("b".into(), entry("b"))],
        levels: vec![],
    }));
    assert_eq!(remote.totals(), (2.0, u64::MAX));
    assert_eq!(remote.summary().len(), 3);
}

#[test]
fn the_end_leaves_the_last_picture() {
    let mut remote = mirror();
    let bye = End::Bye("the daemon was stopped".into());
    let msg = DaemonMsg::Bye {
        reason: bye.to_string(),
    };
    assert_eq!(remote.apply(msg), Some(Effect::End(bye)));
    assert_eq!(remote.take(Incoming::End(End::Closed)), Some(Effect::End(End::Closed)));
    assert_eq!(remote.rows(7), ["aaaa", "bbbb", "cccc"]);
}

// The link.

fn opts() -> DaemonOpts {
    DaemonOpts {
        home: Some("/nonexistent".into()),
        interval_ms: 3_600_000,
        history: 5000,
        notify: false,
    }
}

/// A Hub whose panes run the test shell, whatever kind they are.
fn hub() -> Hub {
    let wake = Arc::default();
    let mut hub = Hub::new(stats(&wake), wake);
    hub.program = Some(testing::shell().into());
    hub
}

/// Opens a Claude pane that runs `script`.
fn run(hub: &mut Hub, script: &str) -> Option<PaneId> {
    let (_, args) = testing::script(script, None)?;
    let pane = hub.add_pane_with_args(Kind::Claude, &std::env::temp_dir(), &args, (24, 80));
    Some(pane.unwrap())
}

/// A daemon that is ended when the test is over.
struct Running {
    daemon: Daemon,
    at: Endpoint,
    _reports: Receiver<Report>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

fn serve(hub: Hub) -> Running {
    let at = endpoint();
    let (reports, told) = channel();
    let daemon = Daemon::start(Config {
        socket: at.path().to_path_buf(),
        hub,
        opts: opts(),
        deadlines: Deadlines {
            first_client: Duration::from_secs(3600),
            ..Deadlines::default()
        },
        reports,
    });
    Running {
        daemon: daemon.unwrap(),
        at,
        _reports: told,
    }
}

const TERM: TermCaps = TermCaps {
    depth: Depth::True,
    ink: (1, 2, 3),
    background: (4, 5, 6),
};

fn open(at: &Path, answer: Duration, dirty: &Arc<Wake>) -> anyhow::Result<Opened> {
    Link::open(Conn::connect(at)?, at, TERM, answer, dirty.clone())
}

fn attach_with(at: &Path, dirty: &Arc<Wake>) -> Link {
    match open(at, SOON, dirty).unwrap() {
        Opened::Attached(link) => link,
        Opened::Leaving(_) => panic!("it is leaving"),
    }
}

fn attach(at: &Path) -> Link {
    attach_with(at, &Arc::default())
}

/// The message of a refusal.
fn error(opened: anyhow::Result<Opened>) -> String {
    opened.err().expect("an error").to_string()
}

impl Link {
    fn next(&mut self) -> Incoming {
        self.recv(SOON).expect("something comes")
    }

    /// Puts all that comes into `remote`, until that is as `done` wants it.
    fn until(&mut self, remote: &mut Remote, what: &str, mut done: impl FnMut(&Remote) -> bool) {
        let end = Instant::now() + SOON;
        while !done(remote) {
            assert!(Instant::now() < end, "timed out waiting for {what}");
            let effect = remote.take(self.next());
            assert!(
                !matches!(effect, Some(Effect::Resync(_) | Effect::End(_))),
                "{effect:?} before {what}"
            );
        }
    }
}

/// Where a stand-in for a daemon listens. It serves one client, on a thread of its own, and what it
/// does is up to the test.
struct Scripted {
    at: Endpoint,
    /// Hears when it has done its part. It hears nothing when that panicked.
    done: Receiver<()>,
}

fn scripted(play: impl FnOnce(Conn) + Send + 'static) -> Scripted {
    let at = endpoint();
    let listener = Listener::bind(at.path()).unwrap();
    let done = in_thread(move || play(listener.accept().unwrap()));
    Scripted { at, done }
}

impl Scripted {
    fn path(&self) -> &Path {
        self.at.path()
    }

    fn ends(&self) {
        self.done.recv_timeout(SOON).expect("the stand-in does its part");
    }
}

fn welcome(conn: &Conn) {
    let hello: Hello = decode(&read_frame(conn, PRE_WELCOME_MAX).unwrap()).unwrap();
    assert_eq!((hello.proto, hello.minor), (PROTO_MAJOR, PROTO_MINOR));
    assert_eq!((hello.client.as_str(), hello.term), (env!("CARGO_PKG_VERSION"), TERM));
    let welcome = HandshakeAnswer::Welcome {
        proto: PROTO_MAJOR,
        minor: PROTO_MINOR,
        daemon: "0".into(),
        pid: 4242,
    };
    write_frame(conn, &welcome).unwrap();
}

/// What the client says next.
fn heard(conn: &Conn) -> ClientMsg {
    decode(&read_frame(conn, FRAME_MAX).unwrap()).unwrap()
}

/// Reads until the client has closed the connection.
fn hang_up(conn: &Conn) {
    while read_frame(conn, FRAME_MAX).is_ok() {}
}

/// Sends `body` as a message. A client that has read enough of it may have closed the connection before
/// all is written, so a test looks at what the client makes of it.
fn send_raw(mut conn: &Conn, body: &[u8]) {
    let len = u32::try_from(body.len()).unwrap();
    let _ = conn.write_all(&len.to_be_bytes()).and_then(|()| conn.write_all(body));
}

fn paste(len: usize) -> ClientMsg {
    ClientMsg::Paste {
        pane: 7,
        text: "x".repeat(len),
    }
}

/// More than any socket holds: who writes it waits for the other side to read.
const BLOCKING: usize = 8 << 20;

#[test]
fn connects_and_gets_the_panes() {
    let mut hub = hub();
    let script = "i=0; while [ $i -lt 40 ]; do echo line $i; i=$((i+1)); done; read x; echo got $x; exec sleep 60";
    let Some(pane) = run(&mut hub, script) else { return };
    let daemon = serve(hub);
    let dirty = Arc::default();
    let mut link = attach_with(daemon.at.path(), &dirty);
    assert_eq!(link.pid, std::process::id());
    assert_eq!(link.minor, PROTO_MINOR);
    assert_eq!(link.socket, platform::socket_id(daemon.at.path()));
    let mut remote = Remote::new();
    link.until(&mut remote, "the panes", |r| !r.panes.is_empty());
    // It is raised once a message is there to be taken, so the last time may be yet to come.
    wait_until("a sign for each message", || dirty.count() >= 3);
    assert_eq!(remote.options, Some(opts()));
    let state = &remote.pane(pane).unwrap().state;
    assert_eq!((state.kind, state.size), (Kind::Claude, (24, 80)));
    assert_eq!(state.cwd, std::env::temp_dir());

    let view = |rows, cols| ClientMsg::View {
        panes: vec![(pane, rows, cols)],
        ui: UiState {
            focus: Some(pane),
            grid: false,
            sidebar: true,
        },
    };
    let has = |remote: &Remote, text: &str| {
        let picture = remote.pane(pane).and_then(|p| p.picture.as_ref());
        picture.is_some_and(|p| rows(&p.frame).iter().any(|r| r == text))
    };
    link.send(view(24, 80)).unwrap();
    link.until(&mut remote, "the last line", |r| has(r, "line 39"));
    link.send(ClientMsg::Paste {
        pane,
        text: "it\n".into(),
    })
    .unwrap();
    link.until(&mut remote, "the answer", |r| has(r, "got it"));
    link.send(view(10, 40)).unwrap();
    link.until(&mut remote, "the new size", |r| {
        r.picture(pane).frame.rows == 10 && has(r, "got it")
    });
    assert_eq!(remote.picture(pane).frame.lines.len(), 10);
    link.send(ClientMsg::Scroll { pane, by: i32::MAX }).unwrap();
    link.until(&mut remote, "the oldest row", |r| has(r, "line 0"));
    let history = remote.pane(pane).unwrap().state.history;
    assert_eq!(remote.picture(pane).offset, history);

    // The daemon sends a picture whole when it is told that this one is out of step.
    let before = remote.picture(pane).frame.clone();
    link.send(ClientMsg::Resync { pane }).unwrap();
    let whole = loop {
        if let Incoming::Msg(DaemonMsg::Frame(frame)) = link.next() {
            break frame;
        }
    };
    assert!(whole.full);
    assert_eq!(remote.frame(whole), None);
    assert_eq!(remote.picture(pane).frame, before);
}

#[test]
fn refused_says_both_versions() {
    let daemon = scripted(|conn| {
        read_frame(&conn, PRE_WELCOME_MAX).unwrap();
        let reason = check_hello((9, 7), (PROTO_MAJOR, PROTO_MINOR), 4242).unwrap_err();
        let reason = format!("\u{1b}[31m{reason}");
        write_frame(&conn, &HandshakeAnswer::Refused { reason }).unwrap();
    });
    let refused = error(open(daemon.path(), SOON, &Arc::default()));
    for part in [
        "daemon speaks protocol 9.7",
        &format!("this stalldeck {PROTO_MAJOR}.{PROTO_MINOR}"),
        "end process 4242",
    ] {
        assert!(refused.contains(part), "{part} is not in: {refused}");
    }
    assert!(!refused.contains('\u{1b}'), "{refused:?}");
    daemon.ends();
}

#[test]
fn leaving_is_its_own_answer() {
    // It answers before it was asked and is gone at once, so what the client says may reach nobody.
    for _ in 0..20 {
        let daemon = scripted(|conn| write_frame(&conn, &HandshakeAnswer::Leaving).unwrap());
        let conn = Conn::connect(daemon.path()).unwrap();
        daemon.ends();
        let opened = Link::open(conn, daemon.path(), TERM, SOON, Arc::default()).unwrap();
        assert!(matches!(opened, Opened::Leaving(_)));
    }
}

/// Who waits for that daemon to be gone knows by this that another one listens at the same path.
#[test]
fn leaving_says_which_socket_it_was() {
    let (tell, told) = channel::<Option<SocketId>>();
    let at = endpoint();
    let (path, listener) = (at.path().to_path_buf(), Listener::bind(at.path()).unwrap());
    let done = in_thread(move || {
        let conn = listener.accept().unwrap();
        read_frame(&conn, PRE_WELCOME_MAX).unwrap();
        tell.send(platform::socket_id(&path)).unwrap();
        // It is not there any more when the answer comes.
        std::fs::remove_file(&path).unwrap();
        write_frame(&conn, &HandshakeAnswer::Leaving).unwrap();
    });
    let Opened::Leaving(socket) = open(at.path(), SOON, &Arc::default()).unwrap() else {
        panic!("it is not leaving");
    };
    assert_eq!(socket, told.recv_timeout(SOON).unwrap());
    done.recv_timeout(SOON).unwrap();
}

#[test]
fn a_server_that_never_answers_is_given_up() {
    let daemon = scripted(|conn| hang_up(&conn));
    let dirty = Arc::default();
    let (at, theirs) = (daemon.path().to_path_buf(), Arc::clone(&dirty));
    let from = Instant::now();
    let opened = in_thread(move || error(open(&at, Duration::from_millis(100), &theirs)));
    let refused = opened.recv_timeout(SOON).expect("it gives up");
    let waited = from.elapsed();
    let limits = Duration::from_millis(100)..Duration::from_secs(5);
    assert!(limits.contains(&waited), "after {waited:?}");
    let dir = daemon.path().parent().unwrap().display();
    let said = match platform::has_process_table().then(std::process::id) {
        Some(n) => format!(
            "the daemon (process {n}) does not answer: end process {n} to be rid of it, which ends its panes too"
        ),
        // A system that does not say who is at the other end.
        None => "the daemon does not answer".into(),
    };
    assert_eq!(refused, format!("{said} (looked in {dir})"));
    daemon.ends();
    assert_eq!(Arc::strong_count(&dirty), 1, "no thread of it is left");
}

#[test]
fn an_answer_that_is_none_is_an_error() {
    let looked_in = |daemon: &Scripted| format!("(looked in {})", daemon.path().parent().unwrap().display());
    let gone = scripted(drop);
    let refused = error(open(gone.path(), SOON, &Arc::default()));
    assert_eq!(
        refused,
        format!("the daemon closed the connection {}", looked_in(&gone))
    );
    let bodies = [vec![99], vec![0, 0xff], vec![1; PRE_WELCOME_MAX + 1]];
    for body in bodies {
        let odd = scripted(move |conn| {
            send_raw(&conn, &body);
            hang_up(&conn);
        });
        let refused = error(open(odd.path(), SOON, &Arc::default()));
        let expected = format!(
            "the daemon sent something that this stalldeck cannot read {}",
            looked_in(&odd)
        );
        assert_eq!(refused, expected);
        odd.ends();
    }
}

#[test]
fn a_big_paste_does_not_block_the_caller() {
    let (go_on, told) = channel::<()>();
    let daemon = scripted(move |conn| {
        welcome(&conn);
        let _ = told.recv();
        assert!(heard(&conn) == paste(BLOCKING), "the paste comes whole");
        assert_eq!(heard(&conn), ClientMsg::Resync { pane: 7 }, "and first");
    });
    let link = attach(daemon.path());
    let msg = paste(BLOCKING);
    let from = Instant::now();
    link.send(msg).unwrap();
    link.send(ClientMsg::Resync { pane: 7 }).unwrap();
    let took = from.elapsed();
    assert!(took < Duration::from_millis(100), "it took {took:?}");
    drop(go_on);
    daemon.ends();
}

#[test]
fn what_no_message_can_hold_is_refused_and_nothing_else_is() {
    let daemon = scripted(|conn| {
        welcome(&conn);
        assert_eq!(heard(&conn), ClientMsg::Resync { pane: 7 });
    });
    let link = attach(daemon.path());
    let refused = link.send(paste(FRAME_MAX)).unwrap_err().to_string();
    assert_eq!(refused, "that is too much to send at once: at most 16 MiB");
    link.send(ClientMsg::Resync { pane: 7 }).unwrap();
    daemon.ends();
}

/// Sends a message that no client is to see. It may have closed the connection already.
fn nothing_more(conn: &Conn) {
    let _ = write_frame(conn, &DaemonMsg::Bell);
}

#[test]
fn a_closed_connection_is_reported_once() {
    const REASON: &str = "the daemon was \u{7}stopped";
    type Play = fn(&Conn);
    let ends: [(Play, End); 4] = [
        (|_| {}, End::Closed),
        (
            // In the middle of a message.
            |mut conn| conn.write_all(&[0, 0, 1, 0, 1]).unwrap(),
            End::Closed,
        ),
        (
            |conn| {
                let reason = REASON.into();
                write_frame(conn, &DaemonMsg::Bye { reason }).unwrap();
                nothing_more(conn);
            },
            End::Bye(REASON.replace('\u{7}', "")),
        ),
        (
            |conn| {
                send_raw(conn, &[99]);
                nothing_more(conn);
                // It is still there, and hears that the client has had enough.
                hang_up(conn);
            },
            End::Broken,
        ),
    ];
    for (play, end) in ends {
        let daemon = scripted(move |conn| {
            welcome(&conn);
            write_frame(&conn, &DaemonMsg::Bell).unwrap();
            play(&conn);
        });
        let dirty = Arc::default();
        let mut link = attach_with(daemon.path(), &dirty);
        daemon.ends();
        wait_until("the end", || dirty.count() >= 2);
        assert_eq!(dirty.count(), 2, "{end:?}: one for the message, one for the end");
        assert_eq!(
            link.next(),
            Incoming::Msg(DaemonMsg::Bell),
            "what came first is told first"
        );
        assert_eq!(link.next(), Incoming::End(end.clone()));
        let from = Instant::now();
        assert_eq!(link.recv(SOON), None, "{end:?}");
        assert!(from.elapsed() < SOON, "nothing more is waited for");
        assert_eq!(dirty.count(), 2, "{end:?}");
    }
}

#[test]
fn a_write_to_a_daemon_that_is_gone_is_noticed() {
    let daemon = scripted(|conn| welcome(&conn));
    let mut link = attach(daemon.path());
    daemon.ends();
    let end = Instant::now() + SOON;
    let refused = loop {
        if let Err(e) = link.send(ClientMsg::Resync { pane: 7 }) {
            break e.to_string();
        }
        assert!(Instant::now() < end, "nobody notices");
        thread::yield_now();
    };
    assert_eq!(refused, "the connection to the daemon is over");
    assert_eq!(link.next(), Incoming::End(End::Closed), "and how it ended is told");
    assert!(link.finish(SOON).is_err(), "so is that not all was written");
}

#[test]
fn whether_all_was_written_is_known_at_the_end() {
    for reads in [true, false] {
        let (let_go, held) = channel::<()>();
        let daemon = scripted(move |conn| {
            welcome(&conn);
            if reads {
                assert_eq!(heard(&conn), ClientMsg::Resync { pane: 7 });
                write_frame(&conn, &DaemonMsg::Bye { reason: "bye".into() }).unwrap();
            } else {
                let _ = held.recv();
            }
        });
        let mut link = attach(daemon.path());
        if reads {
            link.send(ClientMsg::Resync { pane: 7 }).unwrap();
            assert_eq!(link.next(), Incoming::End(End::Bye("bye".into())));
            link.finish(SOON).expect("it was read");
        } else {
            link.send(paste(BLOCKING)).unwrap();
            assert!(link.finish(Duration::from_millis(100)).is_err(), "nobody reads it");
        }
        assert!(
            link.send(ClientMsg::Resync { pane: 7 }).is_err(),
            "nothing more is taken"
        );
        drop((link, let_go));
        daemon.ends();
    }
}

#[test]
fn a_picture_that_cannot_be_decoded_can_be_sent_again() {
    let daemon = scripted(|conn| {
        welcome(&conn);
        // Of pane 7, and then a number that never ends.
        send_raw(&conn, &[&[1, 7][..], &[0xff; 11]].concat());
        assert_eq!(heard(&conn), ClientMsg::Resync { pane: 7 });
        write_frame(&conn, &DaemonMsg::Frame(full(2, ["dddd"; 3]))).unwrap();
        hang_up(&conn);
    });
    let mut link = attach(daemon.path());
    let mut remote = mirror();
    assert_eq!(remote.take(link.next()), RESYNC);
    link.send(ClientMsg::Resync { pane: 7 }).unwrap();
    assert_eq!(remote.take(link.next()), None);
    assert_eq!(remote.rows(7), ["dddd"; 3]);
    drop(link);
    daemon.ends();
}

/// Tells of each message it has written, until the client is gone.
fn flood(conn: &Conn, tell: &Sender<()>) {
    let reply = DaemonMsg::Reply {
        id: 1,
        result: Err("x".repeat(64 << 10)),
    };
    while write_frame(conn, &reply).is_ok() {
        let _ = tell.send(());
    }
}

#[test]
fn what_nobody_takes_waits_in_the_daemon() {
    let (tell, written) = channel();
    let daemon = scripted(move |conn| {
        welcome(&conn);
        flood(&conn, &tell);
    });
    let mut link = attach(daemon.path());
    for _ in 0..AHEAD {
        written.recv_timeout(SOON).expect("that much is read ahead");
    }
    // It stops when the socket is full as well.
    let mut stuck = AHEAD;
    while written.recv_timeout(Duration::from_millis(500)).is_ok() {
        stuck += 1;
        assert!(stuck < 20 * AHEAD, "the client reads on and on");
    }
    for _ in 0..=stuck {
        assert!(matches!(link.next(), Incoming::Msg(DaemonMsg::Reply { .. })));
    }
    written.recv_timeout(SOON).expect("and then it goes on");
}

#[test]
fn dropping_the_client_ends_its_threads() {
    let quiet: fn(&Conn) = hang_up;
    // Neither thread can go on: nobody takes what comes, nobody reads what is sent.
    let stuck: fn(&Conn) = |conn| flood(conn, &channel().0);
    for (what, play) in [("quiet", quiet), ("stuck", stuck)] {
        let daemon = scripted(move |conn| {
            welcome(&conn);
            play(&conn);
        });
        let dirty = Arc::default();
        let link = attach_with(daemon.path(), &dirty);
        if what == "stuck" {
            // Enough to be stuck with, and little enough that encoding it takes no time worth measuring.
            (0..3).for_each(|_| link.send(paste(1 << 20)).unwrap());
            wait_until("the inbox to be full", || dirty.count() == AHEAD as u64);
        }
        // Both threads hold a handle on the connection until they return: one left is a handle left.
        let probe = link.connection();
        let left = Arc::clone(&dirty);
        let from = Instant::now();
        let dropped = in_thread(move || {
            drop(link);
            (Arc::strong_count(&left), probe.handles())
        });
        let (left, handles) = dropped
            .recv_timeout(SOON)
            .unwrap_or_else(|_| panic!("{what}: a thread goes on"));
        let took = from.elapsed();
        assert!(took < Duration::from_secs(1), "{what}: it took {took:?}");
        assert_eq!(left, 2, "{what}: the reading thread is still there");
        assert_eq!(handles, 1, "{what}: the writing thread is still there");
        daemon.ends();
    }
}

#[test]
fn detaching_sends_all_that_was_queued_first() {
    let (go_on, told) = channel::<()>();
    let daemon = scripted(move |conn| {
        welcome(&conn);
        // The client does not read this any more.
        (0..3).for_each(|_| write_frame(&conn, &DaemonMsg::Bell).unwrap());
        let _ = told.recv();
        assert!(heard(&conn) == paste(BLOCKING));
        assert_eq!(heard(&conn), ClientMsg::Resync { pane: 7 });
        assert_eq!(heard(&conn), ClientMsg::Detach);
        assert!(read_frame(&conn, FRAME_MAX).is_err(), "nothing follows");
    });
    let link = attach(daemon.path());
    link.send(paste(BLOCKING)).unwrap();
    link.send(ClientMsg::Resync { pane: 7 }).unwrap();
    // It is done when all is written, long before its limit.
    let detached = in_thread(move || link.detach(SOON * 10));
    assert!(
        detached.recv_timeout(Duration::from_millis(50)).is_err(),
        "it waits for the daemon to take it"
    );
    drop(go_on);
    assert_eq!(detached.recv_timeout(SOON), Ok(true), "it took all of it");
    daemon.ends();
}

#[test]
fn detaching_from_a_daemon_that_does_not_read_has_a_limit() {
    let (let_go, held) = channel::<()>();
    let daemon = scripted(move |conn| {
        welcome(&conn);
        let _ = held.recv();
    });
    let link = attach(daemon.path());
    link.send(paste(BLOCKING)).unwrap();
    let from = Instant::now();
    let detached = in_thread(move || link.detach(Duration::from_millis(100)));
    assert_eq!(
        detached.recv_timeout(SOON),
        Ok(false),
        "it leaves all the same, and knows"
    );
    assert!(from.elapsed() >= Duration::from_millis(100));
    drop(let_go);
    daemon.ends();
}

#[test]
fn a_client_that_detaches_leaves_the_panes() {
    let mut hub = hub();
    let Some(pane) = run(&mut hub, "exec sleep 60") else {
        return;
    };
    let daemon = serve(hub);
    for _ in 0..2 {
        let mut link = attach(daemon.at.path());
        let mut remote = Remote::new();
        link.until(&mut remote, "the panes", |r| r.pane(pane).is_some());
        assert!(!remote.pane(pane).unwrap().state.exited);
        assert!(link.detach(SOON));
    }
    let mut link = attach(daemon.at.path());
    let (id, kill) = Remote::new().request(Request::KillServer);
    link.send(kill).unwrap();
    let mut answered = false;
    let end = loop {
        match link.next() {
            Incoming::End(end) => break end,
            Incoming::Msg(DaemonMsg::Reply { id: of, .. }) => answered = of == id,
            _ => {}
        }
    };
    assert!(answered);
    assert_eq!(end, End::Bye("the daemon was told to end".into()));
    daemon.daemon.wait();
    let gone: PathBuf = daemon.at.path().into();
    assert!(!gone.exists());
}

#[test]
fn limits_of_a_newer_daemon_that_cannot_be_read_show_nothing_and_the_link_goes_on() {
    let daemon = scripted(|conn| {
        welcome(&conn);
        write_frame(&conn, &DaemonMsg::Limits(crate::proto::tests::limits())).unwrap();
        // One agent, the hundredth, which this version does not know.
        send_raw(&conn, &[7, 1, 99, 0]);
        write_frame(&conn, &DaemonMsg::Bell).unwrap();
        hang_up(&conn);
    });
    let mut link = attach(daemon.path());
    let mut remote = Remote::new();
    let mut read = Vec::new();
    loop {
        let incoming = link.recv(SOON).expect("something comes");
        assert!(!matches!(incoming, Incoming::End(_)), "{incoming:?}");
        let effect = remote.take(incoming);
        read.push(remote.limits.agents.len());
        if effect == Some(Effect::Bell) {
            break;
        }
    }
    assert_eq!(
        read,
        [2, 0, 0],
        "figures that cannot be read leave none, not the old ones"
    );
    drop(link);
    daemon.ends();
}

/// A daemon of protocol 2.1 knows no limits of agy or opencode: the client names them itself, by their
/// panes.
#[test]
fn a_daemon_of_2_1_is_read_and_its_missing_agents_have_no_data() {
    let daemon = scripted(|conn| {
        let hello: Hello = decode(&read_frame(&conn, PRE_WELCOME_MAX).unwrap()).unwrap();
        assert_eq!(hello.proto, PROTO_MAJOR);
        let welcome = HandshakeAnswer::Welcome {
            proto: PROTO_MAJOR,
            minor: 1,
            daemon: "0".into(),
            pid: 4242,
        };
        write_frame(&conn, &welcome).unwrap();
        let kinds = [WireKind::Opencode, WireKind::Claude, WireKind::Shell, WireKind::Agy];
        let panes = kinds.iter().zip(1..).map(|(&kind, id)| PaneMeta { kind, ..meta(id) });
        write_frame(&conn, &DaemonMsg::Panes(panes.collect())).unwrap();
        write_frame(&conn, &DaemonMsg::Limits(crate::proto::tests::limits().for_minor(1))).unwrap();
        write_frame(&conn, &DaemonMsg::Bell).unwrap();
        hang_up(&conn);
    });
    let mut link = attach(daemon.path());
    assert_eq!(link.minor, 1);
    let mut remote = Remote::new();
    loop {
        let incoming = link.recv(SOON).expect("something comes");
        assert!(!matches!(incoming, Incoming::End(_)), "{incoming:?}");
        if remote.take(incoming) == Some(Effect::Bell) {
            break;
        }
    }
    let view = remote.limits_at(crate::proto::tests::at(0));
    let agents: Vec<_> = view.agents.iter().map(|a| a.agent).collect();
    use LimitAgent::{Agy, Claude, Gemini, Opencode};
    // The sample's Gemini has no pane here and is kept as it was sent.
    assert_eq!(agents, [Claude, Gemini, Agy, Opencode]);
    assert!(view.agents[0].five_hour.is_some() || view.agents[0].weekly.is_some());
    assert_eq!((view.agents[2].five_hour, view.agents[3].quota), (None, None));
    drop(link);
    daemon.ends();
}

#[test]
fn what_a_program_says_of_itself_counts_with_or_without_a_session() {
    let mut remote = Remote::new();
    remote.apply(DaemonMsg::Panes(vec![meta(7), meta(9)]));
    let asks = StatusView::NeedsYou {
        what: "input".into(),
        since: at(3),
    };
    let report = |pane, status: &StatusView| PaneReportView {
        pane,
        status: Some(status.clone()),
        failed: false,
        finished: false,
    };
    assert!(remote.apply(DaemonMsg::Reports(vec![report(9, &asks)])).is_none());
    assert_eq!(remote.needs_you(), 1);
    assert_eq!(remote.waiting(), [(1, 0, Some(at(3)))]);
    // The list is the whole of them.
    remote.apply(DaemonMsg::Reports(vec![report(7, &StatusView::Idle)]));
    assert_eq!((remote.needs_you(), remote.waiting()), (0, vec![]));
    assert!(remote.report(9).is_none() && remote.report(7).is_some());
}
