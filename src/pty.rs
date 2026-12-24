//! One agent running in a pseudo-terminal, with its screen kept up to date by an [`Emulator`]. How its
//! program ends is in [`crate::program`].

use crate::claims::Claims;
use crate::command::CommandLine;
use crate::emu::{Emulator, Modes, News};
use crate::model::{Agent, PaneState};
use crate::platform::{self, End};
use crate::program::{Endings, GRACE, Program};
use crate::runtime::PANE_OF;
use crate::screen::Screen;
use crate::wake::{Wake, lock};
use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::ffi::OsString;
use std::io::{ErrorKind, Read, Write};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// Lines of history a pane keeps when `--history` is not given. At 200 columns a full history
/// of this size takes about 24 MB, since every cell is 24 bytes.
pub const DEFAULT_HISTORY: usize = 5000;

/// How long an exit code is asked for once a program has hung up, before the pane shows as exited without one.
/// The system knows it a moment later, unless what hung up was not the end of the program (spec §4.3).
const CODE_WITHIN: Duration = Duration::from_secs(1);

/// How long after its last output a pane still counts as working: longer than the pauses of a spinner or of an
/// answer that comes in pieces.
pub const BUSY_FOR: Duration = Duration::from_secs(2);

/// What describes the terminal or multiplexer the daemon was started in. A pane is neither, and a
/// program that believes it is would act on that one: `tmux` typed in a pane would drive the
/// session outside, or fail once it is gone.
const TERMINAL_VARS: [&str; 17] = [
    "TMUX",
    "TMUX_PANE",
    "STY",
    "WINDOW",
    "ZELLIJ",
    "ZELLIJ_PANE_ID",
    "ZELLIJ_SESSION_NAME",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "VTE_VERSION",
    "KITTY_WINDOW_ID",
    "KITTY_PID",
    "WEZTERM_PANE",
    "WT_SESSION",
    "WINDOWID",
    "LINES",
    "COLUMNS",
];

/// The longest session id that is taken for one. Those of the agents are UUIDs, of 36 characters.
const SESSION_MAX: usize = 128;

/// Whether `id` looks like a session id: ASCII letters, digits, `.`, `_` and `-`, the first of them a letter
/// or a digit. It comes from a layout or from a log, which can hold anything, and it goes on the command line
/// of an agent: a word there that starts with `-` is an option, and an option can run commands. A
/// [placeholder](is_placeholder_id) is none either.
pub fn is_session_id(id: &str) -> bool {
    !is_placeholder_id(id)
        && id.len() <= SESSION_MAX
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// Whether `id` is `pid-<N>`, under which stalltop lists a Codex or Gemini process whose log it has not
/// found: the agent knows no session of that name, so none can be resumed or charged by it.
pub fn is_placeholder_id(id: &str) -> bool {
    id.strip_prefix("pid-")
        .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
}

/// What runs inside a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Claude,
    Gemini,
    Codex,
    Agy,
    Opencode,
    Shell,
    /// Any other command, a custom agent included: what it runs is the pane's [`CommandLine`].
    Command,
}

impl Kind {
    /// The kinds that are built in, which have a key of their own and are started by their name alone.
    pub const ALL: [Kind; 6] = [
        Kind::Claude,
        Kind::Gemini,
        Kind::Codex,
        Kind::Agy,
        Kind::Opencode,
        Kind::Shell,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Claude => "claude",
            Kind::Gemini => "gemini",
            Kind::Codex => "codex",
            Kind::Agy => "agy",
            Kind::Opencode => "opencode",
            Kind::Shell => "shell",
            Kind::Command => "command",
        }
    }

    /// The agent whose transcripts describe this pane (none for a plain shell, or an agent nothing is read of).
    pub fn agent(self) -> Option<Agent> {
        match self {
            Kind::Claude => Some(Agent::Claude),
            Kind::Gemini => Some(Agent::Gemini),
            Kind::Codex => Some(Agent::Codex),
            Kind::Agy | Kind::Opencode | Kind::Shell | Kind::Command => None,
        }
    }

    /// Whether this is an agent whose files are not read: that it prints is all that says it is working, and
    /// its bell all that says it wants somebody.
    pub fn judged_by_output(self) -> bool {
        matches!(self, Kind::Agy | Kind::Opencode)
    }

    /// Whether the pane counts as working while its program prints. So do those [judged by their
    /// output](Kind::judged_by_output), and also Codex and Gemini, whose files are written only now and then:
    /// a long command or a long thought leaves nothing in them.
    pub fn working_while_printing(self) -> bool {
        self.judged_by_output() || matches!(self, Kind::Codex | Kind::Gemini)
    }

    /// Program to start. A shell honours $SHELL.
    /// A [`Kind::Command`] has none of its own.
    pub fn program(self) -> String {
        match self {
            Kind::Shell => platform::default_shell(&platform::process_env),
            other => other.label().to_string(),
        }
    }

    /// Arguments that start the program again on an earlier session: the one with `id` when
    /// it is known, otherwise the latest one in the directory. Gemini can only resume its
    /// latest session (or one by index), and a shell has nothing to resume.
    pub fn resume_args(self, id: Option<&str>) -> Vec<String> {
        let args: Vec<&str> = match (self, id) {
            (Kind::Claude, Some(id)) => vec!["--resume", id],
            (Kind::Claude, None) => vec!["--continue"],
            (Kind::Codex, Some(id)) => vec!["resume", id],
            (Kind::Codex, None) => vec!["resume", "--last"],
            (Kind::Gemini, _) => vec!["--resume", "latest"],
            (Kind::Agy | Kind::Opencode, _) => vec!["--continue"],
            (Kind::Shell | Kind::Command, _) => vec![],
        };
        args.into_iter().map(String::from).collect()
    }

    pub fn parse(s: &str) -> Option<Kind> {
        match s.to_ascii_lowercase().as_str() {
            "claude" | "c" => Some(Kind::Claude),
            "gemini" | "g" => Some(Kind::Gemini),
            "codex" | "x" => Some(Kind::Codex),
            "agy" | "a" => Some(Kind::Agy),
            "opencode" | "o" => Some(Kind::Opencode),
            "shell" | "sh" | "s" => Some(Kind::Shell),
            _ => None,
        }
    }
}

/// The variables that the client which asked for a pane has in its own environment, for the pane's
/// program. A client can send anything: only what [`platform::allowed_env`] lets through is in here.
#[derive(Clone, Default)]
pub struct ClientEnv(Option<Arc<[(String, String)]>>);

impl ClientEnv {
    /// A client that sent nothing has not said what it has, and the program gets this process's
    /// variables, as it does by default.
    pub fn new(sent: Vec<(String, String)>) -> ClientEnv {
        ClientEnv((!sent.is_empty()).then(|| platform::allowed_env(sent).into()))
    }

    /// Puts the client's variables in the place of the ones `cmd` has from this process, of which
    /// `inherited` are the names. One that the client could have sent and did not is taken away: the
    /// `VIRTUAL_ENV` of the shell the daemon was started from does not go with the `PATH` of another.
    fn apply(&self, cmd: &mut CommandBuilder, inherited: impl Iterator<Item = OsString>) {
        let Some(vars) = &self.0 else {
            return;
        };
        for name in inherited.filter(|name| name.to_str().is_some_and(platform::env_allowed)) {
            cmd.env_remove(name);
        }
        for (name, value) in vars.iter() {
            cmd.env(name, value);
        }
    }
}

/// Who is told of what changes on the panes it watches. Every change of a screen wakes whoever waits
/// for the [`Wake`] that all panes share; this is for who is only after some of them.
pub trait Watcher: Send + Sync {
    /// The screen of the pane `id` has changed. Called by the thread that changed it, often thousands
    /// of times a second: it is not to wait for anything.
    fn changed(&self, id: u64);
}

/// How others learn that a pane's screen has changed.
struct Changes {
    /// The number of the pane.
    id: u64,
    /// Bumped after each change, by the reader thread and by a resize; read without any lock.
    rev: AtomicU64,
    /// When the program last printed.
    output_at: Mutex<Option<Instant>>,
    /// Whether it has rung its bell since that was last asked.
    rang: AtomicBool,
    /// What it has said of itself since that was last asked. Held only to add to it or to take it.
    news: Mutex<News>,
    /// Set when what it has reported as over has been seen: the reader takes that out before what comes next.
    forget: AtomicBool,
    /// The one all panes share.
    wake: Arc<Wake>,
    /// Those who watch this pane, each under a number of its own.
    watchers: Mutex<Vec<(u64, Weak<dyn Watcher>)>>,
    /// Whether the pane is gone, and with it all who could want to know.
    over: AtomicBool,
}

impl Changes {
    fn new(id: u64, wake: Arc<Wake>) -> Changes {
        Changes {
            id,
            rev: AtomicU64::new(0),
            output_at: Mutex::default(),
            rang: AtomicBool::new(false),
            news: Mutex::default(),
            forget: AtomicBool::new(false),
            wake,
            watchers: Mutex::default(),
            over: AtomicBool::new(false),
        }
    }

    /// To be called after the change: a look in between then costs one more look, and no change is
    /// missed.
    fn tell(&self) {
        if self.over.load(Ordering::Acquire) {
            return;
        }
        self.rev.fetch_add(1, Ordering::Release);
        self.wake.raise();
        lock(&self.watchers).retain(|(_, watcher)| {
            let there = watcher.upgrade();
            there.iter().for_each(|w| w.changed(self.id));
            there.is_some()
        });
    }
}

/// The size a pane is wanted to have, and the one it has.
struct Sizing {
    /// Changed only by [`Pane::ask_size`]. Taken last of all locks, to copy it in or out.
    wanted: Mutex<(u16, u16)>,
    /// The pty, with the size that the program and the emulator have been given. Taken with the
    /// emulator held, so whoever looks at that finds the two of one size.
    pty: Mutex<(Box<dyn MasterPty + Send>, (u16, u16))>,
}

/// What waits to be written to the program, in the order it came: what is typed and pasted, and the replies to
/// its queries.
#[derive(Clone)]
struct Input {
    queue: Sender<Piece>,
    /// How many bytes of replies wait there.
    replies: Arc<AtomicUsize>,
}

/// How many bytes of replies wait at most.
const REPLIES_WAITING: usize = 64 * 1024;

/// One piece of what waits.
enum Piece {
    Typed(Vec<u8>),
    Reply(Vec<u8>),
}

impl Input {
    fn new() -> (Input, Receiver<Piece>) {
        let (queue, queued) = mpsc::channel();
        let replies = Arc::default();
        (Input { queue, replies }, queued)
    }

    /// Queues what a person has typed or pasted, however much waits: there is no other source of it.
    fn typed(&self, bytes: &[u8]) {
        let _ = self.queue.send(Piece::Typed(bytes.to_vec()));
    }

    /// Queues the reply to a query, unless too many wait already: a program that asks and never reads an answer
    /// would have the daemon keep them all. For the reader thread alone.
    fn reply(&self, bytes: Vec<u8>) {
        if self.replies.load(Ordering::Acquire) + bytes.len() > REPLIES_WAITING {
            return;
        }
        self.replies.fetch_add(bytes.len(), Ordering::AcqRel);
        let _ = self.queue.send(Piece::Reply(bytes));
    }
}

/// The writer thread: until nobody is left who could queue something, or the terminal is closed.
fn write_queued(mut writer: impl Write, queued: Receiver<Piece>, replies: &AtomicUsize) {
    for piece in queued {
        let (bytes, of_replies) = match &piece {
            Piece::Typed(bytes) => (bytes, 0),
            Piece::Reply(bytes) => (bytes, bytes.len()),
        };
        let written = writer.write_all(bytes).and_then(|()| writer.flush());
        replies.fetch_sub(of_replies, Ordering::AcqRel);
        if written.is_err() {
            break;
        }
    }
}

/// Closes the terminal of a pane that is gone, when it is dropped. The threads that read and write there have
/// it open too, and would wait on it for as long as anything the program has started has the other end.
struct Close(Arc<Sizing>);

impl Drop for Close {
    fn drop(&mut self) {
        platform::let_go_of_pty(&*lock(&self.0.pty).0);
    }
}

/// A size a pane was asked to take and may not have yet. Asking takes no time; to carry it out takes
/// the emulator, which the reader thread can hold for long while a program floods its screen. So it
/// is a step of its own, for a thread that does not hold the lock the pane is behind.
#[must_use = "until it is carried out the pane keeps its old size"]
pub struct Resize {
    screen: Screen,
    sizing: Arc<Sizing>,
    changes: Arc<Changes>,
}

impl Resize {
    /// Waits for the emulator, then gives the pane the size that is wanted by then. That may be one
    /// asked for later than this: of several threads that resize a pane at once, each at whatever
    /// moment it gets the emulator, the last one leaves it at the size that was asked for last.
    pub fn carry_out(self) {
        if self.screen.change(|emu| self.fit(emu)) == Some(true) {
            self.changes.tell();
        }
    }

    /// As `carry_out`, but gives itself back at once when the emulator is busy, to be tried again a
    /// few milliseconds later.
    pub fn try_carry_out(self) -> Option<Resize> {
        match self.screen.try_change(|emu| self.fit(emu)) {
            // It will never be free again.
            None if self.screen.is_broken() => {}
            None => {
                self.screen.ask_for_a_turn();
                return Some(self);
            }
            Some(true) => self.changes.tell(),
            Some(false) => {}
        }
        None
    }

    /// Returns whether there was anything to do. Output the program wrote for the old size is fed
    /// either before both change or after (re-wrapped by the emulator), never in between.
    fn fit(&self, emu: &mut Emulator) -> bool {
        let mut pty = lock(&self.sizing.pty);
        let (master, given) = &mut *pty;
        let (rows, cols) = *lock(&self.sizing.wanted);
        if *given == (rows, cols) {
            return false;
        }
        let _ = master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        emu.resize(rows, cols);
        *given = (rows, cols);
        true
    }
}

pub struct Pane {
    pub id: u64,
    pub kind: Kind,
    pub cwd: PathBuf,
    pub spawned_at: DateTime<Utc>,
    pub pid: Option<u32>,
    /// Name given by the user, shown instead of the project; `None` shows the project.
    pub name: Option<String>,
    /// Id of the agent session last linked to this pane, kept for a resume after it exits.
    pub last_session: Option<String>,
    /// Id of the session the program was asked to continue when it started, until the pane is
    /// linked to another one.
    pub resumed: Option<String>,
    /// The screen, fed by the reader thread.
    screen: Screen,
    /// Bytes for the program, written to the pty by a thread of its own: what the user types,
    /// and the replies to the program's terminal queries, in the order they come.
    input: Input,
    sizing: Arc<Sizing>,
    /// Whose size it has, for the daemon that shows it to clients.
    pub claims: Claims,
    program: Arc<Program>,
    /// How the program was started, for people to read.
    pub command: String,
    /// What a pane of [`Kind::Command`] runs, and `None` for all others: a restart and a layout need it.
    pub runs: Option<CommandLine>,
    /// What sees to it that the program ends once it is told to. The panes of a Hub have one together.
    pub endings: Arc<Endings>,
    /// What the drop of the pane does to its program. `None`, for a pane that nobody has closed, kills it at
    /// once. `Some`, for one that was, hangs it up first and gives it [`GRACE`] to clean up. What is in there
    /// is kept until the program is gone.
    pub closing: Option<Box<dyn Send + Sync>>,
    exited: Arc<AtomicBool>,
    changes: Arc<Changes>,
    /// Runs when the pane is dropped, for a test of what a slow drop holds up.
    #[cfg(test)]
    pub(crate) on_drop: Option<Box<dyn FnOnce() + Send>>,
}

impl Pane {
    /// Starts `kind` in `cwd`, keeping `history` lines of scrollback. `wake` is raised whenever
    /// the screen changes, and when the program is gone.
    pub fn spawn(id: u64, kind: Kind, cwd: &Path, size: (u16, u16), history: usize, wake: Arc<Wake>) -> Result<Pane> {
        let env = ClientEnv::default();
        Self::spawn_command(id, kind, kind.program(), &[], &env, None, cwd, size, history, wake)
    }

    /// As `spawn`, with `program` and `args` in place of the kind's own. The program is looked for on
    /// the `PATH` it gets, which may come from `env`. `socket` is that of the daemon the pane belongs to.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_command(
        id: u64,
        kind: Kind,
        program: String,
        args: &[&str],
        env: &ClientEnv,
        socket: Option<&Path>,
        cwd: &Path,
        size: (u16, u16),
        history: usize,
        wake: Arc<Wake>,
    ) -> Result<Pane> {
        let (rows, cols) = (size.0.max(2), size.1.max(2));
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| anyhow!("cannot open a pty: {e}"))?;
        let mut cmd = CommandBuilder::new(located(&program, cwd));
        cmd.args(args);
        cmd.cwd(cwd);
        env.apply(&mut cmd, std::env::vars_os().map(|(name, _)| name));
        TERMINAL_VARS.iter().for_each(|name| {
            cmd.env_remove(name);
        });
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        if let Some(socket) = socket {
            cmd.env(PANE_OF, socket);
        }
        // All that can fail comes before the program, but for the threads.
        let reader = pair.master.try_clone_reader().map_err(|e| anyhow!("pty reader: {e}"))?;
        let writer = pair.master.take_writer().map_err(|e| anyhow!("pty writer: {e}"))?;
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| anyhow!("cannot start `{program}`: {e}"))?;
        drop(pair.slave);
        let running = Program::adopt(child).with_context(|| format!("cannot start `{program}`"))?;
        let running = Arc::new(running);
        let (input, queued) = Input::new();
        let screen = Screen::new(Emulator::new(rows, cols, history));
        let exited = Arc::new(AtomicBool::new(false));
        let changes = Arc::new(Changes::new(id, wake));
        let sizing = Sizing {
            wanted: Mutex::new((rows, cols)),
            pty: Mutex::new((pair.master, (rows, cols))),
        };

        // From here on an error drops the pane, which ends the program.
        let pane = Pane {
            id,
            kind,
            cwd: cwd.to_path_buf(),
            spawned_at: Utc::now(),
            pid: Some(running.pid()),
            name: None,
            last_session: None,
            resumed: None,
            screen: screen.clone(),
            input: input.clone(),
            sizing: Arc::new(sizing),
            claims: Claims::default(),
            program: running.clone(),
            command: program,
            runs: None,
            endings: Arc::default(),
            closing: None,
            exited: exited.clone(),
            changes: changes.clone(),
            #[cfg(test)]
            on_drop: None,
        };

        std::thread::Builder::new()
            .name(format!("pane-{id}"))
            .spawn(move || reader_thread(reader, &screen, &input, &running, &exited, &changes))
            .context("cannot start the pty reader thread")?;

        // A pty holds a few kilobytes of input. Past that, a write waits for the program
        // to read, which could be never: it must not be the UI thread that waits.
        // If the program dies while a write is waiting, Linux does not wake that write, so
        // the thread stays parked (no lock, no CPU) until the pane is closed.
        let replies = pane.input.replies.clone();
        std::thread::Builder::new()
            .name(format!("pane-{id}-input"))
            .spawn(move || write_queued(writer, queued, &replies))
            .context("cannot start the pty writer thread")?;

        Ok(pane)
    }

    /// What names it where a kind is named: its kind, or for a command the program or the custom agent.
    pub fn label(&self) -> String {
        match &self.runs {
            Some(runs) => runs.label(),
            None => self.kind.label().into(),
        }
    }

    /// Sends bytes to the program, as if typed. Returns at once: the bytes are queued
    /// and a thread delivers them as fast as the program reads.
    pub fn write(&mut self, bytes: &[u8]) {
        if self.exited() || bytes.is_empty() {
            return;
        }
        self.input.typed(bytes);
    }

    /// Resizes the pty and the emulated screen, which it waits for. No-op when the size is
    /// unchanged.
    #[cfg(test)]
    pub fn resize(&mut self, rows: u16, cols: u16) {
        if let Some(resize) = self.ask_size(rows, cols) {
            resize.carry_out();
        }
    }

    /// Sets the size the pane is to have, without waiting for its screen. `None` when that is the one
    /// asked for last, which it has or is about to get.
    pub fn ask_size(&mut self, rows: u16, cols: u16) -> Option<Resize> {
        let size = (rows.max(2), cols.max(2));
        let before = std::mem::replace(&mut *lock(&self.sizing.wanted), size);
        (before != size).then(|| Resize {
            screen: self.screen.clone(),
            sizing: self.sizing.clone(),
            changes: self.changes.clone(),
        })
    }

    /// The rows and columns it was last asked to have.
    pub fn size(&self) -> (u16, u16) {
        *lock(&self.sizing.wanted)
    }

    /// Has `watcher` told of every change of the screen from now on, as number `who`, in place of
    /// the one that had this number.
    pub fn watch(&self, who: u64, watcher: Weak<dyn Watcher>) {
        let mut watchers = lock(&self.changes.watchers);
        watchers.retain(|(id, _)| *id != who);
        watchers.push((who, watcher));
    }

    pub fn unwatch(&self, who: u64) {
        lock(&self.changes.watchers).retain(|(id, _)| *id != who);
    }

    pub fn is_watched_by(&self, who: u64) -> bool {
        lock(&self.changes.watchers).iter().any(|(id, _)| *id == who)
    }

    /// Whether the terminal of the program has hung up, which is mostly the end of the program. While
    /// something that it started keeps the terminal open the pane is one that runs, as in any terminal:
    /// closing it ends that, too.
    pub fn exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    /// Exit code once the program is gone, which is asked for on each call until it is. A pane that has
    /// exited has it, but when its program closed the terminal and goes on.
    pub fn exit_code(&mut self) -> Option<u32> {
        self.program.exit_code()
    }

    /// Whether the program is gone. One that has closed its terminal can go on after the pane has exited.
    pub fn is_gone(&self) -> bool {
        self.program.is_gone()
    }

    /// What tells the program from all others, also for another process: its pid and its start. `None` when
    /// it is gone.
    pub fn mark(&self) -> Option<(u32, u64)> {
        self.program.mark()
    }

    /// The window title its program set. Like `history` and the modes below, it is what the last
    /// change of the screen published, and never waits for a screen that is busy with output.
    pub fn title(&self) -> String {
        self.screen.title()
    }

    /// The pane without its screen and its program. Asks for the exit code, as `exit_code` does,
    /// once the program is gone. Does not wait for the screen.
    pub fn state(&mut self) -> PaneState {
        let exited = self.exited();
        PaneState {
            id: self.id,
            kind: self.kind,
            cwd: self.cwd.clone(),
            name: self.name.clone(),
            title: self.title(),
            pid: self.pid,
            exited,
            exit_code: if exited { self.exit_code() } else { None },
            size: self.size(),
            history: u32::try_from(self.history()).unwrap_or(u32::MAX),
            last_session: self.last_session.clone(),
            spawned_at: self.spawned_at,
            workspace: None,
            busy: self
                .working_while_printing()
                .then(|| self.busy_until().is_some_and(|until| until > Instant::now())),
        }
    }

    /// Whether it runs an agent: a built-in one, or one the user's configuration names.
    pub fn is_agent(&self) -> bool {
        match self.kind {
            Kind::Shell => false,
            Kind::Command => self.custom_agent(),
            _ => true,
        }
    }

    fn custom_agent(&self) -> bool {
        self.runs.as_ref().is_some_and(|runs| runs.agent.is_some())
    }

    /// As [`Kind::judged_by_output`], which of a command holds for a custom agent: nothing is read of one.
    pub fn judged_by_output(&self) -> bool {
        self.kind.judged_by_output() || self.custom_agent()
    }

    /// As [`Kind::working_while_printing`].
    pub fn working_while_printing(&self) -> bool {
        self.kind.working_while_printing() || self.custom_agent()
    }

    /// Until when the pane counts as working if it prints nothing more; `None` for one that has printed nothing
    /// or has ended.
    pub fn busy_until(&self) -> Option<Instant> {
        let output = *lock(&self.changes.output_at);
        output.filter(|_| !self.exited()).map(|at| at + BUSY_FOR)
    }

    /// What the program has said of itself since the last call (see [`Emulator::take_news`]). It does not wait
    /// for the screen.
    pub fn take_news(&self) -> News {
        std::mem::take(&mut lock(&self.changes.news))
    }

    /// Has what the program reported as done or failed dropped, with what it prints next: a key that is typed
    /// is printed back, and a command that says nothing prints something.
    pub fn forget_ended(&self) {
        self.changes.forget.store(true, Ordering::Release);
    }

    /// Whether the program has rung its bell since the last call.
    pub fn take_ring(&self) -> bool {
        self.changes.rang.swap(false, Ordering::AcqRel)
    }

    /// The screen's revision, which changes whenever the program's output or a resize changes
    /// it. Read without any lock, so it is cheap to poll.
    pub fn rev(&self) -> u64 {
        self.changes.rev.load(Ordering::Acquire)
    }

    /// The screen, to be cloned by who looks at it without the lock the pane is behind.
    pub fn screen(&self) -> &Screen {
        &self.screen
    }

    /// The pane's text (see [`Emulator::scan_text`]), or `None` when the program has exited or
    /// the reader holds the screen at this moment. Never waits for the lock, and drops it
    /// before returning.
    pub fn try_scan_text(&self, history_rows: usize) -> Option<String> {
        if self.exited() {
            return None;
        }
        self.screen.try_read(|emu| emu.scan_text(history_rows))
    }

    /// Lines of history available above the live screen.
    pub fn history(&self) -> usize {
        self.screen.history()
    }

    pub fn application_cursor(&self) -> bool {
        self.screen.modes().application_cursor
    }

    pub fn bracketed_paste(&self) -> bool {
        self.screen.modes().bracketed_paste
    }

    /// The modes its program has set, as last published.
    pub fn modes(&self) -> Modes {
        self.screen.modes()
    }

    /// The emulator itself, for a test that holds its lock as the reader would.
    #[cfg(test)]
    pub(crate) fn emu_for_test(&self) -> Arc<std::sync::Mutex<Emulator>> {
        self.screen.emu_for_test()
    }

    /// Has the program end, while the pane stays: it is hung up, and killed after [`GRACE`].
    pub fn kill(&mut self) {
        self.endings.end(&self.program, End::HangUp);
    }

    /// For tests that count the signals: none is sent from now on.
    #[cfg(test)]
    pub(crate) fn only_count(&self) -> platform::Sent {
        self.program.only_count()
    }
}

/// Has the program end, as [`Pane::closing`] says, and does not wait for it.
impl Drop for Pane {
    fn drop(&mut self) {
        #[cfg(test)]
        if let Some(on_drop) = self.on_drop.take() {
            on_drop();
        }
        // What the program prints while it cleans up is still read, or it would wait for that. Nobody is to be
        // woken for each piece.
        self.changes.over.store(true, Ordering::Release);
        lock(&self.changes.watchers).clear();
        // What it leaves running can have the terminal open for days, and that ends with the pane.
        self.program.hold(Box::new(Close(self.sizing.clone())));
        let how = match self.closing.take() {
            Some(held) => {
                self.program.hold(held);
                End::HangUp
            }
            None => End::Kill,
        };
        self.endings.end(&self.program, how);
    }
}

/// What the pty is to be handed to run `program` in `cwd`. A shell takes a path with a folder in it from where it
/// stands, but the pty looks in the folders of `PATH` for all that does not start with `./` or `../`.
fn located(program: &str, cwd: &Path) -> PathBuf {
    match program.chars().any(std::path::is_separator) {
        // Which leaves an absolute one as it is.
        true => cwd.join(program),
        false => program.into(),
    }
}

/// The reader thread: reads until the program's side of the pty closes, or the pane and its program are both
/// gone, asks for the exit code, then marks the pane exited. A panic while reading or parsing ends only this
/// pane, which then shows as exited like any other, instead of staying "running" with a screen that no longer
/// changes.
fn reader_thread(
    reader: Box<dyn Read + Send>,
    screen: &Screen,
    input: &Input,
    program: &Program,
    exited: &AtomicBool,
    changes: &Changes,
) {
    let is_over = || changes.over.load(Ordering::Acquire) && program.is_gone();
    let read = std::panic::catch_unwind(AssertUnwindSafe(|| {
        read_output(reader, screen, input, changes, is_over)
    }));
    // A program that ended inside a synchronized update leaves its last screen. After a panic
    // the emulator may be half-updated (its lock is poisoned then), so it is left alone.
    if read.is_ok() {
        screen.change(Emulator::flush_sync);
    }
    let gone = program.goes_within(CODE_WITHIN);
    exited.store(true, Ordering::Release);
    changes.tell();
    if !gone {
        // It has closed its terminal and goes on. There is nobody else who would notice its end.
        platform::wait_for_child(program.pid());
        // When it was told to end, others may still have their time to follow it.
        program.goes_within(GRACE + CODE_WITHIN);
        changes.tell();
    }
}

/// Chunks of output read but not yet parsed. With 16 KiB reads this bounds what a slow parser
/// holds back from the program to 128 KiB; past it the program waits on its writes, as it would
/// on a terminal that draws slowly.
const CHUNKS_IN_FLIGHT: usize = 8;

/// The reader loop, until the program's side of the pty closes or `is_over`. One thread only reads, since a
/// read may block for ever and not every system can wait on a pty with a timeout (a ConPTY pipe
/// cannot be polled); this thread waits on what it sends, with the synchronized-update deadline
/// as the timeout, then parses. It never writes to the pty: replies to the program's queries go
/// through the writer's queue, because a write waits once the program stops reading, and the
/// program's output must keep being drained.
fn read_output(
    mut reader: Box<dyn Read + Send>,
    screen: &Screen,
    input: &Input,
    changes: &Changes,
    is_over: impl Fn() -> bool,
) {
    let (chunks, output) = mpsc::sync_channel::<Vec<u8>>(CHUNKS_IN_FLIGHT);
    // The read thread ends at the end of the output, on a read error, or once this loop is
    // gone and a send fails. If it panics its sender drops, and the loop ends as at the end.
    let spawned = std::thread::Builder::new()
        .name(
            std::thread::current()
                .name()
                .map_or("pty-read".into(), |n| format!("{n}-read")),
        )
        .spawn(move || {
            let mut buf = [0u8; 16 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => {
                        if chunks.send(buf[..n].to_vec()).is_err() {
                            return;
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                    Err(_) => return,
                }
            }
        });
    if spawned.is_err() {
        return;
    }
    loop {
        let Some(deadline) = screen.read(Emulator::sync_deadline) else {
            return;
        };
        let next = match deadline {
            Some(d) => output.recv_timeout(d.saturating_duration_since(Instant::now())),
            None => output.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        if is_over() {
            return;
        }
        let replies = match next {
            Ok(chunk) => {
                // Somebody else may want it, and would hardly get it while the program goes on.
                screen.give_a_turn();
                *lock(&changes.output_at) = Some(Instant::now());
                screen.change(|emu| {
                    // Before the chunk, which may report anew.
                    if changes.forget.swap(false, Ordering::AcqRel) {
                        emu.forget_ended();
                    }
                    emu.feed(&chunk);
                    if emu.take_bell() {
                        changes.rang.store(true, Ordering::Release);
                    }
                    let news = emu.take_news();
                    if !news.is_empty() {
                        lock(&changes.news).add(news);
                    }
                    emu.take_replies()
                })
            }
            // A synchronized update the program never ended: show what it holds.
            Err(RecvTimeoutError::Timeout) => screen.change(|emu| {
                emu.flush_sync();
                emu.take_replies()
            }),
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let Some(replies) = replies else { return };
        for reply in replies {
            input.reply(reply);
        }
        changes.tell();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::testing::wait_until;
    use crate::platform::testing::{self, TempDir};

    /// A 10x40 pane running `program` in the temporary directory.
    fn spawn(program: (String, Vec<String>)) -> (Pane, Arc<Wake>) {
        spawn_as(1, program)
    }

    /// As [`spawn`], as the pane of number `id`.
    fn spawn_as(id: u64, (program, args): (String, Vec<String>)) -> (Pane, Arc<Wake>) {
        let wake = Arc::new(Wake::default());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let pane = Pane::spawn_command(
            id,
            Kind::Shell,
            program,
            &args,
            &ClientEnv::default(),
            None,
            &std::env::temp_dir(),
            (10, 40),
            DEFAULT_HISTORY,
            wake.clone(),
        )
        .expect("spawn");
        (pane, wake)
    }

    /// A pane running a test's script, or `None` where the system has no form of it.
    fn run(unix: &str, windows: Option<&str>) -> Option<(Pane, Arc<Wake>)> {
        testing::script(unix, windows).map(spawn)
    }

    /// The live screen as text, one line per row.
    fn screen_text(pane: &mut Pane) -> String {
        let Some(frame) = pane.screen().read(|emu| emu.frame(0)) else {
            return String::new();
        };
        let rows: Vec<String> = frame
            .lines
            .iter()
            .map(|row| {
                row.runs
                    .iter()
                    .map(|r| r.text.as_str())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect();
        rows.join("\n")
    }

    fn wait_for(pane: &mut Pane, needle: &str) -> String {
        wait_within(pane, needle, Duration::from_secs(5))
    }

    fn wait_within(pane: &mut Pane, needle: &str, limit: Duration) -> String {
        let end = Instant::now() + limit;
        loop {
            let text = screen_text(pane);
            if text.contains(needle) || Instant::now() > end {
                return text;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The screen after the reader loop ended, and the bytes it queued for the program.
    type Piped = (Screen, Vec<Vec<u8>>);

    /// Runs the reader loop on a pipe that `feed` writes (seeing the screen as it goes) and
    /// then closes. Returns the screen and what was queued for the program, or `None` if the
    /// loop did not end.
    fn read_pipe(feed: impl FnOnce(&mut std::io::PipeWriter, &Screen)) -> Option<Piped> {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let screen = Screen::new(Emulator::new(5, 20, 10));
        let (input, queued) = Input::new();
        let (done, ended) = mpsc::channel();
        let s = screen.clone();
        std::thread::spawn(move || {
            read_output(Box::new(reader), &s, &input, &Changes::new(1, Arc::default()), || false);
            let _ = done.send(());
        });
        feed(&mut writer, &screen);
        drop(writer);
        ended.recv_timeout(Duration::from_secs(5)).ok()?;
        let bytes = |piece| match piece {
            Piece::Typed(bytes) | Piece::Reply(bytes) => bytes,
        };
        Some((screen, queued.try_iter().map(bytes).collect()))
    }

    fn line(screen: &Screen, row: usize) -> String {
        screen.read(|emu| emu.line_text(row)).unwrap()
    }

    /// A program named by a path into the pane's folder is run from there, as in a shell, and is kept and shown
    /// as it was typed.
    #[test]
    fn a_program_given_relative_to_the_panes_folder_is_found_there() {
        let Some((shell, _)) = testing::script("", None) else {
            return;
        };
        let dir = TempDir::new("relative");
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::create_dir_all(dir.path().join(".venv")).unwrap();
        // A link, and not a script just written: a test that forks meanwhile would make that one busy.
        for program in ["sub/script", ".venv/script"] {
            testing::symlink(Path::new(&shell), &dir.path().join(program)).unwrap();
            let wake = Arc::new(Wake::default());
            let mut pane = Pane::spawn_command(
                1,
                Kind::Command,
                program.into(),
                &["-c", "echo ran-here; read line"],
                &ClientEnv::default(),
                None,
                dir.path(),
                (10, 40),
                DEFAULT_HISTORY,
                wake,
            )
            .expect(program);
            wait_for(&mut pane, "ran-here");
            assert_eq!(pane.command, program);
        }
    }

    #[test]
    fn a_panic_in_the_reader_marks_the_pane_exited() {
        struct Boom;
        impl Read for Boom {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                panic!("the reader broke");
            }
        }
        let Some((pane, _)) = run("exit 3", Some("exit 3")) else {
            return;
        };
        let screen = Screen::new(Emulator::new(5, 20, 10));
        let (input, _queued) = Input::new();
        let (wake, exited) = (Arc::new(Wake::default()), AtomicBool::new(false));
        let changes = Changes::new(1, wake.clone());
        std::thread::scope(|s| {
            s.spawn(|| reader_thread(Box::new(Boom), &screen, &input, &pane.program, &exited, &changes));
        });
        assert!(exited.load(Ordering::Acquire));
        assert!(wake.count() > 0);
    }

    #[test]
    fn the_reader_stops_when_the_other_side_hangs_up() {
        let (screen, queued) = read_pipe(|w, _| w.write_all(b"bye").unwrap()).expect("the reader ended");
        assert_eq!(line(&screen, 0), "bye");
        assert!(queued.is_empty());
    }

    /// Though somebody prints on, who then waits for nobody.
    #[test]
    fn the_reader_stops_at_what_comes_when_it_is_over() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let screen = Screen::new(Emulator::new(5, 20, 10));
        let over = Arc::new(AtomicBool::new(false));
        let (s, is_over) = (screen.clone(), over.clone());
        let ended = testing::in_thread(move || {
            let (input, changes) = (Input::new().0, Changes::new(1, Arc::default()));
            read_output(Box::new(reader), &s, &input, &changes, || {
                is_over.load(Ordering::Acquire)
            });
        });
        writer.write_all(b"a").unwrap();
        wait_until("the first output", || line(&screen, 0) == "a");
        over.store(true, Ordering::Release);
        writer.write_all(b"b").unwrap();
        ended.recv_timeout(Duration::from_secs(5)).expect("the reader ended");
        assert_eq!(line(&screen, 0), "a");
    }

    #[test]
    fn replies_go_to_the_writer_queue_in_order() {
        let (_, queued) = read_pipe(|w, _| w.write_all(b"ab\x1b[6n\x1b[5n").unwrap()).expect("the reader ended");
        assert_eq!(queued, [b"\x1b[1;3R".to_vec(), b"\x1b[0n".to_vec()]);
    }

    /// Of a program that asks and asks, and reads no answer.
    #[test]
    fn replies_that_nobody_takes_are_queued_up_to_a_limit() {
        let asks = b"\x1b[6n".repeat(20_000);
        let (_, queued) = read_pipe(|w, _| w.write_all(&asks).unwrap()).expect("the reader ended");
        let waiting: usize = queued.iter().map(Vec::len).sum();
        let one = b"\x1b[1;1R";
        assert!(
            (REPLIES_WAITING - one.len()..=REPLIES_WAITING).contains(&waiting),
            "{waiting}"
        );
        assert!(queued.iter().all(|reply| reply == one), "none is cut");
    }

    #[test]
    fn what_is_typed_is_queued_behind_any_number_of_replies() {
        let (input, queued) = Input::new();
        for _ in 0..3 {
            input.reply(vec![b'r'; REPLIES_WAITING / 2]);
        }
        let typed = vec![b't'; 2 * REPLIES_WAITING];
        input.typed(&typed);
        let replies = input.replies.clone();
        let written = testing::in_thread(move || {
            let mut written = Vec::new();
            write_queued(&mut written, queued, &replies);
            written
        });
        wait_until("all to be written", || input.replies.load(Ordering::Acquire) == 0);
        // The program reads again, and gets its answers again.
        input.reply(b"again".to_vec());
        drop(input);
        let written = written.recv_timeout(Duration::from_secs(5)).expect("the writer ended");
        let expected = [vec![b'r'; REPLIES_WAITING], typed, b"again".to_vec()].concat();
        assert!(written == expected, "{} bytes", written.len());
    }

    #[test]
    fn an_open_sync_update_is_flushed_without_more_bytes() {
        read_pipe(|w, screen| {
            // Nothing more comes after an update, and the pipe stays open: it is the 150 ms deadline that shows
            // it. A busy machine can only make the time it is held for longer, so of several the quickest counts.
            let held = (0..5).map(|n| {
                let (from, shown) = (Instant::now(), format!("late {n}"));
                w.write_all(format!("\x1b[?2026h\r{shown}").as_bytes()).unwrap();
                wait_until("the update to be flushed", || line(screen, 0) == shown);
                from.elapsed()
            });
            let quickest = held.min().expect("some were held");
            assert!(quickest >= Duration::from_millis(150), "held for {quickest:?} only");
            assert!(quickest < Duration::from_secs(1), "held for {quickest:?}");
        })
        .expect("the reader ended");
    }

    #[test]
    fn output_larger_than_the_channel_is_not_lost() {
        // A pipe has no line discipline to add the carriage return a pty would.
        let lines = 2 * 1024 * 1024 / "line 0000000\r\n".len();
        let (screen, _) = read_pipe(|w, _| {
            let mut out = Vec::with_capacity(2 * 1024 * 1024 + 64);
            for n in 0..lines {
                out.extend_from_slice(format!("line {n:07}\r\n").as_bytes());
            }
            out.extend_from_slice(b"the marker");
            assert!(out.len() > 2 * 1024 * 1024 - 64);
            w.write_all(&out).unwrap();
        })
        .expect("the reader ended");
        // The screen is 5 rows: the last numbered lines, then the marker on the bottom row.
        assert_eq!(line(&screen, 4), "the marker");
        assert_eq!(line(&screen, 3), format!("line {:07}", lines - 1));
        assert_eq!(line(&screen, 0), format!("line {:07}", lines - 4));
    }

    #[test]
    fn the_pane_is_exited_only_after_its_output_is_parsed() {
        let Some((mut pane, _)) = run("printf 'parsed-before-exit'", None) else {
            return;
        };
        let end = Instant::now() + Duration::from_secs(5);
        while !pane.exited() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(pane.exited());
        let text = screen_text(&mut pane);
        assert!(text.contains("parsed-before-exit"), "screen: {text:?}");
    }

    #[test]
    fn output_reaches_the_screen() {
        let Some((mut pane, wake)) = run("echo hello-deck", Some("echo hello-deck")) else {
            return;
        };
        let text = wait_for(&mut pane, "hello-deck");
        assert!(text.contains("hello-deck"), "screen: {text:?}");
        assert!(wake.count() > 0);
    }

    #[test]
    fn input_is_echoed_by_the_program() {
        let Some((mut pane, _)) = run("read x; echo got-$x", None) else {
            return;
        };
        pane.write(b"abc\r");
        let text = wait_for(&mut pane, "got-abc");
        assert!(text.contains("got-abc"), "screen: {text:?}");
    }

    #[test]
    fn exit_is_detected() {
        let Some((mut pane, _)) = run("exit 3", Some("exit 3")) else {
            return;
        };
        wait_until("the program to exit", || pane.exited());
        assert!(pane.is_gone(), "nobody has asked but the reader thread");
        assert_eq!(pane.exit_code(), Some(3));
        assert_eq!(pane.mark(), None);
    }

    #[test]
    fn a_program_that_lets_go_of_its_terminal_tells_its_code_at_its_end() {
        // Its last words come with the end of the terminal, so it is known when that was.
        let file = TempDir::new("lets-go");
        let go_on = file.path().join("go-on");
        let script = format!(
            "exec <&- >&- 2>&-; while [ -d '{}' ] && ! [ -e '{}' ]; do sleep 0.05; done; exit 6",
            file.path().display(),
            go_on.display()
        );
        let Some((mut pane, wake)) = run(&script, None) else {
            return;
        };
        let from = Instant::now();
        wait_until("the terminal to hang up", || pane.exited());
        assert!(from.elapsed() >= CODE_WITHIN, "the end of the program was waited for");
        assert!(!pane.is_gone() && pane.mark().is_some());
        assert_eq!(pane.exit_code(), None);
        let (rev, woken) = (pane.rev(), wake.count());
        std::fs::write(&go_on, "").unwrap();
        wait_until("it to be told", || pane.rev() > rev);
        assert!(wake.count() > woken);
        assert_eq!(pane.exit_code(), Some(6));
    }

    /// Waits until the process `pid` is no more, not even as one to be reaped.
    fn leaves(pid: u32) {
        wait_until("the process to be reaped", || !testing::is_there(pid));
    }

    /// A program that does not mind a hang-up, when it runs.
    fn stubborn() -> Option<(Pane, u32)> {
        // It ends by itself after a minute, should the test leave it behind.
        let script = "trap '' HUP; echo ready; i=0; while [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done";
        let (mut pane, _) = run(script, None)?;
        wait_until("it to be ready", || screen_text(&mut pane).contains("ready"));
        let pid = pane.pid.expect("its pid");
        Some((pane, pid))
    }

    #[test]
    fn a_dropped_pane_is_killed_at_once() {
        let Some((pane, pid)) = stubborn() else {
            return;
        };
        let program = pane.program.clone();
        let from = Instant::now();
        drop(pane);
        assert!(
            from.elapsed() < Duration::from_millis(500),
            "it took {:?}",
            from.elapsed()
        );
        // Told by the time the drop returns, and not to hang up, which would give it GRACE. A busy machine can
        // take long to reap it.
        assert_eq!(program.told(), Some(End::Kill));
        leaves(pid);
    }

    #[test]
    fn a_closed_pane_leaves_no_zombie() {
        let Some((mut pane, pid)) = stubborn() else {
            return;
        };
        let held = Arc::new(());
        pane.closing = Some(Box::new(held.clone()));
        let from = Instant::now();
        drop(pane);
        assert!(
            from.elapsed() < Duration::from_millis(500),
            "it took {:?}",
            from.elapsed()
        );
        assert_eq!(Arc::strong_count(&held), 2, "the program is not gone yet");
        leaves(pid);
        assert!(from.elapsed() >= GRACE, "it had only {:?}", from.elapsed());
        wait_until("the rest to be let go", || Arc::strong_count(&held) == 1);
    }

    #[test]
    fn what_a_closed_pane_leaves_running_wakes_nobody_and_loses_the_terminal() {
        // In a group of its own it is not ended with the pane, and it has the terminal open.
        let dir = TempDir::new("left-running");
        let (stop, pid_file) = (dir.path().join("stop"), dir.path().join("pid"));
        // A killed test's terminals hang nothing up in that group, and leave the folder: the loop ends by itself.
        let prints = format!(
            "i=0; while [ -d '{}' ] && ! [ -e '{}' ] && [ $i -lt 3000 ]; do echo on; sleep 0.02; i=$((i+1)); done",
            dir.path().display(),
            stop.display()
        );
        // The pane's own program takes all the time it is given to end.
        let script = format!(
            "trap '' HUP; set -m; {{ {prints}; }} & echo $! > '{}'; wait",
            pid_file.display()
        );
        let Some((mut pane, wake)) = run(&script, None) else {
            return;
        };
        wait_for(&mut pane, "on");
        let pid: u32 = loop {
            if let Some(pid) = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                break pid;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        // Ended also when the test fails: the loop sees the file before the folder goes, and the folder stays
        // until it is gone.
        struct Stop {
            file: std::path::PathBuf,
            pid: u32,
        }
        impl Drop for Stop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.file, "");
                let until = Instant::now() + Duration::from_secs(5);
                while testing::is_there(self.pid) && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        let _stop = Stop { file: stop, pid };
        let (screen, pushed) = (pane.screen().clone(), |screen: &Screen| screen.read(Emulator::pushed));
        let (program, emulator) = (pane.program.clone(), Arc::downgrade(&pane.emu_for_test()));
        pane.closing = Some(Box::new(()));
        drop(pane);
        let (woken, before) = (wake.count(), pushed(&screen));
        wait_until("more output", || pushed(&screen) > before);
        assert!(!program.is_gone(), "what it prints while it ends is read");
        drop(screen);
        wait_until("the screen to go", || emulator.upgrade().is_none());
        assert!(testing::is_there(pid), "not with the job, which goes on");
        // One may have been on its way.
        assert!(wake.count() <= woken + 1, "{} times", wake.count() - woken);
    }

    #[test]
    fn a_program_that_ends_inside_a_sync_update_leaves_its_screen() {
        let Some((mut pane, _)) = run(r"printf '\033[?2026hlast words'", None) else {
            return;
        };
        let end = Instant::now() + Duration::from_secs(5);
        while !pane.exited() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(pane.exited());
        let text = screen_text(&mut pane);
        assert!(text.contains("last words"), "screen: {text:?}");
    }

    #[test]
    fn resize_is_seen_by_the_program() {
        let Some((mut pane, _)) = run("sleep 0.3; stty size", None) else {
            return;
        };
        pane.resize(7, 33);
        let text = wait_for(&mut pane, "7 33");
        assert!(text.contains("7 33"), "screen: {text:?}");
    }

    /// The size of the pane's emulator, and the one its program sees.
    fn given(pane: &Pane) -> [(u16, u16); 2] {
        let frame = pane.screen().read(|emu| emu.frame(0)).unwrap();
        let seen = lock(&pane.sizing.pty).0.get_size().unwrap();
        [(frame.rows, frame.cols), (seen.rows, seen.cols)]
    }

    #[test]
    fn a_size_is_asked_for_while_the_screen_is_busy_and_given_after_it() {
        let Some((mut pane, _)) = run("read x; stty size; sleep 30", None) else {
            return;
        };
        let emu = pane.emu_for_test();
        let held = emu.lock().unwrap();
        let resize = pane.ask_size(7, 33).expect("another size");
        assert_eq!(pane.size(), (7, 33));
        let rev = pane.rev();
        assert!(pane.ask_size(7, 33).is_none(), "it is on its way");
        let resize = resize.try_carry_out().expect("the screen is busy");
        drop(held);
        assert_eq!(given(&pane), [(10, 40); 2]);
        // The reader thread may be the one that has it now, for a moment.
        let end = Instant::now() + Duration::from_secs(5);
        let mut left = Some(resize);
        while let Some(resize) = left {
            assert!(Instant::now() < end, "the screen stays busy");
            left = resize.try_carry_out();
        }
        assert_eq!((given(&pane), pane.rev()), ([(7, 33); 2], rev + 1));
        pane.write(b"\r");
        let text = wait_for(&mut pane, "7 33");
        assert!(text.contains("7 33"), "screen: {text:?}");
    }

    #[test]
    fn who_asks_for_a_turn_gets_it_in_a_flood() {
        // Far longer than the test takes, but it ends by itself.
        let flood = "x".repeat(60);
        let script = format!("i=0; while [ $i -lt 20000000 ]; do echo {flood}; i=$((i+1)); done");
        let Some((mut pane, _)) = run(&script, None) else {
            return;
        };
        wait_for(&mut pane, "x");
        // Who only tries finds the emulator free once in a hundred times.
        let tries_for = |turn: &mut dyn FnMut() -> bool| {
            let (mut turns, mut tries) = (0, 0);
            while turns < 20 {
                tries += 1;
                turns += i32::from(turn());
                std::thread::sleep(Duration::from_millis(3));
            }
            tries
        };
        let looks = tries_for(&mut || {
            let looked = pane.screen().try_read(|_| ()).is_some();
            if !looked {
                pane.screen().ask_for_a_turn();
            }
            looked
        });
        let (mut left, mut rows) = (None, 10);
        let resizes = tries_for(&mut || {
            rows += 1;
            let resize = left.take().or_else(|| pane.ask_size(rows, 40));
            left = resize.and_then(Resize::try_carry_out);
            left.is_none()
        });
        assert!(
            looks <= 300 && resizes <= 300,
            "{looks} and {resizes} tries for 20 turns"
        );
    }

    #[test]
    fn a_pane_has_at_least_two_rows_and_two_columns() {
        let Some((mut pane, _)) = run("exec sleep 30", None) else {
            return;
        };
        pane.resize(0, 1);
        assert_eq!((pane.size(), given(&pane)), ((2, 2), [(2, 2); 2]));
    }

    #[test]
    fn whoever_comes_last_with_a_resize_gives_the_size_asked_for_last() {
        let Some((mut pane, _)) = run("exec sleep 30", None) else {
            return;
        };
        for (n, first_goes_first) in (1..).zip([true, false]) {
            let first = pane.ask_size(20 + n, 50).unwrap();
            let last = pane.ask_size(30 + n, 90).unwrap();
            let (one, other) = if first_goes_first { (first, last) } else { (last, first) };
            let before = pane.rev();
            one.carry_out();
            assert_eq!(given(&pane), [(30 + n, 90); 2]);
            let after = pane.rev();
            assert_ne!(after, before);
            other.carry_out();
            assert_eq!(given(&pane), [(30 + n, 90); 2]);
            assert_eq!(
                (pane.size(), pane.rev()),
                ((30 + n, 90), after),
                "nothing was left to do"
            );
        }
    }

    #[test]
    fn a_watcher_is_told_of_its_pane_until_it_is_taken_off() {
        /// The number it was given each time it was told.
        #[derive(Default)]
        struct Count(Mutex<Vec<u64>>);
        impl Watcher for Count {
            fn changed(&self, pane: u64) {
                self.0.lock().unwrap().push(pane);
            }
        }
        // Not the first pane: a number that is always the same is to be noticed.
        let script = testing::script("read x; echo out; read x", None);
        let Some((mut pane, wake)) = script.map(|program| spawn_as(7, program)) else {
            return;
        };
        let counts: [Arc<Count>; 2] = Default::default();
        let told = || counts.each_ref().map(|c| c.0.lock().unwrap().len() as u64);
        let weak = |i: usize| -> Weak<dyn Watcher> { Arc::downgrade(&counts[i]) as Weak<dyn Watcher> };
        pane.watch(1, weak(0));
        pane.watch(1, weak(0));
        pane.watch(2, weak(1));
        assert_eq!(told(), [0, 0]);
        let (raised, rev) = (wake.count(), pane.rev());
        pane.resize(5, 20);
        assert_eq!(told(), [1, 1], "a resize, and each is told once");
        assert_eq!(wake.count(), raised + 1);

        pane.unwatch(2);
        assert_eq!([1, 2].map(|who| pane.is_watched_by(who)), [true, false]);
        pane.write(b"\r");
        wait_for(&mut pane, "out");
        assert!(told()[0] > 1);
        pane.write(b"\r");
        let end = Instant::now() + Duration::from_secs(5);
        while !pane.exited() || told()[0] != pane.rev() - rev {
            assert!(Instant::now() < end, "every change is told, and the end");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(told()[1], 1, "it was taken off");
        let of_it = |c: &Arc<Count>| c.0.lock().unwrap().iter().all(|&id| id == 7);
        assert!(counts.iter().all(of_it), "told of another pane");
        // One that is gone is forgotten the next time there is something to tell.
        let gone = Arc::new(Count::default());
        pane.watch(3, Arc::downgrade(&gone) as Weak<dyn Watcher>);
        drop(gone);
        pane.resize(6, 20);
        assert!(!pane.is_watched_by(3) && pane.is_watched_by(1));
    }

    #[test]
    fn long_line_reflows_on_resize() {
        let line = "A".repeat(70);
        let Some((mut pane, _)) = run(&format!("printf {line}; sleep 30"), None) else {
            return;
        };
        wait_for(&mut pane, &"A".repeat(30));
        pane.resize(10, 80);
        let text = screen_text(&mut pane);
        let first = text.lines().next().unwrap_or_default();
        assert_eq!(first.trim_end(), line, "screen: {text:?}");
    }

    #[test]
    fn a_resize_publishes_the_new_history() {
        // 30 lines of 35 columns, and the cursor below them: 21 rows above a screen of 10.
        let script = "for i in $(seq 30); do printf '%035d\\n' $i; done; printf done; sleep 30";
        let Some((mut pane, _)) = run(script, None) else {
            return;
        };
        wait_for(&mut pane, "done");
        assert_eq!(pane.history(), 21);
        // Each line takes two rows of 20 columns. The program prints nothing more.
        pane.resize(10, 20);
        assert_eq!(pane.history(), 51);
    }

    #[test]
    fn an_update_the_program_never_ended_publishes_its_modes() {
        let Some((pane, _)) = run(r"printf '\033[?2026h\033[?1h\033[?2004h'; sleep 30", None) else {
            return;
        };
        let end = Instant::now() + Duration::from_secs(5);
        while !pane.bracketed_paste() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(pane.application_cursor() && pane.bracketed_paste());
    }

    #[test]
    fn a_program_that_ends_inside_a_sync_update_leaves_its_title() {
        let Some((pane, _)) = run(r"printf '\033[?2026h\033]2;last\007'", None) else {
            return;
        };
        let end = Instant::now() + Duration::from_secs(5);
        while !pane.exited() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(pane.exited());
        assert_eq!(pane.title(), "last");
    }

    #[test]
    fn sync_update_shows_after_the_deadline() {
        // The update is opened and never closed, and no more bytes follow.
        let Some((mut pane, _)) = run(r"printf '\033[?2026hlate'; sleep 30", None) else {
            return;
        };
        // The program lives on for twice as long, so it is not its end that shows the update.
        let text = wait_within(&mut pane, "late", Duration::from_secs(15));
        assert!(text.contains("late"), "screen: {text:?}");
        assert!(!pane.exited());
    }

    #[test]
    fn terminal_queries_are_answered() {
        // The program asks for the cursor position and prints what the terminal replies.
        let script = r#"printf '\033[6n'; read -rs -d R reply; printf 'reply=%s' "${reply#*[}""#;
        let Some((mut pane, _)) = testing::bash(script).map(spawn) else {
            return;
        };
        let text = wait_for(&mut pane, "reply=1;1");
        assert!(text.contains("reply=1;1"), "screen: {text:?}");
    }

    #[test]
    fn writing_to_a_program_that_does_not_read_never_blocks() {
        // A big paste into a busy program must not freeze the deck: the call has to return
        // although the pty's input buffer fills up long before the program reads anything.
        let Some((mut pane, _)) = run("exec sleep 30", Some("ping -n 30 127.0.0.1 >NUL")) else {
            return;
        };
        let started = Instant::now();
        pane.write(&"pasted line\r".repeat(20_000).into_bytes());
        assert!(started.elapsed() < Duration::from_secs(1), "write blocked the caller");

        // Closing the pane must be just as quick, with the paste still stuck in the queue.
        let started = Instant::now();
        drop(pane);
        assert!(started.elapsed() < Duration::from_secs(1), "closing the pane blocked");
    }

    #[test]
    fn queued_input_is_delivered_once_the_program_reads() {
        let Some((mut pane, _)) = run("sleep 0.3; wc -l", None) else {
            return;
        };
        // More than the pty can hold, followed by Ctrl-D so that wc stops.
        pane.write(&"pasted line\r".repeat(20_000).into_bytes());
        pane.write(&[0x04]);
        let text = wait_for(&mut pane, "20000");
        assert!(text.contains("20000"), "screen: {text:?}");
    }

    #[test]
    fn agy_and_opencode_are_parsed_and_continue_their_last_conversation() {
        for (kind, name, short) in [(Kind::Agy, "agy", "a"), (Kind::Opencode, "opencode", "o")] {
            assert_eq!(Kind::parse(name), Some(kind));
            assert_eq!(Kind::parse(short), Some(kind));
            assert_eq!((kind.label(), kind.program().as_str()), (name, name));
            assert_eq!(kind.resume_args(None), ["--continue"]);
            assert_eq!(
                kind.agent(),
                None,
                "nothing of theirs is read, so no limits and no link"
            );
        }
    }

    #[test]
    fn resume_args_per_kind() {
        let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert_eq!(Kind::Claude.resume_args(Some("abc")), s(&["--resume", "abc"]));
        assert_eq!(Kind::Claude.resume_args(None), s(&["--continue"]));
        assert_eq!(Kind::Codex.resume_args(Some("abc")), s(&["resume", "abc"]));
        assert_eq!(Kind::Codex.resume_args(None), s(&["resume", "--last"]));
        assert_eq!(Kind::Gemini.resume_args(Some("abc")), s(&["--resume", "latest"]));
        assert_eq!(Kind::Gemini.resume_args(None), s(&["--resume", "latest"]));
        assert!(Kind::Shell.resume_args(Some("abc")).is_empty());
        assert!(Kind::Shell.resume_args(None).is_empty());
    }

    #[test]
    fn a_program_gets_the_clients_word_for_the_whole_list() {
        let list = testing::client_names();
        let own = "STALLDECK_TEST";
        // What a program finds of the list and of `own`, when this process has all of them.
        let applied = |sent: &[&str]| {
            let mut cmd = CommandBuilder::new("x");
            let names = || list.iter().copied().chain([own]);
            names().for_each(|name| cmd.env(name, "the daemon's"));
            let sent = sent.iter().map(|&name| (name.into(), "the client's".into())).collect();
            ClientEnv::new(sent).apply(&mut cmd, names().map(OsString::from));
            let value = |name: &str| cmd.get_env(name).map(|value| value.to_str().unwrap().to_string());
            (list.iter().map(|name| value(name)).collect::<Vec<_>>(), value(own))
        };
        let (ours, theirs) = (Some("the daemon's".to_string()), Some("the client's".to_string()));
        for &name in &list {
            let expected = list.iter().map(|&n| theirs.clone().filter(|_| n == name)).collect();
            assert_eq!(applied(&[name]), (expected, ours.clone()), "{name}");
        }
        // One that is not on the list stays the daemon's, but a client that sends it has said that it has none of
        // the list.
        assert_eq!(applied(&[own]), (vec![None; list.len()], ours.clone()));
        assert_eq!(applied(&[]), (vec![ours.clone(); list.len()], ours));
    }

    #[test]
    fn missing_program_is_an_error() {
        let r = Pane::spawn_command(
            2,
            Kind::Claude,
            "/nonexistent/prog".into(),
            &[],
            &ClientEnv::default(),
            None,
            &std::env::temp_dir(),
            (5, 5),
            DEFAULT_HISTORY,
            Arc::default(),
        );
        assert!(r.is_err());
    }

    #[test]
    fn rev_changes_when_the_program_prints() {
        let Some((mut pane, _)) = run("sleep 1; echo rev-mark; sleep 5", None) else {
            return;
        };
        let before = pane.rev();
        wait_for(&mut pane, "rev-mark");
        assert_ne!(pane.rev(), before);
        pane.kill();
    }

    #[test]
    fn a_resize_changes_the_revision() {
        // A program that prints nothing: only the resizes can change the revision.
        let Some((mut pane, _)) = run("exec sleep 30", None) else {
            return;
        };
        let before = pane.rev();
        pane.resize(3, 20);
        let there = pane.rev();
        assert_ne!(there, before);
        // Back at the first size the screen is not the one it was: rows were cut meanwhile.
        pane.resize(10, 40);
        let back = pane.rev();
        assert!(back != there && back != before, "{before}, {there}, {back}");
        pane.resize(10, 40);
        assert_eq!(pane.rev(), back, "the size it has");
        pane.kill();
    }

    #[test]
    fn try_scan_text_gives_none_while_the_lock_is_held() {
        let Some((mut pane, _)) = run("sleep 5", None) else {
            return;
        };
        let emu = pane.emu_for_test();
        let guard = emu.lock().unwrap();
        assert_eq!(pane.try_scan_text(0), None);
        drop(guard);
        // The reader may have been waiting for it, and has it for a moment now.
        wait_until("the screen to be free", || pane.try_scan_text(0).is_some());
        pane.kill();
    }

    #[test]
    fn try_scan_text_gives_none_for_an_exited_pane() {
        let Some((pane, _)) = run("echo bye", None) else {
            return;
        };
        let end = Instant::now() + Duration::from_secs(5);
        while !pane.exited() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(pane.exited());
        assert_eq!(pane.try_scan_text(0), None);
    }

    #[test]
    fn try_scan_text_returns_the_screen_text() {
        let Some((mut pane, _)) = run("echo scan-me; sleep 5", None) else {
            return;
        };
        wait_for(&mut pane, "scan-me");
        let mut text = None;
        wait_until("the screen to be free", || {
            text = pane.try_scan_text(0);
            text.is_some()
        });
        assert!(text.as_ref().is_some_and(|text| text.contains("scan-me")), "{text:?}");
        pane.kill();
    }
}
