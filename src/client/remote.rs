//! What a client knows of the daemon, made of the messages it was sent (spec §4.4).
//!
//! It holds stalldeck's own types: those of the wire stop here, but for the daemon's options, which
//! have no other, and for the answers to requests, which are handed on to who made them. It holds
//! nothing of how the deck shows all this (focus, modes, dialogs): that is the deck's.

use super::{End, Incoming};
use crate::command::CommandLine;
use crate::frame::{Frame, Row};
use crate::hub::{self, LOG_CAP, LedgerEntry, LogEntry, View, plain};
use crate::limits::{AgentLimits, LimitAgent, LimitsView, Shown};
use crate::model::{PaneReport, PaneState, Session, Snapshot, Status, pane_status};
use crate::proto::{
    ClientMsg, DaemonMsg, DaemonOpts, FrameMsg, PRE_WELCOME_MAX, PaneId, PaneMeta, ReplyBody, Request, StatsView,
};
use crate::stats::{self, Update};
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;

/// What the deck has to react to. Everything else is there to be read whenever it draws.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// The daemon has said what it is, and this is the view to start from.
    Attached(View),
    /// An alert that is news, and in the log by now: to be flashed and counted as unread.
    Alert(LogEntry),
    /// The terminal's bell is due.
    Bell,
    /// The program of `pane` asked to have `text` put on the clipboard.
    Clipboard { pane: PaneId, text: String },
    /// Where a search in `pane` is: the match counted from the newest, of how many.
    Found { pane: PaneId, at: u32, of: u32 },
    /// The text of what was selected in `pane`, and whether some of it is missing (see
    /// [`DaemonMsg::Copied`]).
    Copied { pane: PaneId, text: String, cut: bool },
    /// The daemon has dropped the marks that held the view of `pane`: its screen is another one.
    Unmarked(PaneId),
    /// The answer to a request made with [`Remote::request`], which comes once. The error is for the
    /// user to read.
    Reply { id: u32, result: Result<ReplyBody, String> },
    /// The picture of this pane is out of step: a [`ClientMsg::Resync`] is to be sent for it.
    Resync(PaneId),
    /// The connection is over. What the mirror holds stays as it was last.
    End(End),
}

/// The daemon as this client last heard of it.
pub struct Remote {
    /// In the order they are shown.
    pub panes: Vec<RemotePane>,
    /// The last poll. Its alerts and limits are empty: they come by themselves, as `log` and `limits`.
    pub update: Option<Update>,
    /// What each session cost, by `Session::key()`, closed panes included.
    pub ledger: BTreeMap<String, LedgerEntry>,
    /// The context warning level of each session, by `Session::key()`.
    pub ctx_levels: HashMap<String, u8>,
    /// The figures of the limits dock, as they were when the daemon sent them: a window can have ended
    /// since.
    pub limits: LimitsView,
    /// What the panes' own programs say of themselves, by pane.
    reports: HashMap<PaneId, PaneReport>,
    /// What the panes that run a command run, by pane.
    commands: HashMap<PaneId, CommandLine>,
    /// The alerts so far, oldest first, at most `LOG_CAP`.
    pub log: VecDeque<LogEntry>,
    /// What the daemon was started with; `None` until it has said so, as the first thing.
    pub options: Option<DaemonOpts>,
    /// The minor of the protocol the daemon speaks (see [`crate::client::Link::minor`]).
    pub minor: u16,
    /// Whether the daemon can tie a pane to its session at all; when it cannot, no card ever gets session
    /// data. Taken to be so until the daemon says it is not.
    pub process_data: bool,
    /// Where the daemon saves layouts; `None` when it has nowhere to.
    pub layouts_dir: Option<PathBuf>,
    /// The requests that have no answer yet.
    asked: HashSet<u32>,
    last_asked: u32,
}

/// A pane as this client has it.
#[derive(Debug, Clone, PartialEq)]
pub struct RemotePane {
    /// How much history it has is brought up to date with each picture.
    pub state: PaneState,
    /// `None` until this client has shown the pane. It stays when the pane is not shown any more: the
    /// daemon knows what it has sent, and goes on from there.
    pub picture: Option<Picture>,
    /// A whole picture has been asked for and has not come yet.
    resyncing: bool,
}

/// The screen of a pane, whole, as the last frame left it.
#[derive(Debug, Clone, PartialEq)]
pub struct Picture {
    pub frame: Frame,
    /// How many rows back it is, for the note on the border: only the daemon knows where a view is.
    pub offset: u32,
    /// Whether another client gave the pane its size.
    pub others_size: bool,
    /// The number of the last frame.
    seq: u64,
}

impl Default for Remote {
    fn default() -> Remote {
        Remote::new()
    }
}

impl Remote {
    /// Of a daemon that has said nothing yet.
    pub fn new() -> Remote {
        Remote {
            panes: Vec::new(),
            update: None,
            ledger: BTreeMap::new(),
            ctx_levels: HashMap::new(),
            limits: LimitsView::default(),
            reports: HashMap::new(),
            commands: HashMap::new(),
            log: VecDeque::new(),
            options: None,
            minor: 0,
            process_data: true,
            layouts_dir: None,
            asked: HashSet::new(),
            last_asked: 0,
        }
    }

    /// Takes what came over the link. Returns what the deck has to do about it.
    pub fn take(&mut self, incoming: Incoming) -> Option<Effect> {
        match incoming {
            Incoming::Msg(msg) => self.apply(msg),
            // What could not be read may be the whole picture that was asked for: it is asked again.
            Incoming::BrokenFrame(pane) => self.pane_mut(pane)?.resync_again(),
            Incoming::End(end) => Some(Effect::End(end)),
        }
    }

    pub fn apply(&mut self, msg: DaemonMsg) -> Option<Effect> {
        match msg {
            DaemonMsg::Panes(panes) => self.list(panes),
            DaemonMsg::Frame(frame) => {
                let full = frame.full;
                let pane = self.pane_mut(frame.pane)?;
                if !pane.draw(frame) {
                    // A whole picture that cannot be used is answered with another ask: the daemon
                    // keeps no record of what arrived, and one lost ask would freeze the pane.
                    return if full { pane.resync_again() } else { pane.resync() };
                }
            }
            DaemonMsg::Options(options) => self.options = Some(options),
            DaemonMsg::Attached {
                ui,
                log,
                process_data,
                layouts_dir,
            } => {
                log.into_iter().for_each(|entry| self.keep(entry.into()));
                self.process_data = process_data;
                self.layouts_dir = layouts_dir.map(PathBuf::from);
                return Some(Effect::Attached(ui.into()));
            }
            DaemonMsg::Stats(stats) => self.count(stats),
            DaemonMsg::Alert(entry) => {
                let entry = LogEntry::from(entry);
                self.keep(entry.clone());
                return Some(Effect::Alert(entry));
            }
            DaemonMsg::Bell => return Some(Effect::Bell),
            DaemonMsg::Limits(limits) => self.limits = limits.into(),
            DaemonMsg::Reports(all) => {
                self.reports = all.into_iter().map(|view| (view.pane, view.into())).collect();
            }
            DaemonMsg::Commands(all) => {
                let runs = |view: crate::proto::PaneCommandView| {
                    let line = CommandLine {
                        argv: view.argv,
                        agent: view.agent,
                    };
                    (view.pane, line)
                };
                self.commands = all.into_iter().map(runs).collect();
            }
            DaemonMsg::Clipboard { pane, text } => return Some(Effect::Clipboard { pane, text }),
            DaemonMsg::Found { pane, at, of } => return Some(Effect::Found { pane, at, of }),
            DaemonMsg::Copied { pane, text, cut } => return Some(Effect::Copied { pane, text, cut }),
            DaemonMsg::Unmarked { pane } => return Some(Effect::Unmarked(pane)),
            DaemonMsg::Reply { id, result } => {
                // The error is read on a terminal, as the reasons of a refusal and a goodbye are.
                let result = result.map_err(|e| plain(&e, PRE_WELCOME_MAX));
                return self.asked.remove(&id).then_some(Effect::Reply { id, result });
            }
            DaemonMsg::Bye { reason } => return Some(Effect::End(End::Bye(reason))),
        }
        None
    }

    /// The message that asks the daemon for `req`, and the number its answer will have.
    pub fn request(&mut self, req: Request) -> (u32, ClientMsg) {
        self.last_asked = self.last_asked.wrapping_add(1);
        let id = self.last_asked;
        self.asked.insert(id);
        (id, ClientMsg::Req { id, req })
    }

    /// What pane `id` runs, when it is a command.
    pub fn command(&self, id: PaneId) -> Option<&CommandLine> {
        self.commands.get(&id)
    }

    pub fn pane(&self, id: PaneId) -> Option<&RemotePane> {
        self.panes.iter().find(|p| p.state.id == id)
    }

    fn pane_mut(&mut self, id: PaneId) -> Option<&mut RemotePane> {
        self.panes.iter_mut().find(|p| p.state.id == id)
    }

    /// Takes a new list of panes. Those that are still there keep their picture.
    fn list(&mut self, panes: Vec<PaneMeta>) {
        let mut had: HashMap<PaneId, RemotePane> = std::mem::take(&mut self.panes)
            .into_iter()
            .map(|pane| (pane.state.id, pane))
            .collect();
        self.panes = panes
            .into_iter()
            .map(|meta| match had.remove(&meta.id) {
                Some(pane) => RemotePane {
                    state: meta.into(),
                    ..pane
                },
                None => RemotePane {
                    state: meta.into(),
                    picture: None,
                    resyncing: false,
                },
            })
            .collect();
    }

    fn count(&mut self, stats: StatsView) {
        self.ledger = stats.ledger.into_iter().map(|(key, e)| (key, e.into())).collect();
        self.ctx_levels = stats.levels.into_iter().collect();
        self.update = Some(Update {
            snapshot: Snapshot {
                at: stats.at,
                sessions: stats.sessions.into_iter().map(Session::from).collect(),
            },
            links: stats.links.into_iter().map(|(pane, i)| (pane, i as usize)).collect(),
            alerts: Vec::new(),
            limits: Vec::new(),
        });
    }

    /// Puts an alert in the log, as `Hub::alert` does.
    pub(crate) fn keep(&mut self, entry: LogEntry) {
        if self.log.len() == LOG_CAP {
            self.log.pop_front();
        }
        self.log.push_back(entry);
    }

    /// The log entry `sel` places from the newest, as the log dialog lists them.
    pub fn log_entry(&self, sel: usize) -> Option<&LogEntry> {
        self.log.len().checked_sub(sel + 1).and_then(|i| self.log.get(i))
    }

    /// The agents the limits dock names, in its order: those with a pane open, which a daemon of an earlier
    /// protocol does not all list, and those the daemon sent figures of.
    pub fn limit_agents(&self) -> Vec<LimitAgent> {
        let panes = self.panes.iter().filter_map(|p| LimitAgent::of(p.state.kind));
        let sent = self.limits.agents.iter().map(|a| a.agent);
        panes.chain(sent).collect::<BTreeSet<_>>().into_iter().collect()
    }

    /// The figures of the limits dock at `now`: without those of a window that has ended since the daemon
    /// sent them. It sends new ones only when it looks at them again.
    pub fn limits_at(&self, now: DateTime<Utc>) -> LimitsView {
        let holds = |shown: Option<Shown>| shown.filter(|s| s.resets_at.is_none_or(|at| at > now));
        let agent = |a: &AgentLimits| AgentLimits {
            agent: a.agent,
            five_hour: holds(a.five_hour),
            weekly: holds(a.weekly),
            quota: holds(a.quota),
            daily: holds(a.daily),
        };
        let sent = |of: LimitAgent| self.limits.agents.iter().find(|a| a.agent == of);
        let nothing = |of: LimitAgent| AgentLimits {
            agent: of,
            five_hour: None,
            weekly: None,
            quota: None,
            daily: None,
        };
        LimitsView {
            agents: self
                .limit_agents()
                .into_iter()
                .map(|of| sent(of).map_or_else(|| nothing(of), agent))
                .collect(),
        }
    }

    /// The session that pane `pane` is linked to, as of the last poll.
    pub fn session(&self, pane: PaneId) -> Option<&Session> {
        self.update.as_ref()?.session(pane)
    }

    /// The context warning level of `s` as of the last poll (0, 1 or 2).
    pub fn ctx_level(&self, s: &Session) -> u8 {
        self.ctx_levels.get(&s.key).copied().unwrap_or(0)
    }

    /// What the program of pane `pane` says of itself.
    pub fn report(&self, pane: PaneId) -> Option<&PaneReport> {
        self.reports.get(&pane)
    }

    /// What pane `pane` is doing, as far as it is told: by its program, or by the files of its session.
    pub fn status(&self, pane: PaneId, busy: Option<bool>) -> Option<&Status> {
        let reported = self.report(pane).and_then(|r| r.status.as_ref());
        let read = self.session(pane).map(|s| &s.status);
        pane_status(reported, read, busy, false)
    }

    /// How many panes have an agent that needs a person.
    pub fn needs_you(&self) -> usize {
        let asks = |p: &&RemotePane| matches!(self.status(p.state.id, None), Some(Status::NeedsYou { .. }));
        self.panes.iter().filter(asks).count()
    }

    /// Panes whose agent waits, for `app::next_waiting`: place, rank, since when (see
    /// [`Status::waits`]).
    pub fn waiting(&self) -> Vec<(usize, u8, Option<DateTime<Utc>>)> {
        let waits = |(i, pane): (usize, &RemotePane)| {
            let (rank, since) = self.status(pane.state.id, None)?.waits()?;
            Some((i, rank, since))
        };
        self.panes.iter().enumerate().filter_map(waits).collect()
    }

    /// Directories worth offering for a new pane (see [`stats::recent_dirs`]).
    pub fn recent_dirs(&self) -> Vec<PathBuf> {
        let panes = self.panes.iter().map(|p| &p.state);
        stats::recent_dirs(
            panes.map(|p| (p.id, p.cwd.as_path(), p.spawned_at)),
            self.update.as_ref(),
        )
    }

    /// The ledger's entries in the order their sessions were first seen.
    pub fn ledger_rows(&self) -> Vec<&LedgerEntry> {
        hub::rows(&self.ledger)
    }

    /// Cost and tokens of every session of this daemon, closed panes included. The cost leaves out
    /// sessions whose model has no known price.
    pub fn totals(&self) -> (f64, u64) {
        hub::totals(&self.ledger)
    }

    /// The ledger as text (see [`hub::summary`]).
    pub fn summary(&self) -> Vec<String> {
        hub::summary(&self.ledger)
    }
}

impl RemotePane {
    /// Puts `msg` over the picture there is, or in its place when it is a full one. Returns whether it
    /// could: a frame is taken whole or not at all, so what is on the screen is always a picture the
    /// pane really had.
    fn draw(&mut self, msg: FrameMsg) -> bool {
        let fits = |(y, row): &(u16, Row)| *y < msg.rows && row.fits(msg.cols);
        if !msg.lines.iter().all(fits) {
            return false;
        }
        let lines = if msg.full {
            let mut lines = vec![None; usize::from(msg.rows)];
            for (y, row) in msg.lines {
                lines[usize::from(y)] = Some(row);
            }
            // With a row missing it is not full.
            let Some(lines) = lines.into_iter().collect() else {
                return false;
            };
            self.resyncing = false;
            lines
        } else {
            let follows = |had: &&mut Picture| {
                msg.seq.checked_sub(1) == Some(had.seq) && (msg.rows, msg.cols) == (had.frame.rows, had.frame.cols)
            };
            let Some(had) = self.picture.as_mut().filter(follows) else {
                return false;
            };
            let mut lines = std::mem::take(&mut had.frame.lines);
            for (y, row) in msg.lines {
                lines[usize::from(y)] = row;
            }
            lines
        };
        self.state.history = msg.history;
        self.picture = Some(Picture {
            frame: Frame {
                rows: msg.rows,
                cols: msg.cols,
                lines,
                cursor: msg.cursor.filter(|&(y, x)| y < msg.rows && x < msg.cols),
            },
            offset: msg.offset,
            others_size: msg.others_size,
            seq: msg.seq,
        });
        true
    }

    /// Asks for a whole picture, once until it comes: those that were on their way build on the one that
    /// is missing too, and there can be many.
    fn resync(&mut self) -> Option<Effect> {
        let asked = std::mem::replace(&mut self.resyncing, true);
        (!asked).then_some(Effect::Resync(self.state.id))
    }

    /// A whole picture that cannot be used, or that could not be read at all, may be the answer to
    /// the ask that is waiting: the wait ends and another one goes out.
    fn resync_again(&mut self) -> Option<Effect> {
        self.resyncing = false;
        self.resync()
    }
}
