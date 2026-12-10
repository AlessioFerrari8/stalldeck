//! One agent running in a pseudo-terminal, with its screen kept up to date by `vt100`.

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Utc};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use stalltop::model::Agent;
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

/// Lines of history kept per pane for scrolling back.
pub const SCROLLBACK: usize = 5000;

/// What runs inside a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Claude,
    Gemini,
    Codex,
    Shell,
}

impl Kind {
    pub const ALL: [Kind; 4] = [Kind::Claude, Kind::Gemini, Kind::Codex, Kind::Shell];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Claude => "claude",
            Kind::Gemini => "gemini",
            Kind::Codex => "codex",
            Kind::Shell => "shell",
        }
    }

    /// The agent whose transcripts describe this pane (none for a plain shell).
    pub fn agent(self) -> Option<Agent> {
        match self {
            Kind::Claude => Some(Agent::Claude),
            Kind::Gemini => Some(Agent::Gemini),
            Kind::Codex => Some(Agent::Codex),
            Kind::Shell => None,
        }
    }

    /// Program to start. A shell honours $SHELL.
    pub fn program(self) -> String {
        match self {
            Kind::Shell => std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into()),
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
            (Kind::Shell, _) => vec![],
        };
        args.into_iter().map(String::from).collect()
    }

    pub fn parse(s: &str) -> Option<Kind> {
        match s.to_ascii_lowercase().as_str() {
            "claude" | "c" => Some(Kind::Claude),
            "gemini" | "g" => Some(Kind::Gemini),
            "codex" | "x" => Some(Kind::Codex),
            "shell" | "sh" | "s" => Some(Kind::Shell),
            _ => None,
        }
    }
}

/// State shared with the reader thread: answers the terminal queries agents send
/// (cursor position, device attributes) and remembers the window title.
struct Callbacks {
    input: Sender<Vec<u8>>,
    title: Arc<Mutex<String>>,
}

impl Callbacks {
    /// Queues a reply. It never writes to the pty itself: the reader thread must keep
    /// draining the program's output even while the program is not reading its input.
    fn reply(&self, bytes: &[u8]) {
        let _ = self.input.send(bytes.to_vec());
    }
}

impl vt100::Callbacks for Callbacks {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        if let Ok(mut t) = self.title.lock() {
            *t = String::from_utf8_lossy(title)
                .chars()
                .filter(|c| !c.is_control())
                .collect();
        }
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, c, first) {
            // Cursor position report.
            (None, 'n', 6) => {
                let (row, col) = screen.cursor_position();
                self.reply(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
            }
            // Device status: "OK".
            (None, 'n', 5) => self.reply(b"\x1b[0n"),
            // Primary and secondary device attributes.
            (None, 'c', 0) => self.reply(b"\x1b[?62;c"),
            (Some(b'>'), 'c', 0) => self.reply(b"\x1b[>0;0;0c"),
            _ => {}
        }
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
    /// Lines scrolled back from the live screen (0 = live).
    pub scroll: usize,
    parser: Arc<Mutex<vt100::Parser<Callbacks>>>,
    title: Arc<Mutex<String>>,
    /// Bytes for the program, written to the pty by a thread of its own.
    input: Sender<Vec<u8>>,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    exited: Arc<AtomicBool>,
    /// Exit code, kept once the program has been reaped.
    exit: Option<u32>,
    size: (u16, u16),
}

fn nz(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n.max(1)).unwrap_or(NonZeroU16::MIN)
}

impl Pane {
    /// Starts `kind` in `cwd`. `dirty` is raised whenever the screen changes.
    pub fn spawn(id: u64, kind: Kind, cwd: &Path, size: (u16, u16), dirty: Arc<AtomicBool>) -> Result<Pane> {
        Self::spawn_command(id, kind, kind.program(), &[], cwd, size, dirty)
    }

    pub fn spawn_command(
        id: u64,
        kind: Kind,
        program: String,
        args: &[&str],
        cwd: &Path,
        size: (u16, u16),
        dirty: Arc<AtomicBool>,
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
        let mut cmd = CommandBuilder::new(&program);
        cmd.args(args);
        cmd.cwd(cwd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| anyhow!("cannot start `{program}`: {e}"))?;
        drop(pair.slave);
        let pid = child.process_id();
        let mut reader = pair.master.try_clone_reader().map_err(|e| anyhow!("pty reader: {e}"))?;
        let mut writer = pair.master.take_writer().map_err(|e| anyhow!("pty writer: {e}"))?;
        let (input, queued) = mpsc::channel::<Vec<u8>>();
        let title = Arc::new(Mutex::new(String::new()));
        let callbacks = Callbacks {
            input: input.clone(),
            title: title.clone(),
        };
        let parser = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
            nz(rows),
            nz(cols),
            SCROLLBACK,
            callbacks,
        )));
        let exited = Arc::new(AtomicBool::new(false));

        // From here on an error drops the pane, which kills the program.
        let pane = Pane {
            id,
            kind,
            cwd: cwd.to_path_buf(),
            spawned_at: Utc::now(),
            pid,
            name: None,
            last_session: None,
            scroll: 0,
            parser: parser.clone(),
            title,
            input,
            master: pair.master,
            child,
            exited: exited.clone(),
            exit: None,
            size: (rows, cols),
        };

        let (p, e, d) = (parser, exited, dirty);
        std::thread::Builder::new()
            .name(format!("pane-{id}"))
            .spawn(move || {
                let mut buf = [0u8; 16 * 1024];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if let Ok(mut parser) = p.lock() {
                                parser.process(&buf[..n]);
                            }
                            d.store(true, Ordering::Release);
                        }
                    }
                }
                e.store(true, Ordering::Release);
                d.store(true, Ordering::Release);
            })
            .context("cannot start the pty reader thread")?;

        // A pty holds a few kilobytes of input. Past that, a write waits for the program
        // to read, which could be never: it must not be the UI thread that waits.
        // The queue is not bounded, since the person typing or pasting is its only source.
        // If the program dies while a write is waiting, Linux does not wake that write, so
        // the thread stays parked (no lock, no CPU) until the deck exits.
        std::thread::Builder::new()
            .name(format!("pane-{id}-input"))
            .spawn(move || {
                for bytes in queued {
                    if writer.write_all(&bytes).and_then(|()| writer.flush()).is_err() {
                        break;
                    }
                }
            })
            .context("cannot start the pty writer thread")?;

        Ok(pane)
    }

    /// Sends bytes to the program, as if typed. Returns at once: the bytes are queued
    /// and a thread delivers them as fast as the program reads.
    pub fn write(&mut self, bytes: &[u8]) {
        if self.exited() || bytes.is_empty() {
            return;
        }
        let _ = self.input.send(bytes.to_vec());
    }

    /// Resizes the pty and the emulated screen. No-op when the size is unchanged.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        let (rows, cols) = (rows.max(2), cols.max(2));
        if (rows, cols) == self.size {
            return;
        }
        self.size = (rows, cols);
        let _ = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        if let Ok(mut p) = self.parser.lock() {
            p.set_size(nz(rows), nz(cols));
        }
    }

    pub fn exited(&self) -> bool {
        self.exited.load(Ordering::Acquire)
    }

    /// Exit code once the program is gone. It is asked for once more on each call until the
    /// program has been reaped, then remembered.
    pub fn exit_code(&mut self) -> Option<u32> {
        if self.exit.is_none() {
            self.exit = self.child.try_wait().ok().flatten().map(|s| s.exit_code());
        }
        self.exit
    }

    pub fn title(&self) -> String {
        self.title.lock().map(|t| t.clone()).unwrap_or_default()
    }

    /// Runs `f` on the emulated screen, scrolled back by `self.scroll` lines.
    pub fn with_screen<R>(&mut self, f: impl FnOnce(&vt100::Screen) -> R) -> Option<R> {
        let mut parser = self.parser.lock().ok()?;
        parser.screen_mut().set_scrollback(self.scroll);
        // The screen clamps the offset to the history that exists.
        self.scroll = parser.screen().scrollback();
        let out = f(parser.screen());
        Some(out)
    }

    /// Lines of history available above the live screen.
    pub fn history(&self) -> usize {
        let Ok(mut p) = self.parser.lock() else { return 0 };
        let keep = p.screen().scrollback();
        p.screen_mut().set_scrollback(usize::MAX);
        let n = p.screen().scrollback();
        p.screen_mut().set_scrollback(keep);
        n
    }

    pub fn application_cursor(&self) -> bool {
        self.parser
            .lock()
            .map(|p| p.screen().application_cursor())
            .unwrap_or(false)
    }

    pub fn bracketed_paste(&self) -> bool {
        self.parser
            .lock()
            .map(|p| p.screen().bracketed_paste())
            .unwrap_or(false)
    }

    /// Asks the program to stop. Dropping the pane kills it as well.
    pub fn kill(&mut self) {
        let _ = self.child.kill();
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn run(script: &str) -> (Pane, Arc<AtomicBool>) {
        let dirty = Arc::new(AtomicBool::new(false));
        let pane = Pane::spawn_command(
            1,
            Kind::Shell,
            "/bin/sh".into(),
            &["-c", script],
            Path::new("/tmp"),
            (10, 40),
            dirty.clone(),
        )
        .expect("spawn");
        (pane, dirty)
    }

    fn wait_for(pane: &mut Pane, needle: &str) -> String {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let text = pane.with_screen(|s| s.contents()).unwrap_or_default();
            if text.contains(needle) || Instant::now() > end {
                return text;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn output_reaches_the_screen() {
        let (mut pane, dirty) = run("echo hello-deck");
        let text = wait_for(&mut pane, "hello-deck");
        assert!(text.contains("hello-deck"), "screen: {text:?}");
        assert!(dirty.load(Ordering::Acquire));
    }

    #[test]
    fn input_is_echoed_by_the_program() {
        let (mut pane, _) = run("read x; echo got-$x");
        pane.write(b"abc\r");
        let text = wait_for(&mut pane, "got-abc");
        assert!(text.contains("got-abc"), "screen: {text:?}");
    }

    #[test]
    fn exit_is_detected() {
        let (mut pane, _) = run("exit 3");
        let end = Instant::now() + Duration::from_secs(5);
        while !pane.exited() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(pane.exited());
        assert_eq!(pane.exit_code(), Some(3));
    }

    #[test]
    fn resize_is_seen_by_the_program() {
        let (mut pane, _) = run("sleep 0.3; stty size");
        pane.resize(7, 33);
        let text = wait_for(&mut pane, "7 33");
        assert!(text.contains("7 33"), "screen: {text:?}");
    }

    #[test]
    fn terminal_queries_are_answered() {
        // The program asks for the cursor position and prints what the terminal replies.
        let dirty = Arc::new(AtomicBool::new(false));
        let mut pane = Pane::spawn_command(
            3,
            Kind::Shell,
            "/bin/bash".into(),
            &[
                "-c",
                r#"printf '\033[6n'; read -rs -d R reply; printf 'reply=%s' "${reply#*[}""#,
            ],
            Path::new("/tmp"),
            (10, 40),
            dirty,
        )
        .expect("spawn");
        let text = wait_for(&mut pane, "reply=1;1");
        assert!(text.contains("reply=1;1"), "screen: {text:?}");
    }

    #[test]
    fn writing_to_a_program_that_does_not_read_never_blocks() {
        // A big paste into a busy program must not freeze the deck: the call has to return
        // although the pty's input buffer fills up long before the program reads anything.
        let dirty = Arc::new(AtomicBool::new(false));
        let mut pane = Pane::spawn_command(
            77,
            Kind::Shell,
            "/bin/sh".into(),
            &["-c", "exec sleep 30"],
            Path::new("/tmp"),
            (10, 40),
            dirty,
        )
        .expect("spawn");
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
        let (mut pane, _) = run("sleep 0.3; wc -l");
        // More than the pty can hold, followed by Ctrl-D so that wc stops.
        pane.write(&"pasted line\r".repeat(20_000).into_bytes());
        pane.write(&[0x04]);
        let text = wait_for(&mut pane, "20000");
        assert!(text.contains("20000"), "screen: {text:?}");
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
    fn missing_program_is_an_error() {
        let dirty = Arc::new(AtomicBool::new(false));
        let r = Pane::spawn_command(
            2,
            Kind::Claude,
            "/nonexistent/prog".into(),
            &[],
            Path::new("/tmp"),
            (5, 5),
            dirty,
        );
        assert!(r.is_err());
    }
}
