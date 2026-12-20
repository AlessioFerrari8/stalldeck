//! What the daemon and its clients say to each other (spec §4.4).
//!
//! `frame` cuts messages out of a stream of bytes, `handshake` has the first message each way,
//! this file every message after it, and `convert` goes between the types here and stalldeck's
//! own. The types here stop at the socket: the daemon's `Hub` and the client's drawing use the
//! model's, so a message can keep its shape while they change. The rows of a screen are the
//! exception (`crate::frame`), being plain data already.
//!
//! **What may change.** postcard writes no names and no field numbers: a message is read by
//! position, so a field added to a struct shifts all that follows it for an older peer. Within a
//! major, then, no field is added to, removed from or moved in a type below. What is new is a new
//! variant at the **end** of an enum, sent only to a peer whose minor has it. This is also why
//! some of what is below is here before anything sends it (`Broadcast`, `Clipboard`, a pane's
//! workspace).
//!
//! **What every type here keeps to**, now and when one is added:
//! - It always has an encoding. A path or another string of the system is a `String`, made with
//!   `to_string_lossy`: serde refuses a path that is not UTF-8, and one folder with such a name
//!   would stop the list of panes for every client. So would a text longer than a frame: one that
//!   a program in a pane chooses is cut where the emulator takes it.
//! - No list has elements that take no bytes (`()`, a struct with no field), so the frame, which
//!   is capped, limits every list. The length a list announces reserves nothing when it is more
//!   than the bytes left, and at most 1 MiB when it is not. What is really there can take far
//!   more room decoded than sent: an empty text is one byte in a frame and 24 in memory.
//! - Values are not checked here: sizes, names and pane ids are whatever the peer sent.

mod convert;
mod frame;
mod handshake;

pub use frame::{FRAME_MAX, FrameError, PRE_WELCOME_MAX, decode, read_frame, write_frame};
pub use handshake::{
    Depth, HandshakeAnswer, Hello, PROTO_MAJOR, PROTO_MINOR, TermCaps, check_hello, decode_hello_prefix,
};

use crate::frame::Row;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The number the daemon gives a pane when it starts. A restart gives a new one, and none is
/// used twice while the daemon lives.
pub type PaneId = u64;

/// What a client sends after `Welcome`. New ones go at the end.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClientMsg {
    /// What this client shows. Sent when any of it changes, except by taking over the offset of
    /// a frame: the daemon has that one already.
    ///
    /// One that puts a pane on the screen, or gives one there another size or offset, is always
    /// answered by a frame of that pane, even when nothing in the picture changed (an offset past
    /// the end of the history, cut back to where it was): the client waits for it, see
    /// [`FrameMsg::view`].
    View {
        /// 1 in the first one on a connection, and one more in each that follows.
        rev: u64,
        /// Each pane on the screen, with the rows and columns it has there.
        panes: Vec<(PaneId, u16, u16)>,
        /// Each scrolled pane, on the screen or not: how many rows back it is, and the
        /// [`FrameMsg::pushed`] of the frame that number was counted from. A pane that is not
        /// listed is at 0, the live screen.
        ///
        /// The program may have printed since that frame, so the daemon adds the rows pushed
        /// after it, `pushed now - pushed here`, and cuts the sum to the history. A 0 stays 0. The
        /// subtraction saturates, the number being a peer's.
        offsets: Vec<(PaneId, u32, u64)>,
        ui: UiState,
    },
    Key {
        pane: PaneId,
        key: WireKey,
    },
    Paste {
        pane: PaneId,
        text: String,
    },
    /// One input for several panes (spec §8.1). `confirm` is the token the daemon gave when the
    /// user confirmed that set of panes.
    Broadcast {
        panes: Vec<PaneId>,
        input: Input,
        confirm: u64,
    },
    /// Send this pane's next frame whole.
    Resync {
        pane: PaneId,
    },
    /// A command. The daemon answers with a [`DaemonMsg::Reply`] of the same `id`, which the
    /// client chooses.
    Req {
        id: u32,
        req: Request,
    },
    /// The client is leaving, and the panes stay.
    Detach,
}

/// The part of a client's view that is saved with a layout and that the next client to attach
/// starts from (spec §4.1 "Who owns the view that is saved").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiState {
    pub focus: Option<PaneId>,
    pub grid: bool,
    pub sidebar: bool,
}

/// What a broadcast types into its panes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Input {
    Key(WireKey),
    Paste(String),
}

/// What a client can ask the daemon to do. New ones go at the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// Answered with [`ReplyBody::Pane`].
    NewPane {
        kind: WireKind,
        cwd: String,
        name: Option<String>,
        args: Vec<String>,
        /// Variables of the client's environment, as names and values.
        env: Vec<(String, String)>,
        /// Rows and columns the pane starts with.
        size: (u16, u16),
    },
    Close {
        pane: PaneId,
    },
    /// Starts the program of a pane again in its place; `resume` asks it to go on with its last
    /// session. Answered with [`ReplyBody::Pane`], since the pane gets a new id.
    Restart {
        pane: PaneId,
        resume: bool,
        /// As in `NewPane`.
        env: Vec<(String, String)>,
    },
    /// `None` takes the name away.
    Rename {
        pane: PaneId,
        name: Option<String>,
    },
    /// Answered with [`ReplyBody::Saved`].
    SaveLayout {
        name: String,
    },
    /// Opens the panes of a saved layout, each with `size` rows and columns. Answered with
    /// [`ReplyBody::Loaded`].
    LoadLayout {
        name: String,
        resume: bool,
        /// As in `NewPane`, for each pane.
        env: Vec<(String, String)>,
        size: (u16, u16),
    },
    /// Answered with [`ReplyBody::Dirs`].
    RecentDirs,
    KillServer,
}

/// What a request that went well answers. New ones go at the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplyBody {
    Done,
    /// The pane that was started.
    Pane(PaneId),
    /// The file that was written.
    Saved(String),
    /// Directories, the most recently used first.
    Dirs(Vec<String>),
    /// The view saved with the layout. A pane that could not be started is an alert.
    Loaded {
        ui: UiState,
    },
}

/// What the daemon sends after `Welcome`. New ones go at the end.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DaemonMsg {
    /// Every pane, in the order they are shown.
    Panes(Vec<PaneMeta>),
    Frame(FrameMsg),
    /// Sent once, right after `Welcome`.
    Options(DaemonOpts),
    /// Sent once, right after `Options`: what a client that attaches cannot learn from the
    /// messages that follow.
    Attached {
        /// The view it starts from.
        ui: UiState,
        /// The alerts so far, oldest first. They are not news to this client: an alert counts as
        /// unread when it comes in an `Alert`.
        log: Vec<LogEntryView>,
        /// Whether the daemon can tie a pane to its session at all. Where it cannot, no pane
        /// ever has session data and the sidebar says so.
        process_data: bool,
        /// Where it saves layouts, for the dialog that asks for a name: a client with another
        /// environment would work out another place. `None` when it has nowhere to save them.
        layouts_dir: Option<String>,
    },
    Stats(StatsView),
    Alert(LogEntryView),
    /// The terminal's bell is due.
    Bell,
    Limits(LimitsView),
    /// A program in `pane` asked to set the clipboard to `text` (spec §3.3).
    Clipboard {
        pane: PaneId,
        text: String,
    },
    /// The answer to the [`ClientMsg::Req`] of the same `id`. The error is for the user to read.
    Reply {
        id: u32,
        result: Result<ReplyBody, String>,
    },
    /// The daemon is going away. The last message on the connection.
    Bye {
        reason: String,
    },
}

/// The daemon's start-up options, for a client to compare with its own flags (spec §4.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonOpts {
    /// `--home`, when it was given.
    pub home: Option<String>,
    pub interval_ms: u64,
    /// Lines of history a pane keeps.
    pub history: u32,
    /// Whether alerts raise desktop notifications.
    pub notify: bool,
}

/// A pane's screen as one client sees it, or what changed in it since the last one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameMsg {
    pub pane: PaneId,
    /// Grows by one with each frame of this pane on this connection.
    pub seq: u64,
    /// The size of the screen, which another client may have set.
    pub rows: u16,
    pub cols: u16,
    /// Whether `lines` has every row, in place of those that changed.
    pub full: bool,
    /// Rows with their place, counted from the top.
    pub lines: Vec<(u16, Row)>,
    /// Where the cursor is, as (row, column), when it is shown.
    pub cursor: Option<(u16, u16)>,
    /// Rows of history above the live screen.
    pub history: u32,
    /// How many rows back this frame is. It can differ from what the client asked for, and
    /// the client takes it over: a scrolled view follows its text as output comes.
    pub offset: u32,
    /// The `rev` of the last [`ClientMsg::View`] the daemon had applied, the sizes in it
    /// included, when it made this frame. While it is below that of the last one that changed
    /// this pane's size or offset, the frame is older than the change: the client draws it, but
    /// keeps its own `offset` and `pushed`, and does not take a size other than its own for one
    /// set by another client.
    pub view: u64,
    /// The rows the pane had pushed into its history so far (`Emulator::pushed`) when this frame
    /// was made, which says from which live screen `offset` counts. The client takes over the two
    /// together and sends them back together in a `View`.
    pub pushed: u64,
}

/// What a client knows of a pane besides its screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneMeta {
    pub id: PaneId,
    pub kind: WireKind,
    pub cwd: String,
    /// The name the user gave it.
    pub name: Option<String>,
    /// The window title its program set, or nothing. At most [`crate::emu::TITLE_MAX`] characters.
    pub title: String,
    pub pid: Option<u32>,
    pub exited: bool,
    /// Known a moment after `exited`, when the program has been reaped.
    pub exit_code: Option<u32>,
    pub rows: u16,
    pub cols: u16,
    /// Rows of history above the live screen.
    pub history: u32,
    /// The agent session last linked to it, for a resume.
    pub last_session: Option<String>,
    pub spawned_at: DateTime<Utc>,
    /// The workspace it belongs to; `None` in a daemon that has none.
    pub workspace: Option<String>,
}

/// One poll of the transcripts, and what the daemon has worked out from all of them so far.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatsView {
    /// When the poll ran.
    pub at: DateTime<Utc>,
    pub sessions: Vec<SessionView>,
    /// Panes linked to a session, as the index of the session in `sessions`.
    pub links: Vec<(PaneId, u32)>,
    /// What each session cost, by the session's key, closed panes included.
    pub ledger: Vec<(String, LedgerView)>,
    /// How loud each session's context warning is (0, 1 or 2), by the session's key.
    pub levels: Vec<(String, u8)>,
}

/// `model::Session`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionView {
    pub key: String,
    pub id: String,
    pub project: String,
    pub cwd: String,
    pub model: Option<String>,
    pub status: StatusView,
    pub started_at: DateTime<Utc>,
    pub last_activity: DateTime<Utc>,
    pub tokens: TokensView,
    pub cost_usd: Option<f64>,
    pub last_tool: Option<String>,
    pub context_tokens: u64,
    pub tool_counts: BTreeMap<String, u32>,
    pub files_touched: BTreeSet<String>,
    pub recent_events: Vec<EventView>,
    pub tokens_per_minute: Vec<u64>,
}

/// `model::Status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StatusView {
    NeedsYou {
        what: String,
        since: DateTime<Utc>,
    },
    RateLimited {
        kind: String,
        reset_at: Option<DateTime<Utc>>,
    },
    Working {
        quiet_secs: u64,
    },
    Idle,
    Dead {
        since: DateTime<Utc>,
    },
}

/// `model::TokenUsage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokensView {
    pub input: u64,
    pub output: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
    pub cache_read: u64,
}

/// `model::Event`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventView {
    pub at: DateTime<Utc>,
    pub kind: WireEventKind,
    pub text: String,
}

/// An entry of the ledger.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LedgerView {
    pub kind: WireKind,
    pub project: String,
    pub name: Option<String>,
    pub model: Option<String>,
    pub cost: Option<f64>,
    pub tokens: u64,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
}

/// An alert, as the log keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntryView {
    pub at: DateTime<Utc>,
    pub pane: Option<PaneId>,
    pub level: WireLevel,
    pub title: String,
    pub body: String,
}

/// The figures of the limits dock (spec §6.5.8), already merged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LimitsView {
    pub agents: Vec<AgentLimitsView>,
}

/// One agent's row of the dock. A window with no figure is not listed, so one that an agent
/// adds later is a new [`WireWindow`] and not a new message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentLimitsView {
    pub agent: WireAgent,
    pub windows: Vec<(WireWindow, ShownView)>,
}

/// `limits::Shown`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ShownView {
    pub used_pct: f32,
    pub resets_at: Option<DateTime<Utc>>,
    pub source: WireSource,
    pub observed_at: DateTime<Utc>,
}

/// A key event. The daemon turns it into bytes, since the modes that decide them are the pane's.
///
/// crossterm's `KeyEventState` (the keypad, the lock keys) is left out: nothing reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireKey {
    pub code: WireCode,
    /// From the lowest bit: shift, control, alt, super, hyper, meta.
    pub modifiers: u8,
    pub kind: WireKeyKind,
}

/// Which key. `Null` is none, and types nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireCode {
    Null,
    Char(char),
    F(u8),
    Enter,
    Tab,
    BackTab,
    Backspace,
    Esc,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    CapsLock,
    ScrollLock,
    NumLock,
    PrintScreen,
    Pause,
    Menu,
    KeypadBegin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireKeyKind {
    Press,
    Repeat,
    Release,
}

/// What runs in a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireKind {
    Claude,
    Gemini,
    Codex,
    Shell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireAgent {
    Claude,
    Codex,
    Gemini,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireEventKind {
    Prompt,
    Tool,
    Reply,
    Error,
}

/// How serious an alert is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireLevel {
    Info,
    Warn,
    Bad,
}

/// The limit a figure is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireWindow {
    FiveHour,
    Weekly,
    Quota,
}

/// Where a figure came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireSource {
    StatusLine,
    Rollout,
    Session,
    Screen,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::emu::Emulator;
    use crate::frame::{Attrs, Rgbish, Run, Underline};
    use chrono::TimeZone;
    use serde::de::{self, DeserializeOwned, Deserializer, Visitor};
    use std::cell::Cell;
    use std::collections::BTreeSet;
    use std::fmt::Debug;

    /// `secs` after a fixed moment, so that no two timestamps of a sample are the same.
    pub fn at(secs: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 20, 9, 30, secs).unwrap()
    }

    /// A session with every field set, and no two numbers alike.
    pub fn session(status: StatusView) -> SessionView {
        SessionView {
            key: "claude:abc".into(),
            id: "abc".into(),
            project: "api".into(),
            cwd: "/work/api".into(),
            model: Some("claude-opus-5-5".into()),
            status,
            started_at: at(1),
            last_activity: at(2),
            tokens: TokensView {
                input: 1,
                output: 2,
                cache_write_5m: 3,
                cache_write_1h: 4,
                cache_read: 5,
            },
            cost_usd: Some(1.25),
            last_tool: Some("Bash".into()),
            context_tokens: 150_000,
            tool_counts: [("Bash".into(), 6), ("Edit".into(), 7)].into(),
            files_touched: ["/work/api/a.rs".into(), "/work/api/b.rs".into()].into(),
            recent_events: vec![EventView {
                at: at(3),
                kind: WireEventKind::Tool,
                text: "cargo test".into(),
            }],
            tokens_per_minute: vec![0, 8, 9],
        }
    }

    /// One of each status.
    pub fn statuses() -> Vec<StatusView> {
        vec![
            StatusView::NeedsYou {
                what: "permission: Bash".into(),
                since: at(4),
            },
            StatusView::RateLimited {
                kind: "session".into(),
                reset_at: Some(at(5)),
            },
            StatusView::Working { quiet_secs: 10 },
            StatusView::Idle,
            StatusView::Dead { since: at(6) },
        ]
    }

    /// A pane with every field set, and no two numbers alike.
    pub fn pane() -> PaneMeta {
        PaneMeta {
            id: 7,
            kind: WireKind::Codex,
            cwd: "/work/api".into(),
            name: Some("review".into()),
            title: "✳ thinking".into(),
            pid: Some(4242),
            exited: true,
            exit_code: Some(3),
            rows: 24,
            cols: 80,
            history: 5000,
            last_session: Some("abc".into()),
            spawned_at: at(7),
            workspace: Some("work".into()),
        }
    }

    pub fn log_entry() -> LogEntryView {
        LogEntryView {
            at: at(8),
            pane: Some(7),
            level: WireLevel::Bad,
            title: "api".into(),
            body: "hit the session limit".into(),
        }
    }

    pub fn ledger_entry() -> LedgerView {
        LedgerView {
            kind: WireKind::Gemini,
            project: "web".into(),
            name: Some("docs".into()),
            model: Some("gemini-2.5-pro".into()),
            cost: Some(0.5),
            tokens: 1_930_000,
            first_seen: at(9),
            last_seen: at(10),
        }
    }

    /// Two agents, with every window and no two figures alike.
    pub fn limits() -> LimitsView {
        let shown = |used_pct, resets_at, source, observed_at| ShownView {
            used_pct,
            resets_at,
            source,
            observed_at,
        };
        LimitsView {
            agents: vec![
                AgentLimitsView {
                    agent: WireAgent::Claude,
                    windows: vec![
                        (
                            WireWindow::FiveHour,
                            shown(62.5, Some(at(11)), WireSource::StatusLine, at(12)),
                        ),
                        (WireWindow::Weekly, shown(31.0, None, WireSource::Session, at(13))),
                    ],
                },
                AgentLimitsView {
                    agent: WireAgent::Gemini,
                    windows: vec![(
                        WireWindow::Quota,
                        shown(100.0, Some(at(14)), WireSource::Screen, at(15)),
                    )],
                },
            ],
        }
    }

    fn view() -> UiState {
        UiState {
            focus: Some(7),
            grid: true,
            sidebar: false,
        }
    }

    fn key() -> WireKey {
        WireKey {
            code: WireCode::Char('é'),
            modifiers: 0b101,
            kind: WireKeyKind::Repeat,
        }
    }

    fn frame() -> FrameMsg {
        let run = |text: &str, fg, underline, width, wide| Run {
            text: text.into(),
            fg,
            bg: Rgbish::Default,
            attrs: Attrs {
                bold: true,
                underline,
                ..Attrs::default()
            },
            width,
            wide,
        };
        let row = Row {
            runs: vec![
                run("ab", Rgbish::Rgb(1, 2, 3), Underline::Curly, 2, false),
                run("漢", Rgbish::Indexed(200), Underline::None, 2, true),
            ],
        };
        FrameMsg {
            pane: 7,
            seq: 1 << 40,
            rows: 24,
            cols: 4,
            full: false,
            lines: vec![(3, row), (9, Row::default())],
            cursor: Some((3, 2)),
            history: 5000,
            offset: 120,
            view: 3,
            pushed: 1 << 34,
        }
    }

    fn requests() -> Vec<Request> {
        vec![
            Request::NewPane {
                kind: WireKind::Claude,
                cwd: "/work/perché".into(),
                name: Some("review".into()),
                args: vec!["--resume".into(), "abc".into()],
                env: vec![("PATH".into(), "/usr/bin".into())],
                size: (24, 80),
            },
            Request::Close { pane: 1 },
            Request::Restart {
                pane: 2,
                resume: true,
                env: vec![("LANG".into(), "it_IT.UTF-8".into())],
            },
            Request::Rename { pane: 3, name: None },
            Request::SaveLayout { name: "work".into() },
            Request::LoadLayout {
                name: "last".into(),
                resume: true,
                env: vec![("VIRTUAL_ENV".into(), "/work/.venv".into())],
                size: (30, 100),
            },
            Request::RecentDirs,
            Request::KillServer,
        ]
    }

    fn inputs() -> Vec<Input> {
        vec![Input::Key(key()), Input::Paste("a\nb".into())]
    }

    fn client_messages() -> Vec<ClientMsg> {
        vec![
            ClientMsg::View {
                rev: 4,
                panes: vec![(7, 24, 80), (u64::MAX, 2, 1000)],
                offsets: vec![(7, 120, 1 << 33)],
                ui: view(),
            },
            ClientMsg::Key { pane: 7, key: key() },
            ClientMsg::Paste {
                pane: 7,
                text: "a\nb".into(),
            },
            ClientMsg::Broadcast {
                panes: vec![7, 8],
                input: Input::Key(key()),
                confirm: u64::MAX,
            },
            ClientMsg::Resync { pane: 7 },
            ClientMsg::Req {
                id: 11,
                req: Request::Close { pane: 1 },
            },
            ClientMsg::Detach,
        ]
    }

    fn replies() -> Vec<ReplyBody> {
        vec![
            ReplyBody::Done,
            ReplyBody::Pane(8),
            ReplyBody::Saved("/c/stalldeck/layouts/work.json".into()),
            ReplyBody::Dirs(vec!["/work/api".into(), "/work/web".into()]),
            ReplyBody::Loaded { ui: view() },
        ]
    }

    fn daemon_messages() -> Vec<DaemonMsg> {
        vec![
            DaemonMsg::Panes(vec![pane()]),
            DaemonMsg::Frame(frame()),
            DaemonMsg::Options(DaemonOpts {
                home: Some("/h".into()),
                interval_ms: 1000,
                history: 5000,
                notify: true,
            }),
            DaemonMsg::Attached {
                ui: view(),
                log: vec![log_entry()],
                process_data: true,
                layouts_dir: Some("/c/stalldeck/layouts".into()),
            },
            DaemonMsg::Stats(StatsView {
                at: at(16),
                sessions: statuses().into_iter().map(session).collect(),
                links: vec![(7, 1)],
                ledger: vec![("gemini:g1".into(), ledger_entry())],
                levels: vec![("claude:abc".into(), 2)],
            }),
            DaemonMsg::Alert(log_entry()),
            DaemonMsg::Bell,
            DaemonMsg::Limits(limits()),
            DaemonMsg::Clipboard {
                pane: 7,
                text: "copied".into(),
            },
            DaemonMsg::Reply {
                id: 11,
                result: Ok(ReplyBody::Pane(8)),
            },
            DaemonMsg::Reply {
                id: 12,
                result: Err("no such pane".into()),
            },
            DaemonMsg::Bye {
                reason: "kill-server".into(),
            },
        ]
    }

    /// How many variants `T` has, from the list serde's derive hands to a deserializer.
    fn variants<T: DeserializeOwned>() -> usize {
        struct Count<'a>(&'a Cell<usize>);
        impl<'de> Deserializer<'de> for Count<'_> {
            type Error = de::value::Error;
            fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
                Err(de::Error::custom("not an enum"))
            }
            fn deserialize_enum<V: Visitor<'de>>(
                self,
                _: &str,
                names: &'static [&'static str],
                _: V,
            ) -> Result<V::Value, Self::Error> {
                self.0.set(names.len());
                Err(de::Error::custom("counted"))
            }
            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf option
                unit unit_struct newtype_struct seq tuple tuple_struct map struct identifier
                ignored_any
            }
        }
        let count = Cell::new(0);
        assert!(T::deserialize(Count(&count)).is_err());
        count.get()
    }

    /// Sends each sample through a frame and back, and fails when a variant has no sample: one
    /// added to an enum has to be added to its list here.
    pub fn every_variant_roundtrips<T>(samples: Vec<T>)
    where
        T: Serialize + DeserializeOwned + PartialEq + Debug,
    {
        let mut seen = BTreeSet::new();
        for sample in &samples {
            let mut wire = Vec::new();
            write_frame(&mut wire, sample).unwrap();
            let body = read_frame(&wire[..], FRAME_MAX).unwrap();
            assert_eq!(&decode::<T>(&body).unwrap(), sample);
            // The variant is the first thing in the body, in one byte up to 127.
            seen.insert(usize::from(body[0]));
        }
        let all: BTreeSet<usize> = (0..variants::<T>()).collect();
        assert!(!all.is_empty());
        assert_eq!(seen, all, "variants of {}", std::any::type_name::<T>());
    }

    #[test]
    fn every_message_roundtrips() {
        every_variant_roundtrips(client_messages());
        every_variant_roundtrips(requests());
        every_variant_roundtrips(inputs());
        every_variant_roundtrips(daemon_messages());
        every_variant_roundtrips(replies());
        every_variant_roundtrips(statuses());
    }

    #[test]
    fn an_unknown_variant_is_an_error() {
        // Zeros after it, which most variants would take for their fields.
        fn refused<T: DeserializeOwned>() -> bool {
            let mut body = [0; 64];
            body[0] = u8::try_from(variants::<T>()).unwrap();
            matches!(decode::<T>(&body), Err(FrameError::Decode(_)))
        }
        assert!(refused::<ClientMsg>());
        assert!(refused::<Request>());
        assert!(refused::<DaemonMsg>());
        assert!(refused::<ReplyBody>());
    }

    #[test]
    fn a_list_shorter_than_it_says_is_an_error() {
        // 2^62 elements announced, none sent. Room made for them would end the test process.
        let announced = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x3f];
        let refused = |variant: &[u8]| {
            let body = [variant, &announced].concat();
            assert!(
                matches!(
                    decode::<ClientMsg>(&body),
                    Err(FrameError::Decode(postcard::Error::DeserializeUnexpectedEnd))
                ),
                "{variant:?}"
            );
        };
        refused(&[0, 1]); // View: the panes
        refused(&[0, 1, 0]); // View: the offsets
        refused(&[2, 7]); // Paste: the text
        refused(&[3]); // Broadcast: the panes
        refused(&[5, 1, 0, 0, 0, 0]); // NewPane: the arguments
        refused(&[5, 1, 0, 0, 0, 0, 0]); // NewPane: the environment
        refused(&[5, 1, 2, 0, 0]); // Restart: the environment
        refused(&[5, 1, 5, 0, 0]); // LoadLayout: the environment
    }

    #[test]
    fn a_scroll_offset_finds_its_text_after_more_output() {
        let mut emu = Emulator::new(4, 20, 100);
        let print = |emu: &mut Emulator, lines: std::ops::Range<u32>| {
            lines.for_each(|n| emu.feed(format!("line {n}\r\n").as_bytes()));
        };
        print(&mut emu, 0..40);
        // What the user scrolled to, and the `View` that asks for it.
        let read = emu.frame(10).lines;
        let sent = ClientMsg::View {
            rev: 1,
            panes: vec![(7, 4, 20)],
            offsets: vec![(7, 10, emu.pushed())],
            ui: view(),
        };
        // The program goes on printing while it is on its way.
        print(&mut emu, 40..45);
        let ClientMsg::View { offsets, .. } = decode(&postcard::to_stdvec(&sent).unwrap()).unwrap() else {
            panic!("not a View");
        };
        let (_, offset, pushed) = offsets[0];
        let offset = offset as usize;
        assert_ne!(emu.frame(offset).lines, read, "the number alone is another text by now");
        let since = emu.pushed().saturating_sub(pushed) as usize;
        assert_eq!(emu.frame(offset + since).lines, read);
    }

    #[test]
    fn a_time_of_any_year_crosses() {
        // A session's times come from a transcript, which can say anything.
        for time in [DateTime::<Utc>::MIN_UTC, DateTime::<Utc>::MAX_UTC, at(0)] {
            let entry = LogEntryView {
                at: time,
                ..log_entry()
            };
            let mut wire = Vec::new();
            write_frame(&mut wire, &entry).unwrap();
            let body = read_frame(&wire[..], FRAME_MAX).unwrap();
            assert_eq!(decode::<LogEntryView>(&body).unwrap(), entry);
        }
    }
}
