//! What the daemon keeps on disk of its panes, for the case that it dies: the deck, as the layout `last`,
//! and in `panes.json` which programs it runs. One that does not mind that its terminal is gone lives on
//! then, and the next daemon can say so.

use crate::hub::plain;
use crate::layout::{self, LAST, Layout, PREVIOUS};
use crate::platform;
use crate::wake::lock;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

/// The file in the state directory.
pub const PANES: &str = "panes.json";
/// The format written today. A file with another version is not read.
const VERSION: u32 = 1;
/// The largest `panes.json` read. One of a hundred programs is some 30 KB.
const FILE_MAX: u64 = 1 << 20;
/// How much of a command is kept, in characters: enough to know it again.
pub const COMMAND_MAX: usize = 200;
/// How much of a command line is read for that, in bytes.
const COMMAND_BYTES: u64 = 4 * COMMAND_MAX as u64;

/// A program that was started in a pane, as another process can find it again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Known {
    pub pid: u32,
    /// See [`platform::process_start`]: another process that gets the same pid later has another one.
    pub start: u64,
    /// For people to read.
    pub command: String,
}

impl Known {
    fn is_there(&self, start_of: &dyn Fn(u32) -> Option<u64>) -> bool {
        start_of(self.pid) == Some(self.start)
    }
}

/// `panes.json`.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct PanesFile {
    version: u32,
    /// The pid and the start of the daemon that wrote it.
    daemon: u32,
    daemon_start: u64,
    programs: Vec<Known>,
}

impl PanesFile {
    /// `None` when there is none, or nothing that this version can read.
    fn read(path: &Path) -> Option<PanesFile> {
        let bytes = platform::read_regular_capped(path, FILE_MAX).ok()??;
        let file: PanesFile = serde_json::from_slice(&bytes).ok()?;
        (file.version == VERSION).then_some(file)
    }

    /// Whether another daemon wrote it that lives: one with a socket of its own, and the same state directory.
    fn is_of_another(&self, start_of: &dyn Fn(u32) -> Option<u64>) -> bool {
        self.daemon != std::process::id() && start_of(self.daemon) == Some(self.daemon_start)
    }
}

/// What came of the wish to end a program that was left running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftoverEnd {
    /// It was killed.
    Ended,
    /// It had ended by itself.
    Gone,
    /// Another process has its pid by now, and was left alone.
    Recycled,
    /// It is none of those left running, or the system did not allow it.
    Refused,
}

/// The programs that the last daemon with the state directory `dir` ran and that still run, though it does
/// not. `start_of` is [`platform::process_start`].
pub fn leftovers(dir: &Path, start_of: &dyn Fn(u32) -> Option<u64>) -> Vec<Known> {
    let Some(file) = PanesFile::read(&dir.join(PANES)) else {
        return Vec::new();
    };
    if file.is_of_another(start_of) {
        return Vec::new();
    }
    file.programs
        .into_iter()
        .filter(|known| known.is_there(start_of))
        .collect()
}

/// Those of `left` that still run, each with the command it runs now.
pub fn still_running(left: &[Known], start_of: &dyn Fn(u32) -> Option<u64>) -> Vec<Known> {
    let now = |known: &Known| {
        let command = platform::process_command(known.pid, COMMAND_BYTES);
        Known {
            command: command.map_or(known.command.clone(), |now| plain(&now, COMMAND_MAX)),
            ..known.clone()
        }
    };
    left.iter().filter(|known| known.is_there(start_of)).map(now).collect()
}

/// Ends the program `pid`, with what is in its group, if it is one of `left`. `start_of` is asked right before,
/// so that nobody is ended who has got the pid of one that is gone.
pub fn end_leftover(left: &[Known], pid: u32, start_of: &dyn Fn(u32) -> Option<u64>) -> LeftoverEnd {
    let Some(known) = left.iter().find(|known| known.pid == pid) else {
        return LeftoverEnd::Refused;
    };
    match platform::kill_left_over(pid, known.start, start_of) {
        Ok(true) => LeftoverEnd::Ended,
        Ok(false) if start_of(pid).is_none() => LeftoverEnd::Gone,
        Ok(false) => LeftoverEnd::Recycled,
        Err(_) => LeftoverEnd::Refused,
    }
}

/// The state of the panes at one moment, to be written.
pub struct Kept {
    /// Counts up, so that of two it is known which is the later one.
    pub number: u64,
    /// `None` when there is no pane: that is no deck to go back to.
    pub last: Option<Layout>,
    pub programs: Vec<Known>,
}

/// The two files. Whoever changed the panes has the change written, on threads that do not know of each
/// other, and none of them is to put an older state in the place of a newer one: so one at a time writes, and
/// what was put meanwhile is written by that one.
///
/// Of two daemons that have one state directory only the first keeps a `panes.json`, as long as it lives.
#[derive(Default)]
pub struct Files {
    /// Where `last` goes. `None` when there is no place for it.
    layouts: Option<PathBuf>,
    /// Where `panes.json` goes, as `layouts`.
    state: Option<PathBuf>,
    turn: Mutex<Turn>,
    written: Condvar,
}

#[derive(Default)]
struct Turn {
    /// The numbers of the newest that were put.
    last: u64,
    programs: u64,
    /// Whether what another daemon left as `last` has been seen to.
    kept_previous: bool,
    /// What is still to be written.
    next_last: Option<Layout>,
    next_programs: Option<Vec<Known>>,
    writing: bool,
}

impl Files {
    pub fn new(layouts: Option<PathBuf>, state: Option<PathBuf>) -> Files {
        Files {
            layouts,
            state,
            ..Files::default()
        }
    }

    /// Has `kept` be written, in the place of what is older. Returns whether the caller is the one to call
    /// `write` for it, on a thread that can wait.
    #[must_use = "nobody else writes it"]
    pub fn put(&self, kept: Kept) -> bool {
        let mut turn = lock(&self.turn);
        // Each by itself: a deck that was put late can be older than the list, and still be the last one.
        if self.layouts.is_some() && kept.last.is_some() && kept.number > turn.last {
            turn.last = kept.number;
            turn.next_last = kept.last;
        }
        if self.state.is_some() && kept.number > turn.programs {
            turn.programs = kept.number;
            turn.next_programs = Some(kept.programs);
        }
        let more = turn.next_last.is_some() || turn.next_programs.is_some();
        more && !std::mem::replace(&mut turn.writing, true)
    }

    /// Writes what was put, until there is nothing more. The error is the first there was.
    pub fn write(&self) -> Result<()> {
        let mut result = Ok(());
        loop {
            let mut turn = lock(&self.turn);
            let (last, programs) = (turn.next_last.take(), turn.next_programs.take());
            if last.is_none() && programs.is_none() {
                turn.writing = false;
                self.written.notify_all();
                return result;
            }
            let first = last.is_some() && !std::mem::replace(&mut turn.kept_previous, true);
            drop(turn);
            if let (Some(dir), Some(last)) = (&self.layouts, last) {
                if first {
                    result = result.and(keep_previous(dir));
                }
                result = result.and(layout::save(dir, LAST, &last).map(drop));
            }
            if let (Some(dir), Some(programs)) = (&self.state, programs) {
                result = result.and(save_programs(dir, programs));
            }
        }
    }

    /// Waits until all that was put is written, for `limit` at most.
    pub fn wait(&self, limit: Duration) {
        let turn = lock(&self.turn);
        let waited = self.written.wait_timeout_while(turn, limit, |turn| turn.writing);
        drop(waited.unwrap_or_else(PoisonError::into_inner));
    }
}

/// Keeps the deck that `last` holds as `previous`, before this daemon writes its own over it: after a reboot or
/// `kill-server` it is the one way back to those sessions. A file that is no deck keeps nothing.
fn keep_previous(dir: &Path) -> Result<()> {
    match layout::load(dir, LAST) {
        Ok(old) if !old.panes.is_empty() => layout::save(dir, PREVIOUS, &old).map(drop),
        _ => Ok(()),
    }
}

fn save_programs(dir: &Path, programs: Vec<Known>) -> Result<()> {
    let path = dir.join(PANES);
    if PanesFile::read(&path).is_some_and(|there| there.is_of_another(&platform::process_start)) {
        return Ok(());
    }
    let daemon = std::process::id();
    let file = PanesFile {
        version: VERSION,
        daemon,
        // Without it the daemon is taken for dead, and what it lists for left over, which is looked at anew.
        daemon_start: platform::process_start(daemon).unwrap_or_default(),
        programs,
    };
    let json = serde_json::to_string_pretty(&file)?;
    platform::create_private_dirs(dir)
        .and_then(|()| platform::write_private(&path, json.as_bytes()))
        .with_context(|| format!("cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{SavedPane, load};
    use crate::platform::testing::{TempDir, in_thread, mode_of, set_mode, shell};
    use std::process::{Child, Command, Stdio};

    /// A deck of one pane in `folder`.
    fn deck(folder: &str) -> Layout {
        Layout {
            version: layout::VERSION,
            panes: vec![SavedPane {
                kind: "shell".into(),
                cwd: folder.into(),
                name: None,
                session: None,
                command: Vec::new(),
                agent: None,
            }],
            focus: 0,
            grid: false,
            sidebar: true,
        }
    }

    fn known(pid: u32) -> Known {
        Known {
            pid,
            start: 7,
            command: format!("program {pid}"),
        }
    }

    fn kept(number: u64, last: Option<Layout>, programs: &[u32]) -> Kept {
        let programs = programs.iter().map(|&pid| known(pid)).collect();
        Kept { number, last, programs }
    }

    fn files(dir: &TempDir) -> Files {
        Files::new(Some(dir.path().join("layouts")), Some(dir.path().join("state")))
    }

    /// Everything runs that ever started at 7, but the daemon that wrote the file.
    fn leftover_pids(dir: &TempDir) -> Vec<u32> {
        let start_of = |pid| (pid != std::process::id()).then_some(7);
        let left = leftovers(&dir.path().join("state"), &start_of);
        left.iter().map(|known| known.pid).collect()
    }

    fn last(dir: &TempDir) -> Layout {
        load(&dir.path().join("layouts"), LAST).unwrap()
    }

    #[test]
    fn an_older_snapshot_never_replaces_a_newer_one() {
        let dir = TempDir::new("kept-order");
        let files = files(&dir);
        assert!(files.put(kept(2, Some(deck("/two")), &[2])));
        files.write().unwrap();
        // It was taken before, and its thread was slow.
        assert!(!files.put(kept(1, Some(deck("/one")), &[1])), "there is nothing to do");
        files.write().unwrap();
        assert_eq!((last(&dir), leftover_pids(&dir)), (deck("/two"), vec![2]));

        assert!(files.put(kept(3, Some(deck("/three")), &[3])));
        assert!(!files.put(kept(5, Some(deck("/five")), &[5])), "one writes for both");
        assert!(!files.put(kept(4, Some(deck("/four")), &[4])));
        files.write().unwrap();
        assert_eq!((last(&dir), leftover_pids(&dir)), (deck("/five"), vec![5]));
        assert!(files.put(kept(6, Some(deck("/six")), &[6])), "it is over by then");
    }

    #[test]
    fn an_empty_deck_replaces_none() {
        let dir = TempDir::new("kept-empty");
        let files = files(&dir);
        assert!(files.put(kept(1, Some(deck("/one")), &[1])));
        assert!(!files.put(kept(2, None, &[])));
        files.write().unwrap();
        assert_eq!((last(&dir), leftover_pids(&dir)), (deck("/one"), vec![]));
        // Those that were taken before it are still decks, and newer than the one there.
        assert!(files.put(kept(5, None, &[5])));
        assert!(!files.put(kept(4, Some(deck("/four")), &[4])));
        files.write().unwrap();
        assert_eq!((last(&dir), leftover_pids(&dir)), (deck("/four"), vec![5]));
    }

    #[test]
    fn a_new_daemon_keeps_the_old_last_as_previous() {
        let dir = TempDir::new("kept-previous");
        let layouts = dir.path().join("layouts");
        let previous = || load(&layouts, PREVIOUS);
        layout::save(&layouts, LAST, &deck("/before")).unwrap();
        let daemon = files(&dir);
        assert!(daemon.put(kept(1, Some(deck("/one")), &[1])));
        daemon.write().unwrap();
        assert_eq!((previous().unwrap(), last(&dir)), (deck("/before"), deck("/one")));
        assert!(daemon.put(kept(2, Some(deck("/two")), &[2])));
        daemon.write().unwrap();
        assert_eq!(previous().unwrap(), deck("/before"), "only what another daemon left");

        // A `last` that cannot be read takes the place of no deck.
        std::fs::write(layouts.join("last.json"), "half a fi").unwrap();
        let next = files(&dir);
        assert!(next.put(kept(1, Some(deck("/three")), &[3])));
        next.write().unwrap();
        assert_eq!((previous().unwrap(), last(&dir)), (deck("/before"), deck("/three")));
    }

    #[test]
    fn files_are_private_and_so_are_new_folders() {
        let dir = TempDir::new("kept-modes");
        let files = Files::new(Some(dir.path().join("a/layouts")), Some(dir.path().join("b/state")));
        assert!(files.put(kept(1, Some(deck("/one")), &[1])));
        files.write().unwrap();
        for file in ["a/layouts/last.json", "b/state/panes.json"] {
            assert_eq!(mode_of(&dir.path().join(file)), Some(0o600), "{file}");
        }
        for folder in ["a", "a/layouts", "b", "b/state"] {
            assert_eq!(mode_of(&dir.path().join(folder)), Some(0o700), "{folder}");
        }
        set_mode(&dir.path().join("a/layouts"), 0o755).unwrap();
        assert!(files.put(kept(2, Some(deck("/two")), &[2])));
        files.write().unwrap();
        assert_eq!(
            mode_of(&dir.path().join("a/layouts")),
            Some(0o755),
            "the user's own choice"
        );
    }

    #[test]
    fn a_file_that_cannot_be_written_does_not_stop_the_other() {
        let dir = TempDir::new("kept-fails");
        std::fs::write(dir.path().join("layouts"), "a file in its place").unwrap();
        let files = files(&dir);
        assert!(files.put(kept(1, Some(deck("/one")), &[1])));
        assert!(files.write().is_err());
        assert_eq!(leftover_pids(&dir), [1]);
        assert!(files.put(kept(2, None, &[2])), "it is tried again");
        files.write().unwrap();
        assert_eq!(leftover_pids(&dir), [2]);
        assert!(
            !Files::new(None, None).put(kept(1, Some(deck("/one")), &[1])),
            "nowhere to write"
        );
    }

    #[test]
    fn what_was_put_can_be_waited_for() {
        let dir = TempDir::new("kept-wait");
        let files = std::sync::Arc::new(files(&dir));
        files.wait(Duration::from_secs(60));
        assert!(files.put(kept(1, Some(deck("/one")), &[1])));
        files.wait(Duration::from_millis(20));
        assert!(!dir.path().join("layouts").exists(), "nobody has written it");
        let writer = files.clone();
        let wrote = in_thread(move || writer.write().is_ok());
        files.wait(Duration::from_secs(60));
        assert_eq!(last(&dir), deck("/one"));
        assert_eq!(wrote.recv_timeout(Duration::from_secs(15)), Ok(true));
    }

    /// Ended and reaped when the test is over, also by a panic.
    struct Ended(Child);

    impl Drop for Ended {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn the_list_of_a_daemon_that_lives_is_left_alone() {
        let dir = TempDir::new("kept-other");
        let files = files(&dir);
        // A process that stands for another daemon with the same state directory.
        let other = Command::new(shell()).stdin(Stdio::piped()).spawn().unwrap();
        let mut other = Ended(other);
        let pid = other.0.id();
        let start = platform::process_start(pid).unwrap();
        let list = format!(
            r#"{{"version":1,"daemon":{pid},"daemon_start":{start},"programs":[{{"pid":9,"start":7,"command":"x"}}]}}"#
        );
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::write(state.join(PANES), &list).unwrap();
        // Only the daemon is a real process: the number of its program may be anybody's on this machine.
        let start_of = |asked| {
            if asked == pid {
                platform::process_start(asked)
            } else {
                Some(7)
            }
        };
        assert_eq!(leftovers(&state, &start_of), [], "its programs are not left over");
        assert!(files.put(kept(1, Some(deck("/one")), &[1])));
        files.write().unwrap();
        assert_eq!(std::fs::read_to_string(state.join(PANES)).unwrap(), list);
        assert_eq!(last(&dir), deck("/one"));

        other.0.kill().unwrap();
        other.0.wait().unwrap();
        assert_eq!(leftovers(&state, &start_of).len(), 1, "now they are");
        assert!(files.put(kept(2, None, &[2])));
        files.write().unwrap();
        assert_eq!(leftover_pids(&dir), [2]);
    }

    #[test]
    fn what_is_no_list_of_programs_leaves_none() {
        let dir = TempDir::new("kept-broken");
        let there = |_| Some(7);
        assert_eq!(leftovers(dir.path(), &there), [], "there is none");
        let daemon = r#""daemon":5,"daemon_start":6"#;
        let program = r#"{"pid":9,"start":7,"command":"x"}"#;
        let good = format!(r#"{{"version":1,{daemon},"programs":[{program}]}}"#);
        std::fs::write(dir.path().join(PANES), &good).unwrap();
        assert_eq!(leftovers(dir.path(), &there).len(), 1);
        for broken in [
            good.replace(r#""version":1"#, r#""version":2"#),
            good.replace("[", "{"),
            good.replace(r#""pid":9"#, r#""pid":-9"#),
            format!("{good}{}", " ".repeat(FILE_MAX as usize)),
            String::new(),
        ] {
            std::fs::write(dir.path().join(PANES), &broken).unwrap();
            assert_eq!(leftovers(dir.path(), &there), [], "{broken:.100}");
        }
    }
}
