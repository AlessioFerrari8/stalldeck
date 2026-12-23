//! The program in a pane, from its start until it is gone: how it is told to end, and who asks for its exit
//! code.
//!
//! Three are after that: the pane's reader thread, which wants the code once the output is over, whoever
//! closes the pane, and [`Endings`], which sees to it that a program that was told to end does. What they
//! know of it is behind one lock because of one rule: **the group of a program that was reaped gets no signal
//! any more**, since the system may have given its number to somebody else. Who sends one holds the lock from
//! the question to the signal, so nobody can reap the program in between.

use crate::platform::{self, End, Groups, ProcessTree};
use crate::wake::lock;
use anyhow::{Context, Result};
use portable_pty::Child;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// How long after its hang-up a program is killed, with all that is left of its group (spec §4.3).
pub const GRACE: Duration = Duration::from_secs(2);
/// How long to leave a program alone that has not ended yet: at first, and later on.
const FIRST_LOOK: Duration = Duration::from_millis(10);
const LAST_LOOK: Duration = Duration::from_millis(250);
/// The same for who waits for an exit code (spec §4.3).
const ASK_EVERY: Duration = Duration::from_millis(20);

pub struct Program {
    pid: u32,
    /// When it started, by the system's clock: see [`platform::process_start`].
    start: Option<u64>,
    /// Held for a system call or two that do not wait.
    life: Mutex<Life>,
}

struct Life {
    child: Box<dyn Child + Send + Sync>,
    /// It knows whether the program was reaped.
    tree: ProcessTree,
    code: Option<u32>,
    /// What it was told last.
    told: Option<End>,
    /// What [`Program::hold`] was given.
    held: Vec<Box<dyn Send>>,
}

impl Life {
    /// Asks whether the program has ended, which reaps it. Returns whether it is gone.
    fn reap(&mut self) -> bool {
        if !self.tree.is_reaped() {
            let ended = self.child.try_wait();
            if matches!(ended, Ok(None)) {
                return false;
            }
            // An error means that there is no such child, or not any more: nothing is left to learn, nor
            // anybody to signal.
            self.code = ended.ok().flatten().map(|status| status.exit_code());
            self.tree.reaped();
            self.held.clear();
        }
        true
    }

    /// Sends the signal, unless the program is gone or was told as much before. Returns whether it is still to
    /// be waited for.
    fn tell(&mut self, end: End) -> bool {
        if self.tree.is_reaped() {
            return false;
        }
        if self.told.is_none() || (self.told == Some(End::HangUp) && end == End::Kill) {
            self.tree.signal(end);
            self.told = Some(end);
        }
        true
    }
}

impl Program {
    /// Takes on `child`, which has just been started. One that has no process group of its own cannot be
    /// ended with all it starts: it is ended here, and an error.
    pub fn adopt(mut child: Box<dyn Child + Send + Sync>) -> Result<Program> {
        let pid = child.process_id().context("it has no process id")?;
        let tree = ProcessTree::adopt(pid).inspect_err(|_| {
            let _ = child.kill();
            let _ = child.wait();
        })?;
        Ok(Program {
            pid,
            start: platform::process_start(pid),
            life: Mutex::new(Life {
                child,
                tree,
                code: None,
                told: None,
                held: Vec::new(),
            }),
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The pid and the start of a program that is not gone, by which it can be found again when this process
    /// is no more.
    pub fn mark(&self) -> Option<(u32, u64)> {
        self.start.filter(|_| !self.is_gone()).map(|start| (self.pid, start))
    }

    /// Whether it has ended and was reaped.
    pub fn is_gone(&self) -> bool {
        lock(&self.life).tree.is_reaped()
    }

    /// Its exit code, once it is gone. Until then every call asks for it.
    ///
    /// But not of a program that was told to end. Only [`Endings`] reaps that one, when nobody of its group is
    /// left: as long as it is not reaped its number is its own, and those it has started can be signalled.
    pub fn exit_code(&self) -> Option<u32> {
        let mut life = lock(&self.life);
        if life.told.is_none() {
            life.reap();
        }
        life.code
    }

    /// Asks for the exit code until the program is gone, for `limit` at most. Returns whether it is.
    pub fn goes_within(&self, limit: Duration) -> bool {
        let until = Instant::now() + limit;
        loop {
            self.exit_code();
            if self.is_gone() {
                return true;
            }
            if Instant::now() >= until {
                return false;
            }
            thread::sleep(ASK_EVERY);
        }
    }

    /// Keeps `what` until the program is gone.
    pub fn hold(&self, what: Box<dyn Send>) {
        let mut life = lock(&self.life);
        if !life.tree.is_reaped() {
            life.held.push(what);
        }
    }

    /// Goes on with the end of a program that was told to: kills it when it is `late`, and reaps it when there is
    /// nobody left in its group whom that would save. `living` are the groups that have somebody, if that
    /// is known. Returns whether it is gone.
    fn see_to_it(&self, late: bool, living: Option<&Groups>) -> bool {
        let mut life = lock(&self.life);
        if late {
            life.tell(End::Kill);
        }
        let empty = living.is_some_and(|living| !life.tree.is_in(living));
        (empty || life.told == Some(End::Kill)) && life.reap()
    }

    /// For tests: what it was told last.
    #[cfg(test)]
    pub fn told(&self) -> Option<End> {
        lock(&self.life).told
    }

    /// For tests that count the signals: none is sent from now on.
    #[cfg(test)]
    pub fn only_count(&self) -> platform::Sent {
        lock(&self.life).tree.only_count()
    }
}

/// The programs that were told to end, and the thread that sees to it: it is there as long as there are any,
/// one for all of them.
#[derive(Default)]
pub struct Endings {
    inner: Mutex<Inner>,
    changed: Condvar,
}

#[derive(Default)]
struct Inner {
    /// Those the thread has not taken yet.
    new: Vec<Ending>,
    /// How many are not gone, these included.
    left: usize,
    /// Whether the thread is there.
    at_work: bool,
}

struct Ending {
    program: Arc<Program>,
    kill_at: Instant,
}

impl Endings {
    /// Has `program` end: at once, or with a hang-up first and [`GRACE`] to follow it. Does not wait, and does
    /// nothing for one that is gone.
    pub fn end(self: &Arc<Self>, program: &Arc<Program>, how: End) {
        if !lock(&program.life).tell(how) {
            return;
        }
        let mut inner = lock(&self.inner);
        inner.new.push(Ending {
            program: program.clone(),
            kill_at: Instant::now() + GRACE,
        });
        inner.left += 1;
        self.changed.notify_all();
        if !inner.at_work {
            let endings = self.clone();
            let thread = thread::Builder::new().name("endings".into());
            inner.at_work = thread.spawn(move || endings.see_to_them()).is_ok();
            if !inner.at_work {
                // Nobody would do it later. The next one to end has the thread tried again, for those that are
                // to be reaped.
                inner.new.iter().for_each(|ending| {
                    lock(&ending.program.life).tell(End::Kill);
                });
            }
        }
    }

    /// The thread.
    fn see_to_them(&self) {
        let mut ending: Vec<Ending> = Vec::new();
        let mut pause = FIRST_LOOK;
        let mut inner = lock(&self.inner);
        loop {
            if !inner.new.is_empty() {
                ending.append(&mut inner.new);
                pause = FIRST_LOOK;
            }
            drop(inner);
            // One look at all processes is enough for all of them.
            let living = platform::living_groups();
            let now = Instant::now();
            let before = ending.len();
            ending.retain(|e| !e.program.see_to_it(now >= e.kill_at, living.as_ref()));

            inner = lock(&self.inner);
            inner.left -= before - ending.len();
            if inner.left == 0 {
                inner.at_work = false;
                self.changed.notify_all();
                return;
            }
            let next_kill = ending.iter().map(|e| e.kill_at).filter(|&at| at > now).min();
            let look_at = next_kill.map_or(now + pause, |at| at.min(now + pause));
            // What is killed is gone in a moment.
            let kills = next_kill == Some(look_at);
            pause = if kills { FIRST_LOOK } else { (pause * 2).min(LAST_LOOK) };
            let rest = look_at.saturating_duration_since(Instant::now());
            let waited = self
                .changed
                .wait_timeout_while(inner, rest, |inner| inner.new.is_empty());
            inner = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Waits until all are gone that were told to end so far, for `limit` at most. Returns how many are not.
    pub fn wait(&self, limit: Duration) -> usize {
        let waited = self
            .changed
            .wait_timeout_while(lock(&self.inner), limit, |inner| inner.left > 0);
        waited.unwrap_or_else(PoisonError::into_inner).0.left
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::testing::wait_until;
    use crate::platform::testing::{TempDir, script};
    use crate::platform::{process_start, spawn_detached};
    use std::path::Path;
    use std::process::Command;
    use std::sync::mpsc::{Receiver, TryRecvError, channel};

    /// Runs `line` with the test shell in a group of its own, which is ended with the test, also by a panic.
    struct Run(Arc<Program>);

    impl Run {
        fn new(line: &str) -> Option<Run> {
            let (program, args) = script(line, None)?;
            let child = spawn_detached(Command::new(program).args(args)).unwrap();
            Some(Run(Arc::new(Program::adopt(Box::new(child)).unwrap())))
        }

        /// One that is ready when it has written its pid to the file `line` is given, and that pid.
        fn ready(line: impl Fn(&str) -> String) -> Option<(Run, u32)> {
            let dir = TempDir::new("program");
            let file = dir.path().join("pid");
            let run = Run::new(&line(&file.display().to_string()))?;
            Some((run, pid_in(&file)))
        }
    }

    impl Drop for Run {
        fn drop(&mut self) {
            let mut life = lock(&self.0.life);
            if !life.tree.is_reaped() {
                life.tree.signal(End::Kill);
                let _ = life.child.kill();
                let _ = life.child.wait();
            }
        }
    }

    fn pid_in(file: &Path) -> u32 {
        let read = || std::fs::read_to_string(file).ok()?.strip_suffix('\n')?.parse().ok();
        wait_until("the pid", || read().is_some());
        read().unwrap()
    }

    /// A program that does not mind a hang-up. The pid is its own. It ends by itself after a minute, should
    /// a test leave it behind.
    fn stubborn() -> Option<(Run, u32)> {
        let loops = "i=0; while [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done";
        Run::ready(|file| format!("trap '' HUP; echo $$ > '{file}'; {loops}"))
    }

    /// A program that ends with the hang-up, and has started another one that does not mind it. The pid is
    /// that one's.
    fn with_a_stubborn_child() -> Option<(Run, u32)> {
        Run::ready(|file| format!("trap '' HUP; sleep 300 & echo $! > '{file}'; trap 'exit 7' HUP; wait"))
    }

    /// Has `program` hold something. The receiver hears when it lets go.
    fn held(program: &Program) -> Receiver<()> {
        let (holds, let_go) = channel();
        program.hold(Box::new(holds));
        let_go
    }

    fn is_held(held: &Receiver<()>) -> bool {
        held.try_recv() == Err(TryRecvError::Empty)
    }

    #[test]
    fn a_program_that_ends_by_itself_tells_its_code() {
        let Some(run) = Run::new("exit 3") else {
            return;
        };
        let held = held(&run.0);
        assert!(run.0.goes_within(Duration::from_secs(10)));
        assert!(run.0.is_gone());
        assert_eq!(run.0.exit_code(), Some(3));
        assert_eq!(run.0.mark(), None, "its number can be another one's by now");
        assert!(!is_held(&held));
        assert!(!is_held(&self::held(&run.0)), "it is too late to hold anything");
    }

    #[test]
    fn one_that_runs_has_no_code_yet() {
        let Some(run) = Run::new("exec sleep 300") else {
            return;
        };
        let from = Instant::now();
        assert!(!run.0.goes_within(Duration::from_millis(60)));
        assert!(from.elapsed() >= Duration::from_millis(60));
        assert!(!run.0.is_gone());
        assert_eq!(run.0.exit_code(), None);
        assert_eq!(
            run.0.mark(),
            process_start(run.0.pid()).map(|start| (run.0.pid(), start))
        );
    }

    #[test]
    fn a_program_can_clean_up_when_it_is_hung_up() {
        let dir = TempDir::new("cleans-up");
        let done = dir.path().join("done");
        let line = |file: &str| {
            let done = done.display();
            let loops = "i=0; while [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done";
            format!("trap \"sleep 0.3; echo > '{done}'; exit 5\" HUP; echo $$ > '{file}'; {loops}")
        };
        let Some((run, _)) = Run::ready(line) else {
            return;
        };
        let (endings, held) = (Arc::new(Endings::default()), held(&run.0));
        let from = Instant::now();
        endings.end(&run.0, End::HangUp);
        assert!(from.elapsed() < Duration::from_millis(200), "it does not wait");
        assert!(is_held(&held), "it is still there");
        assert_eq!(endings.wait(Duration::from_secs(15)), 0);
        assert!(from.elapsed() < GRACE, "nor does anybody else once it is gone");
        assert!(done.exists());
        assert_eq!(run.0.exit_code(), Some(5), "and nobody else asked for it");
        assert!(!is_held(&held));
    }

    #[test]
    fn those_that_do_not_mind_are_killed_together() {
        let runs: Vec<Run> = (0..5).filter_map(|_| stubborn()).map(|(run, _)| run).collect();
        let endings = Arc::new(Endings::default());
        let from = Instant::now();
        runs.iter().for_each(|run| endings.end(&run.0, End::HangUp));
        if runs.is_empty() {
            return;
        }
        assert_eq!(endings.wait(GRACE / 2), 5);
        assert!(runs.iter().all(|run| !run.0.is_gone()), "each has its time");
        assert_eq!(endings.wait(Duration::from_secs(15)), 0);
        let took = from.elapsed();
        // One after the other they would take five times as long.
        assert!(took >= GRACE && took < 4 * GRACE, "{took:?}");
        assert!(runs.iter().all(|run| run.0.is_gone()), "none is left to be reaped");
        wait_until("the thread to end", || !lock(&endings.inner).at_work);
    }

    #[test]
    fn what_a_program_started_ends_with_it() {
        let Some((run, child)) = with_a_stubborn_child() else {
            return;
        };
        let endings = Arc::new(Endings::default());
        let from = Instant::now();
        endings.end(&run.0, End::HangUp);
        // The program itself is over at once. Were it reaped by whoever asks for its code, there would be no
        // way to the other one.
        while from.elapsed() < GRACE / 2 {
            assert_eq!(run.0.exit_code(), None);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(process_start(child).is_some(), "it does not mind");
        assert_eq!(endings.wait(Duration::from_secs(15)), 0);
        wait_until("the other one to end", || process_start(child).is_none());
        assert_eq!(run.0.exit_code(), Some(7));
    }

    #[test]
    fn a_program_can_be_killed_at_once() {
        let Some((run, _)) = stubborn() else {
            return;
        };
        let endings = Arc::new(Endings::default());
        endings.end(&run.0, End::HangUp);
        endings.end(&run.0, End::Kill);
        // Not left to the thread, which kills when GRACE is over. What was sent says it, however long a busy
        // machine takes over the rest.
        assert_eq!(run.0.told(), Some(End::Kill));
        assert_eq!(endings.wait(Duration::from_secs(15)), 0);
        assert!(run.0.is_gone());
    }

    #[test]
    fn no_signal_is_sent_twice_nor_to_one_that_is_gone() {
        let Some(run) = Run::new("read x") else {
            return;
        };
        let endings = Arc::new(Endings::default());
        // Its input is empty, so it ends by itself. The signals would find it, but for the count.
        let sent = run.0.only_count();
        platform::wait_for_child(run.0.pid());
        for how in [End::HangUp, End::HangUp, End::Kill, End::Kill, End::HangUp] {
            lock(&run.0.life).tell(how);
        }
        assert_eq!(*lock(&sent), [End::HangUp, End::Kill]);
        endings.end(&run.0, End::Kill);
        assert_eq!(endings.wait(Duration::from_secs(15)), 0);
        assert!(run.0.is_gone());
        endings.end(&run.0, End::HangUp);
        endings.end(&run.0, End::Kill);
        assert_eq!(*lock(&sent), [End::HangUp, End::Kill]);
        assert_eq!(endings.wait(Duration::ZERO), 0, "there is nothing to wait for");
    }
}
