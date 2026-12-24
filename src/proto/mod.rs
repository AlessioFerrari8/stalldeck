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

pub use frame::{FRAME_MAX, FrameError, PRE_WELCOME_MAX, decode, encoded_len, read_frame, write_frame};
pub use handshake::{
    COMMAND_MINOR, Depth, HandshakeAnswer, Hello, LIMITS_MINOR, MARK_MINOR, MOVE_MINOR, PROTO_MAJOR, PROTO_MINOR,
    REPORT_MINOR, TermCaps, UNMARKED_MINOR, WHEEL_MINOR, check_hello, decode_hello_prefix,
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
    /// What this client shows. Sent when any of it changes.
    View {
        /// Each pane on the screen, with the rows and columns it has there.
        panes: Vec<(PaneId, u16, u16)>,
        ui: UiState,
    },
    /// Moves this client's view of a pane by some rows. A step and not a place: how far up a view
    /// is counts back from a screen that moves, so a number worked out here would be about an
    /// older screen when it arrives. The daemon alone keeps it, and [`FrameMsg::offset`] has it.
    /// A pane the daemon does not know is ignored.
    Scroll {
        pane: PaneId,
        /// Up into the history when positive, down towards the live screen when negative. It is
        /// added to where the view is, saturating, and the sum is cut to the history there is:
        /// `i32::MAX` is the oldest row, `i32::MIN` the live screen. On a pane whose program has
        /// exited, `i32::MIN` also stands for typing: the pane takes the size this client shows it at.
        by: i32,
    },
    /// Takes this client's view of the pane back to the live screen, as typing does: the client
    /// sends no `Scroll` for it.
    Key { pane: PaneId, key: WireKey },
    /// Takes this client's view of the pane back to the live screen, as `Key` does.
    Paste { pane: PaneId, text: String },
    /// One input for several panes (spec §8.1). `confirm` is the token the daemon gave when the
    /// user confirmed that set of panes.
    Broadcast {
        panes: Vec<PaneId>,
        input: Input,
        confirm: u64,
    },
    /// Send this pane's next frame whole.
    Resync { pane: PaneId },
    /// A command. The daemon answers with a [`DaemonMsg::Reply`] of the same `id`, which the
    /// client chooses.
    Req { id: u32, req: Request },
    /// The client is leaving, and the panes stay.
    Detach,
    /// A notch of the mouse wheel over a pane, at a cell of its screen (from 0). The daemon alone knows what the
    /// program has asked for: it types the wheel to one that wants to hear of the mouse or has the whole screen to
    /// itself, and moves this client's view through the history otherwise. Since [`WHEEL_MINOR`].
    Wheel { pane: PaneId, up: bool, row: u16, col: u16 },
    /// Whether the client is before its user: `false` once its window has lost the focus. Until it says so it is
    /// taken to be. Since [`REPORT_MINOR`].
    Looking(bool),
    /// What this client does with its marks in a pane: a search in its text. The daemon keeps them, alone having
    /// the text of the history, and paints them into this client's frames. Since [`MARK_MINOR`].
    Mark { pane: PaneId, op: MarkOp },
}

/// What [`ClientMsg::Mark`] asks for. [`MarkOp::Find`], [`MarkOp::Cursor`] and [`MarkOp::Press`] begin marks;
/// the others go on with those there are, and do nothing when there are none. New ones go at the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarkOp {
    /// Goes to the next match of `pattern` that is older than the one before, or newer. Answered with
    /// [`DaemonMsg::Found`].
    Find { pattern: String, older: bool },
    /// Takes the marks away. A view that they held goes back to the live screen.
    Clear,
    /// Puts a cursor in the text, to select with the keys: on the match of a search, else on the program's
    /// cursor, else at the bottom of the view.
    Cursor,
    /// Moves that cursor, and the view with it.
    Move(Motion),
    /// Starts to select from the cursor, by cells or by whole lines. Asked again it stops.
    Select { lines: bool },
    /// Stops selecting; the cursor stays.
    Unselect,
    /// Starts to select with the mouse at a cell of the view.
    Press { row: u16, col: u16, unit: PickUnit },
    /// The mouse is at this cell now. A row outside the view moves it that far.
    Drag { row: i32, col: u16 },
    /// Asks for what is selected, or with nothing selected for the line of the cursor. Answered with
    /// [`DaemonMsg::Copied`]. What the mouse selected stays marked, and the view is no longer held.
    Copy,
}

/// Where the cursor of [`MarkOp::Move`] goes. New ones go at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Motion {
    Left,
    Right,
    Up,
    Down,
    PageUp,
    PageDown,
    Top,
    Bottom,
    LineStart,
    LineEnd,
    WordNext,
    WordBack,
}

/// What the mouse selects at once. New ones go at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PickUnit {
    Cell,
    Word,
    Line,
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
        /// The variables of the client that the program is to have, as names and values. The daemon
        /// takes only those that [`crate::platform::client_env`] gives. One of that list which is not
        /// here is not in the program's environment either, unless nothing is here at all: then the
        /// daemon's own stay.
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
    KillServer,
    /// Which programs a daemon that died has left running. Answered with [`ReplyBody::Leftovers`].
    Leftovers,
    /// Ends these of them, at once. Answered with [`ReplyBody::LeftoversEnded`].
    EndLeftovers {
        pids: Vec<u32>,
    },
    /// Starts a pane that runs `argv`, a program and its arguments. Answered with [`ReplyBody::Pane`].
    /// Since [`COMMAND_MINOR`], like the next.
    NewCommand {
        cwd: String,
        argv: Vec<String>,
        /// The custom agent it is, for one of the client's configuration.
        agent: Option<String>,
        name: Option<String>,
        /// As in `NewPane`.
        env: Vec<(String, String)>,
        size: (u16, u16),
    },
    /// As `LoadLayout`, after its [`ReplyBody::Confirm`]: the user has read `commands` and wants them run. A
    /// layout that has other ones by now is refused.
    LoadConfirmed {
        name: String,
        resume: bool,
        env: Vec<(String, String)>,
        size: (u16, u16),
        commands: Vec<LayoutCommandView>,
    },
    /// Changes places with the pane above it in the list, or with `up` false the one below. Nothing happens at
    /// the end of the list. Since [`MOVE_MINOR`].
    Move {
        pane: PaneId,
        up: bool,
    },
}

/// A command that a saved layout would run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutCommandView {
    pub cwd: String,
    pub argv: Vec<String>,
    pub agent: Option<String>,
    pub name: Option<String>,
}

/// The command a pane runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneCommandView {
    pub pane: PaneId,
    pub argv: Vec<String>,
    pub agent: Option<String>,
}

/// What a request that went well answers. New ones go at the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplyBody {
    Done,
    /// The pane that was started.
    Pane(PaneId),
    /// The file that was written.
    Saved(String),
    /// The view saved with the layout. A pane that could not be started is an alert.
    Loaded {
        ui: UiState,
    },
    /// Those that still run. Empty when there are none.
    Leftovers(Vec<Leftover>),
    /// What came of each pid that was asked for, in that order.
    LeftoversEnded(Vec<(u32, WireLeftoverEnd)>),
    /// The layout runs these commands of its own, and nothing of it is opened until a
    /// [`Request::LoadConfirmed`] says that the user has read them. Only to a client of [`COMMAND_MINOR`].
    Confirm(Vec<LayoutCommandView>),
}

/// A program that a daemon which died has left running.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Leftover {
    pub pid: u32,
    /// What it runs now, for the user to recognise. It can have started another program since.
    pub command: String,
}

/// What came of the wish to end a [`Leftover`]. See [`crate::kept::LeftoverEnd`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireLeftoverEnd {
    Ended,
    Gone,
    Recycled,
    Refused,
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
    /// Every pane whose program says itself what it does (spec §3.4): the whole list, which replaces the one
    /// before. A status here beats the one of the pane's session. Since [`REPORT_MINOR`].
    Reports(Vec<PaneReportView>),
    /// The answer to a [`MarkOp::Find`]: the match the view is at, counted from the newest (1), of how many.
    /// Both 0 when there is none. Since [`MARK_MINOR`].
    Found {
        pane: PaneId,
        at: u32,
        of: u32,
    },
    /// The answer to a [`MarkOp::Copy`]: the text, wrapped lines joined, and whether some of the selection is not
    /// in it, since it was too long or its first lines have left the history.
    /// Since [`MARK_MINOR`].
    Copied {
        pane: PaneId,
        text: String,
        cut: bool,
    },
    /// The daemon has dropped the marks that held this client's view of `pane`, whose screen is another one: it
    /// was resized, or its program changed screens. Since [`UNMARKED_MINOR`].
    Unmarked {
        pane: PaneId,
    },
    /// Every pane that runs a command: the whole list, which replaces the one before. Since [`COMMAND_MINOR`].
    Commands(Vec<PaneCommandView>),
}

/// What a pane's program says of itself, see [`crate::model::PaneReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaneReportView {
    pub pane: PaneId,
    /// `None` when it says nothing of what it does.
    pub status: Option<StatusView>,
    pub failed: bool,
    /// It has finished a piece of work that nobody has looked at.
    pub finished: bool,
}

/// The variant of [`DaemonMsg::Frame`] in a body.
const FRAME: u32 = 1;

/// The variant of [`DaemonMsg::Limits`] in a body.
const LIMITS: u32 = 7;

/// The variant of [`DaemonMsg::Reports`] in a body.
const REPORTS: u32 = 11;

/// Whether a body which does not decode was the reports: a later daemon can name a status that is not known
/// here, and what is read of the sessions is better than no deck.
pub fn is_reports(body: &[u8]) -> bool {
    decode(body).is_ok_and(|variant: u32| variant == REPORTS)
}

/// Whether a body which does not decode was the limits: a later daemon can name an agent or a window that
/// is not known here, and no figure is better than no deck.
pub fn is_limits(body: &[u8]) -> bool {
    decode(body).is_ok_and(|variant: u32| variant == LIMITS)
}

/// The pane that a body which does not decode was a picture of, or `None` when it was another message.
/// A picture can be asked for again ([`ClientMsg::Resync`]), while nothing makes up for the others.
pub fn frame_pane(body: &[u8]) -> Option<PaneId> {
    // `pane` comes first in a `FrameMsg`.
    let (variant, pane): (u32, PaneId) = decode(body).ok()?;
    (variant == FRAME).then_some(pane)
}

/// The daemon's start-up options, for a client to compare with its own flags (spec §4.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonOpts {
    /// Where it reads the agents' data, as `--home` would name it: the flag's folder, else its own home. `None`
    /// when no `--home` could say it.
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
    /// The size of the screen.
    pub rows: u16,
    pub cols: u16,
    /// Whether another client gave the pane that size, so that this one may have to clip or pad
    /// the picture and says so (spec §4.4 "Several clients"). The daemon knows whose size it is: a
    /// client that compared sizes by itself would show the note for a moment at each resize of
    /// its own.
    pub others_size: bool,
    /// Whether `lines` has every row, in place of those that changed.
    pub full: bool,
    /// Rows with their place, counted from the top.
    pub lines: Vec<(u16, Row)>,
    /// Where the cursor is, as (row, column), when it is shown.
    pub cursor: Option<(u16, u16)>,
    /// Rows of history above the live screen.
    pub history: u32,
    /// How many rows back this picture is, for the note on the pane's border and for nothing
    /// else: the client keeps no offset of its own, and scrolls with [`ClientMsg::Scroll`].
    pub offset: u32,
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
    /// Whether it has printed just now, for a kind that has no session to say so; `None` for the others.
    pub busy: Option<bool>,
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

impl LimitsView {
    /// The view for a client of protocol 2.`minor`, without what was added since: one variant that it
    /// cannot read would end its connection.
    pub fn for_minor(&self, minor: u16) -> LimitsView {
        let known = self.agents.iter().filter(|a| a.agent.since() <= minor);
        let agents = known.map(|a| AgentLimitsView {
            agent: a.agent,
            windows: a.windows.iter().filter(|(w, _)| w.since() <= minor).copied().collect(),
        });
        LimitsView {
            agents: agents.collect(),
        }
    }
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
    Agy,
    Opencode,
    Shell,
    /// A command that is none of the others, or a custom agent; see [`DaemonMsg::Commands`]. Since
    /// [`COMMAND_MINOR`]: an older client is told of a shell.
    Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireAgent {
    Claude,
    Codex,
    Gemini,
    Agy,
    Opencode,
}

impl WireAgent {
    /// The minor that added it.
    fn since(self) -> u16 {
        match self {
            WireAgent::Claude | WireAgent::Codex | WireAgent::Gemini => 0,
            WireAgent::Agy | WireAgent::Opencode => LIMITS_MINOR,
        }
    }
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
    Daily,
}

impl WireWindow {
    /// The minor that added it.
    fn since(self) -> u16 {
        match self {
            WireWindow::FiveHour | WireWindow::Weekly | WireWindow::Quota => 0,
            WireWindow::Daily => LIMITS_MINOR,
        }
    }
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
            busy: Some(true),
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

    /// The limits as protocol 2.1 has them, for what a client of that version makes of a newer daemon's
    /// message. Frozen: these are not to follow the types above.
    pub mod of_2_1 {
        use super::super::ShownView;
        use serde::Deserialize;

        #[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
        pub enum Agent {
            Claude,
            Codex,
            Gemini,
        }

        #[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
        pub enum Window {
            FiveHour,
            Weekly,
            Quota,
        }

        #[derive(Debug, Deserialize)]
        pub struct AgentLimits {
            pub agent: Agent,
            pub windows: Vec<(Window, ShownView)>,
        }

        /// The body of a `DaemonMsg::Limits`: the variant's number, then the view.
        #[derive(Debug, Deserialize)]
        pub struct Limits {
            pub variant: u32,
            pub agents: Vec<AgentLimits>,
        }
    }

    /// Every agent with every window.
    fn all_limits() -> LimitsView {
        let shown = ShownView {
            used_pct: 12.0,
            resets_at: None,
            source: WireSource::Screen,
            observed_at: at(1),
        };
        let windows = [
            WireWindow::FiveHour,
            WireWindow::Daily,
            WireWindow::Weekly,
            WireWindow::Quota,
        ];
        let agents = [
            WireAgent::Claude,
            WireAgent::Agy,
            WireAgent::Codex,
            WireAgent::Gemini,
            WireAgent::Opencode,
        ];
        LimitsView {
            agents: agents
                .into_iter()
                .map(|agent| AgentLimitsView {
                    agent,
                    windows: windows.map(|window| (window, shown)).to_vec(),
                })
                .collect(),
        }
    }

    #[test]
    fn a_client_of_2_1_is_sent_only_what_it_can_read() {
        let mut wire = Vec::new();
        write_frame(&mut wire, &DaemonMsg::Limits(all_limits().for_minor(1))).unwrap();
        let body = read_frame(&wire[..], FRAME_MAX).unwrap();
        let read: of_2_1::Limits = decode(&body).unwrap();
        assert_eq!(read.variant, 7);
        let agents: Vec<_> = read.agents.iter().map(|a| a.agent).collect();
        use of_2_1::{Agent, Window};
        assert_eq!(agents, [Agent::Claude, Agent::Codex, Agent::Gemini]);
        for agent in &read.agents {
            let windows: Vec<_> = agent.windows.iter().map(|(w, _)| *w).collect();
            assert_eq!(windows, [Window::FiveHour, Window::Weekly, Window::Quota]);
        }
        // Whoever knows them gets them all, a newer one too.
        assert_eq!(all_limits().for_minor(LIMITS_MINOR), all_limits());
        assert_eq!(all_limits().for_minor(LIMITS_MINOR + 1), all_limits());
    }

    #[test]
    fn limits_that_cannot_be_read_are_known_for_what_they_are() {
        for msg in daemon_messages() {
            let mut wire = Vec::new();
            write_frame(&mut wire, &msg).unwrap();
            let body = read_frame(&wire[..], FRAME_MAX).unwrap();
            assert_eq!(is_limits(&body), matches!(msg, DaemonMsg::Limits(_)), "{msg:?}");
            assert_eq!(is_reports(&body), matches!(msg, DaemonMsg::Reports(_)), "{msg:?}");
        }
        // An agent of a later version: the message does not decode, and still says what it is.
        assert!(decode::<DaemonMsg>(&[7, 1, 99, 0]).is_err());
        assert!(is_limits(&[7, 1, 99, 0]));
        assert!(!is_limits(&[]));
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
            others_size: true,
            full: false,
            lines: vec![(3, row), (9, Row::default())],
            cursor: Some((3, 2)),
            history: 5000,
            offset: 120,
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
            Request::KillServer,
            Request::Leftovers,
            Request::EndLeftovers {
                pids: vec![4242, u32::MAX],
            },
            Request::NewCommand {
                cwd: "/work".into(),
                argv: vec!["npm".into(), "run".into(), "dev".into()],
                agent: Some("aider".into()),
                name: None,
                env: vec![],
                size: (30, 100),
            },
            Request::LoadConfirmed {
                name: "work".into(),
                resume: false,
                env: vec![],
                size: (30, 100),
                commands: vec![layout_command()],
            },
            Request::Move { pane: 7, up: true },
        ]
    }

    fn inputs() -> Vec<Input> {
        vec![Input::Key(key()), Input::Paste("a\nb".into())]
    }

    fn client_messages() -> Vec<ClientMsg> {
        vec![
            ClientMsg::View {
                panes: vec![(7, 24, 80), (u64::MAX, 2, 1000)],
                ui: view(),
            },
            ClientMsg::Scroll { pane: 7, by: i32::MAX },
            ClientMsg::Scroll { pane: 7, by: i32::MIN },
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
            ClientMsg::Wheel {
                pane: 7,
                up: true,
                row: 23,
                col: u16::MAX,
            },
            ClientMsg::Looking(false),
            ClientMsg::Mark {
                pane: 7,
                op: MarkOp::Clear,
            },
        ]
    }

    fn mark_ops() -> Vec<MarkOp> {
        vec![
            MarkOp::Find {
                pattern: "erròr .*".into(),
                older: true,
            },
            MarkOp::Clear,
            MarkOp::Cursor,
            MarkOp::Move(Motion::WordBack),
            MarkOp::Select { lines: true },
            MarkOp::Unselect,
            MarkOp::Press {
                row: 3,
                col: 79,
                unit: PickUnit::Word,
            },
            MarkOp::Drag { row: -4, col: 0 },
            MarkOp::Copy,
        ]
    }

    fn layout_command() -> LayoutCommandView {
        LayoutCommandView {
            cwd: "/work".into(),
            argv: vec!["sh".into(), "-c".into(), "make".into()],
            agent: None,
            name: Some("build".into()),
        }
    }

    fn replies() -> Vec<ReplyBody> {
        vec![
            ReplyBody::Done,
            ReplyBody::Pane(8),
            ReplyBody::Saved("/c/stalldeck/layouts/work.json".into()),
            ReplyBody::Loaded { ui: view() },
            ReplyBody::Leftovers(vec![Leftover {
                pid: 4242,
                command: "claude --resume abc".into(),
            }]),
            ReplyBody::LeftoversEnded(vec![(4242, WireLeftoverEnd::Ended), (4243, WireLeftoverEnd::Recycled)]),
            ReplyBody::Confirm(vec![layout_command()]),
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
            DaemonMsg::Reports(vec![PaneReportView {
                pane: 7,
                status: Some(StatusView::Working { quiet_secs: 0 }),
                failed: false,
                finished: true,
            }]),
            DaemonMsg::Found {
                pane: 7,
                at: 1,
                of: u32::MAX,
            },
            DaemonMsg::Copied {
                pane: 7,
                text: "two\nlines".into(),
                cut: true,
            },
            DaemonMsg::Unmarked { pane: 7 },
            DaemonMsg::Commands(vec![PaneCommandView {
                pane: 7,
                argv: vec!["npm".into()],
                agent: None,
            }]),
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
        every_variant_roundtrips(mark_ops());
    }

    #[test]
    fn a_broken_picture_says_of_which_pane_it_is() {
        for msg in daemon_messages() {
            let mut wire = Vec::new();
            write_frame(&mut wire, &msg).unwrap();
            let body = read_frame(&wire[..], FRAME_MAX).unwrap();
            let pane = match &msg {
                DaemonMsg::Frame(frame) => Some(frame.pane),
                _ => None,
            };
            assert_eq!(frame_pane(&body), pane, "{msg:?}");
        }
        let broken = [1, 0xac, 2, 0xff];
        assert!(decode::<DaemonMsg>(&broken).is_err());
        assert_eq!(frame_pane(&broken), Some(300));
        assert_eq!(frame_pane(&[1]), None, "it does not even say that");
        assert_eq!(frame_pane(&[]), None);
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
        refused(&[0]); // View: the panes
        refused(&[3, 7]); // Paste: the text
        refused(&[4]); // Broadcast: the panes
        refused(&[6, 1, 0, 0, 0, 0]); // NewPane: the arguments
        refused(&[6, 1, 0, 0, 0, 0, 0]); // NewPane: the environment
        refused(&[6, 1, 2, 0, 0]); // Restart: the environment
        refused(&[6, 1, 5, 0, 0]); // LoadLayout: the environment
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
