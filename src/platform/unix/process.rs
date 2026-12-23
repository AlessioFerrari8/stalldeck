//! Processes and the signals they get: the program in a pane with all it starts, and what a daemon that
//! died has left running.
//!
//! `kill` and `killpg` take some numbers for more than one process: 0 is the group of the caller, and 1 or
//! a negative one can be every process the user has. So [`aim`] alone sends signals here, and only to what
//! one of its two rules has let through.

use super::super::End;
#[cfg(test)]
use crate::wake::lock;
use libc::pid_t;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::iterator::Signals;
use std::collections::HashSet;
use std::io;
#[cfg(test)]
use std::sync::{Arc, Mutex};

/// Who can be sent a signal. The two types can be made only in here, by the rule each has, and nothing else
/// is taken by what sends one.
mod aim {
    use super::End;
    use libc::pid_t;
    use std::io;

    /// The process group of a pane's program.
    #[derive(Debug, PartialEq, Eq)]
    pub struct Group(pid_t);

    /// A process that a daemon which died has left running.
    #[derive(Debug, PartialEq, Eq)]
    pub struct Process(pid_t);

    /// The group of the program `pid`, which has to lead it: `group` is the one the system says it is in.
    /// Never `own`, the group of this process. And none any more once the program was `reaped`: from then
    /// on the system can give its number to somebody else.
    pub fn pane_group(pid: u32, group: pid_t, own: pid_t, reaped: bool) -> Option<Group> {
        let leads = single(pid)? == group;
        (leads && group != own && !reaped).then_some(Group(group))
    }

    /// The process `pid`, if it is still the one that started at `then`: `now` is when the one that has the
    /// number by now did. Never this process itself, which is `own`.
    pub fn left_over(pid: u32, own: u32, then: u64, now: Option<u64>) -> Option<Process> {
        let same = pid != own && now == Some(then);
        single(pid).filter(|_| same).map(Process)
    }

    /// `pid` for a system call, unless that would take it for more than one process.
    fn single(pid: u32) -> Option<pid_t> {
        pid_t::try_from(pid).ok().filter(|&pid| pid > 1)
    }

    fn done(result: libc::c_int) -> io::Result<()> {
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    impl Group {
        pub fn send(&self, end: End) -> io::Result<()> {
            let signal = match end {
                End::HangUp => libc::SIGHUP,
                End::Kill => libc::SIGKILL,
            };
            // SAFETY: it takes two numbers, and `pane_group` has let this group through.
            done(unsafe { libc::killpg(self.0, signal) })
        }
    }

    impl Process {
        pub fn kill(&self) -> io::Result<()> {
            // SAFETY: it takes two numbers, and `left_over` has let this process through.
            done(unsafe { libc::kill(self.0, libc::SIGKILL) })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Numbers only: nothing here sends a signal.
        #[test]
        fn only_the_group_that_a_program_leads_is_aimed_at() {
            let own = 500;
            assert_eq!(pane_group(4242, 4242, own, false), Some(Group(4242)));
            assert_eq!(pane_group(4242, 4242, own, true), None, "it was reaped");
            assert_eq!(pane_group(4242, own, own, false), None, "it is still in this one");
            assert_eq!(pane_group(500, own, own, false), None, "this one");
            assert_eq!(pane_group(4242, 4243, own, false), None, "somebody else leads it");
            for pid in [0, 1, u32::MAX, u32::MAX - 4241, 1 << 31] {
                // As a cast would make of it, and as `getpgid` could have failed.
                for group in [pid as pid_t, 0, 1, -1] {
                    assert_eq!(pane_group(pid, group, own, false), None, "{pid} in {group}");
                }
            }
            let most = pid_t::MAX;
            assert_eq!(pane_group(most as u32, most, own, false), Some(Group(most)));
            assert_eq!(pane_group(2, 2, own, false), Some(Group(2)));
        }

        #[test]
        fn only_a_process_that_started_when_it_did_is_aimed_at() {
            let own = 500;
            assert_eq!(left_over(4242, own, 77, Some(77)), Some(Process(4242)));
            assert_eq!(left_over(4242, own, 77, Some(78)), None, "another one has the number");
            assert_eq!(left_over(4242, own, 77, None), None, "it is gone, or nothing is known");
            assert_eq!(left_over(own, own, 77, Some(77)), None, "this one");
            for pid in [0, 1, u32::MAX, u32::MAX - 4241, 1 << 31] {
                assert_eq!(left_over(pid, own, 77, Some(77)), None, "{pid}");
            }
        }
    }
}

/// The program in a pane and all that is in its process group, which is what it starts unless that takes
/// itself out of it. What does (`setsid`, a server that goes into the background, a job of an interactive
/// shell) is not followed: it lives on, as it does when a terminal is closed.
pub struct ProcessTree {
    pid: u32,
    /// The group the system said it was in when it had just started.
    group: pid_t,
    reaped: bool,
    /// Takes the signals in the place of the group.
    #[cfg(test)]
    sent: Option<Sent>,
}

/// The signals that were sent, for a test that only counts them.
#[cfg(test)]
pub type Sent = Arc<Mutex<Vec<End>>>;

impl ProcessTree {
    /// Takes on `pid`, a child of this process that has just been started and has not been reaped. It is an
    /// error when it does not lead a group of its own: signals to it would reach others.
    pub fn adopt(pid: u32) -> io::Result<ProcessTree> {
        let id = pid_t::try_from(pid).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: it only reads, whatever number it is given.
        let group = unsafe { libc::getpgid(id) };
        if group == -1 {
            let e = io::Error::last_os_error();
            // macOS does not find a child that has already ended. Nobody is in no group, so nobody is sent
            // anything.
            if e.raw_os_error() != Some(libc::ESRCH) {
                return Err(e);
            }
        } else if aim::pane_group(pid, group, own_group(), false).is_none() {
            return Err(io::Error::other("it did not get a process group of its own"));
        }
        Ok(ProcessTree {
            pid,
            group,
            reaped: false,
            #[cfg(test)]
            sent: None,
        })
    }

    /// Sends the group what `end` says, unless the program was reaped.
    pub fn signal(&self, end: End) {
        #[cfg(test)]
        if let Some(sent) = &self.sent {
            lock(sent).push(end);
            return;
        }
        if let Some(group) = aim::pane_group(self.pid, self.group, own_group(), self.reaped) {
            // It fails when all have ended, or when they are another user's by now.
            let _ = group.send(end);
        }
    }

    /// To be called once the program was reaped, and before anybody else can ask for a signal: nobody gets one
    /// any more.
    pub fn reaped(&mut self) {
        self.reaped = true;
    }

    pub fn is_reaped(&self) -> bool {
        self.reaped
    }

    /// Whether somebody of the group still lives, the program itself included.
    pub fn is_in(&self, living: &Groups) -> bool {
        living.0.contains(&self.group)
    }

    /// From now on signals are only written down, in what this gives.
    #[cfg(test)]
    pub fn only_count(&mut self) -> Sent {
        self.sent.insert(Sent::default()).clone()
    }
}

/// The process groups with somebody in them who has not ended.
pub struct Groups(HashSet<pid_t>);

/// Looks at every process there is. `None` when the system has no table of them, or does not show it.
pub fn living_groups() -> Option<Groups> {
    let mut groups = HashSet::new();
    for process in std::fs::read_dir("/proc").ok()?.flatten() {
        let pid = process.file_name().to_str().and_then(|name| name.parse().ok());
        if let Some(stat) = pid.and_then(stat_of).filter(|stat| !stat.ended) {
            groups.insert(stat.group);
        }
    }
    // One that does not show this process hides others, too.
    groups.contains(&own_group()).then_some(Groups(groups))
}

fn own_group() -> pid_t {
    // SAFETY: `getpgrp` takes nothing and cannot fail.
    unsafe { libc::getpgrp() }
}

/// What the system says of a process.
#[derive(Debug, PartialEq)]
struct Stat {
    /// It is only there until its parent has asked for its exit code.
    ended: bool,
    group: pid_t,
    start: u64,
}

/// Reads `/proc/<pid>/stat`. The name of the program is in there in brackets and can have spaces and brackets
/// of its own, so the fields are counted from the last one.
fn parse_stat(stat: &[u8]) -> Option<Stat> {
    let name_ends = stat.iter().rposition(|&b| b == b')')?;
    let fields = std::str::from_utf8(&stat[name_ends + 1..]).ok()?;
    let fields: Vec<&str> = fields.split_ascii_whitespace().collect();
    // Numbered as in `man proc_pid_stat`, where the first one after the name is the third.
    let field = |n: usize| fields.get(n - 3).copied();
    // When the first thread of a program has ended and others go on, it looks the same but for their number.
    let threads: u32 = field(20)?.parse().ok()?;
    Some(Stat {
        ended: matches!(field(3)?, "Z" | "X") && threads <= 1,
        group: field(5)?.parse().ok()?,
        start: field(22)?.parse().ok()?,
    })
}

fn stat_of(pid: u32) -> Option<Stat> {
    parse_stat(&std::fs::read(format!("/proc/{pid}/stat")).ok()?)
}

/// When the process `pid` started, in a measure of the system's: together with the number it tells one process
/// from all others. `None` when there is none, or only what is left of one that has ended.
#[cfg(not(target_os = "macos"))]
pub fn process_start(pid: u32) -> Option<u64> {
    stat_of(pid).filter(|stat| !stat.ended).map(|stat| stat.start)
}

#[cfg(target_os = "macos")]
pub fn process_start(pid: u32) -> Option<u64> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let size = libc::c_int::try_from(size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: a `proc_bsdinfo` is plain integers, for which all zeroes is a value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    // SAFETY: `info` has `size` writable bytes and lives across the call.
    let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    let ended = info.pbi_status == libc::SZOMB;
    (got == size && !ended).then(|| info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
}

/// The command line of the process `pid`, as far as `max` bytes go.
#[cfg(not(target_os = "macos"))]
pub fn process_command(pid: u32, max: u64) -> Option<String> {
    use std::io::Read;
    let mut line = Vec::new();
    let file = std::fs::File::open(format!("/proc/{pid}/cmdline")).ok()?;
    file.take(max).read_to_end(&mut line).ok()?;
    let words: Vec<_> = line.split(|&b| b == 0).map(String::from_utf8_lossy).collect();
    let line = words.join(" ").trim().to_string();
    (!line.is_empty()).then_some(line)
}

/// The path of the program that the process `pid` runs, as far as `max` bytes go: its arguments cannot be had.
#[cfg(target_os = "macos")]
pub fn process_command(pid: u32, max: u64) -> Option<String> {
    let pid = libc::c_int::try_from(pid).ok()?;
    let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `path` has as many writable bytes as the call is told and lives across it.
    let len = unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
    path.truncate(usize::try_from(len).ok()?.min(usize::try_from(max).ok()?));
    (!path.is_empty()).then(|| String::from_utf8_lossy(&path).into_owned())
}

/// Ends the process `pid` with no chance to clean up, if it is the one that started at `then`, and, when it
/// leads a process group as it did in its pane, what else is in that one. `start_of` is asked right before.
/// Returns whether it is.
pub fn kill_left_over(pid: u32, then: u64, start_of: impl Fn(u32) -> Option<u64>) -> io::Result<bool> {
    let Some(process) = aim::left_over(pid, std::process::id(), then, start_of(pid)) else {
        return Ok(false);
    };
    // Asked while it lives. A group of its number is its own, and keeps that number while anybody is in it.
    let group = pid_t::try_from(pid).ok().and_then(|id| {
        // SAFETY: it only reads, whatever number it is given.
        let group = unsafe { libc::getpgid(id) };
        aim::pane_group(pid, group, own_group(), false)
    });
    // The program first: it is what the answer is about.
    process.kill()?;
    if let Some(group) = group {
        // It fails when nobody else was in it.
        let _ = group.send(End::Kill);
    }
    Ok(true)
}

/// Waits until the child `pid` has ended. Its exit code is still to be asked for: until then nobody else gets
/// its number.
pub fn wait_for_child(pid: u32) {
    loop {
        // SAFETY: a `siginfo_t` is plain data, for which all zeroes is a value.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: `info` lives across the call. The process is looked at and left as it is.
        let waited = unsafe { libc::waitid(libc::P_PID, pid, &mut info, libc::WEXITED | libc::WNOWAIT) };
        // Any other error means that there is no such child, or not any more.
        if waited == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    }
}

/// Has a thread call `on_stop` whenever this process is told to end (`SIGTERM`, `SIGINT`). That a terminal was
/// closed (`SIGHUP`) is nothing to a daemon, which has none.
///
/// The thread waits for the signals by itself: a flag, which is what the client has, would not be looked at by
/// threads that all wait for something else. `SIGHUP` gets a handler and is not set to be ignored, which the
/// programs in the panes would inherit.
pub fn daemon_signals(mut on_stop: impl FnMut() + Send + 'static) -> io::Result<()> {
    let mut signals = Signals::new([SIGTERM, SIGINT, SIGHUP])?;
    let wait = move || {
        for signal in signals.forever() {
            if signal != SIGHUP {
                on_stop();
            }
        }
    };
    std::thread::Builder::new().name("signals".into()).spawn(wait)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::spawn_detached;
    use super::*;
    use crate::hub::testing::wait_until;
    use crate::platform::testing::{TempDir, shell};
    use std::path::Path;
    use std::process::{Child, Command};

    /// A shell at the head of a group of its own, as in a pane. Its group is ended with the test, also by a
    /// panic.
    struct Leader(Child);

    impl Leader {
        fn run(script: &str) -> Leader {
            Leader(spawn_detached(Command::new(shell()).args(["-c", script])).unwrap())
        }

        fn tree(&self) -> ProcessTree {
            ProcessTree::adopt(self.0.id()).unwrap()
        }

        /// Whether it has ended, without reaping it.
        fn has_ended(&self) -> bool {
            stat_of(self.0.id()).is_some_and(|stat| stat.ended)
        }
    }

    impl Drop for Leader {
        fn drop(&mut self) {
            // No test reaps it, so its number is still its own.
            self.tree().signal(End::Kill);
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The pid a script has written to `file`.
    fn pid_in(file: &Path) -> u32 {
        let read = || std::fs::read_to_string(file).ok()?.strip_suffix('\n')?.parse().ok();
        wait_until("the pid", || read().is_some());
        read().unwrap()
    }

    #[test]
    fn a_stat_is_read_after_the_last_bracket() {
        let fields = "S 1 77 77 0 -1 4194560 1 0 0 0 0 0 0 0 20 0 1 0 987654 1 2 3";
        let sleeps = Stat {
            ended: false,
            group: 77,
            start: 987654,
        };
        assert_eq!(parse_stat(format!("42 (sh) {fields}").as_bytes()), Some(sleeps));
        for name in ["a b", "x) Z 1 2 3", "(((", ") ) S 9", "a\nb"] {
            let stat = parse_stat(format!("42 ({name}) {fields}\n").as_bytes()).expect(name);
            assert_eq!((stat.group, stat.start), (77, 987654), "{name}");
        }
        let odd = [&b"42 (\xff\xfe) "[..], fields.as_bytes()].concat();
        assert_eq!(parse_stat(&odd).map(|s| s.start), Some(987654), "no text");
        let ended = |stat: &str| parse_stat(format!("42 (sh) {stat}").as_bytes()).unwrap().ended;
        assert!(ended(&fields.replacen('S', "Z", 1)));
        assert!(
            !ended(&fields.replacen('S', "Z", 1).replace(" 20 0 1 0 ", " 20 0 3 0 ")),
            "only its first thread has"
        );
        for broken in [
            "",
            "42",
            "42 (sh)",
            "42 (sh) S 1 77",
            "42 (sh) S 1 x 77 0 -1 0 1 0 0 0 0 0 0 0 20 0 1 0 5",
        ] {
            assert_eq!(parse_stat(broken.as_bytes()), None, "{broken}");
        }
    }

    #[test]
    fn a_process_is_known_by_its_start() {
        let one = Leader::run("exec sleep 300");
        let start = process_start(one.0.id());
        assert!(start.is_some());
        assert_eq!(process_start(one.0.id()), start, "it stays the same");
        wait_until("the other program", || {
            process_command(one.0.id(), 100).as_deref() == Some("sleep 300")
        });
        assert_eq!(process_start(one.0.id()), start, "also when it becomes another program");
        assert_eq!(process_command(one.0.id(), 4).as_deref(), Some("slee"));
        assert_eq!(process_start(u32::MAX), None);
        assert_eq!(process_command(u32::MAX, 100), None);
    }

    #[test]
    fn one_that_has_ended_has_no_start() {
        let mut child = Command::new(shell()).args(["-c", "exit 3"]).spawn().unwrap();
        wait_for_child(child.id());
        assert!(stat_of(child.id()).is_some(), "it is there to be reaped");
        assert_eq!(process_start(child.id()), None);
        assert_eq!(child.wait().unwrap().code(), Some(3), "its code was left");
    }

    #[test]
    fn a_child_in_this_group_is_not_adopted() {
        // It has no group of its own: what is sent to its group would end these tests.
        let mut child = Command::new(shell()).args(["-c", "exec sleep 300"]).spawn().unwrap();
        let adopted = ProcessTree::adopt(child.id());
        let _ = child.kill();
        let _ = child.wait();
        assert!(adopted.is_err());
    }

    #[test]
    fn a_signal_reaches_the_whole_group() {
        let dir = TempDir::new("tree");
        let file = dir.path().join("pid");
        let leader = Leader::run(&format!("sleep 300 & echo $! > '{}'; wait", file.display()));
        let (tree, child) = (leader.tree(), pid_in(&file));
        assert!(tree.is_in(&living_groups().unwrap()));
        tree.signal(End::HangUp);
        wait_until("both to end", || leader.has_ended() && process_start(child).is_none());
        assert!(
            !tree.is_in(&living_groups().unwrap()),
            "there is nobody but what is to be reaped"
        );
    }

    #[test]
    fn who_outlives_the_program_is_still_in_its_group() {
        let dir = TempDir::new("outlives");
        let file = dir.path().join("pid");
        let stays = format!(
            "trap '' HUP; sleep 300 & echo $! > '{}'; trap - HUP; wait",
            file.display()
        );
        let leader = Leader::run(&stays);
        let (tree, child) = (leader.tree(), pid_in(&file));
        tree.signal(End::HangUp);
        wait_until("the program to end", || leader.has_ended());
        assert!(process_start(child).is_some(), "it does not mind");
        assert!(tree.is_in(&living_groups().unwrap()));
        tree.signal(End::Kill);
        wait_until("the other one to end", || process_start(child).is_none());
        assert!(!tree.is_in(&living_groups().unwrap()));
    }

    #[test]
    fn a_reaped_program_is_sent_nothing() {
        let leader = Leader::run("exec sleep 300");
        let mut tree = leader.tree();
        // As if: it still runs, which shows that nothing was sent.
        tree.reaped();
        assert!(tree.is_reaped());
        tree.signal(End::Kill);
        assert!(process_start(leader.0.id()).is_some());
        leader.tree().signal(End::Kill);
        wait_for_child(leader.0.id());
    }

    #[test]
    fn a_left_over_process_is_killed_only_if_it_is_the_one() {
        let leader = Leader::run("trap '' HUP TERM; i=0; while [ $i -lt 60 ]; do sleep 1; i=$((i+1)); done");
        let pid = leader.0.id();
        let start = process_start(pid).expect("a start");
        assert!(!kill_left_over(pid, start, |_| Some(start + 1)).unwrap());
        assert!(!kill_left_over(pid, start, |_| None).unwrap());
        assert!(process_start(pid).is_some(), "it still runs");
        assert!(kill_left_over(pid, start, process_start).unwrap());
        wait_for_child(pid);
        assert!(!kill_left_over(pid, start, process_start).unwrap(), "it is gone");
    }

    #[test]
    fn a_left_over_program_is_ended_with_what_it_started() {
        let dir = TempDir::new("left-group");
        let file = dir.path().join("pid");
        // Neither minds the hang-up that the end of their daemon sent them.
        let leader = Leader::run(&format!(
            "trap '' HUP; sleep 300 & echo $! > '{}'; wait",
            file.display()
        ));
        let child = pid_in(&file);
        let pid = leader.0.id();
        let start = process_start(pid).expect("a start");
        assert!(kill_left_over(pid, start, process_start).unwrap());
        wait_until("both to end", || leader.has_ended() && process_start(child).is_none());
    }

    #[test]
    fn of_a_left_over_program_that_leads_no_group_only_it_is_ended() {
        let dir = TempDir::new("left-member");
        let file = dir.path().join("pid");
        // It is in the group of a shell of the test's own, which is all that a broken rule could reach.
        let leader = Leader::run(&format!("sleep 300 & echo $! > '{}'; exec sleep 300", file.display()));
        let member = pid_in(&file);
        let start = process_start(member).expect("a start");
        assert!(kill_left_over(member, start, process_start).unwrap());
        wait_until("it to end", || process_start(member).is_none());
        assert!(!leader.has_ended());
    }
}
