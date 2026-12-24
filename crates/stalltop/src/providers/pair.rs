//! Which log each running Codex or Gemini process writes. Neither agent says so, so it is told from the times:
//! a log that was last written before a process started is none of its own, and a process that was not told to
//! resume one has made its log itself.

use crate::procfs::{ProcInfo, ProcessTable};
use chrono::{DateTime, TimeDelta, Utc};
use std::collections::HashSet;
use std::path::PathBuf;

/// How much earlier than its process a time in a log may be and still count as after it: the two are taken
/// with clocks of different grain.
pub(crate) const SLACK: TimeDelta = TimeDelta::seconds(1);

/// A running process, in the folder that it shares with the others it is paired with.
#[derive(Debug)]
pub struct Writer<'a> {
    pub info: &'a ProcInfo,
    /// `None` when the system does not say when it started: then no log is too old for it.
    pub started: Option<DateTime<Utc>>,
    /// Whether it was told to go on with an earlier session.
    pub resumes: bool,
    /// The log it had at the last poll; after [`pair`], the one it has now.
    pub log: Option<PathBuf>,
}

/// A log of a session in that folder.
#[derive(Debug)]
pub struct Log {
    pub path: PathBuf,
    /// Its session: one chat can be in several files.
    pub id: Option<String>,
    pub started: Option<DateTime<Utc>>,
    pub modified: DateTime<Utc>,
}

impl<'a> Writer<'a> {
    pub fn new(info: &'a ProcInfo, procs: &dyn ProcessTable, resumes: bool, log: Option<PathBuf>) -> Self {
        Writer {
            started: procs.started_at(info.pid),
            info,
            resumes,
            log,
        }
    }

    /// Whether its command line names the session of `log`, as `codex resume <id>` does.
    fn names(&self, log: &Log) -> bool {
        log.id.as_ref().is_some_and(|id| self.info.argv.contains(id))
    }

    fn can_write(&self, log: &Log) -> bool {
        let Some(started) = self.started.map(|t| t - SLACK) else {
            return true;
        };
        // A session that is named is this one's from the start, before anything is written to it.
        self.names(log) || (log.modified >= started && (self.resumes || log.started.is_none_or(|t| t >= started)))
    }
}

/// Gives each of the `writers` of one folder its log among `logs`, or none. A process that is alone there has
/// whichever was written last, so that it is followed into a new session. Where several run, each keeps what
/// it has, and a log that is nobody's goes to the process that started last before it did.
pub fn pair(writers: &mut [Writer], logs: &[Log]) {
    writers.sort_by_key(|w| (w.info.start_time, w.info.pid));
    let mut logs: Vec<&Log> = logs.iter().collect();
    // Of a session that is in several files, the one written last.
    logs.sort_by_key(|l| std::cmp::Reverse(l.modified));
    let mut sessions = HashSet::new();
    logs.retain(|l| l.id.as_ref().is_none_or(|id| sessions.insert(id)));
    if let [only] = writers {
        only.log = logs.iter().find(|l| only.can_write(l)).map(|l| l.path.clone());
        return;
    }
    logs.sort_by_key(|l| l.started);

    let mut taken = HashSet::new();
    for w in writers.iter_mut() {
        let kept = w
            .log
            .take()
            .filter(|path| logs.iter().any(|l| l.path == *path && w.can_write(l)));
        w.log = kept.filter(|path| taken.insert(path.clone()));
    }
    for w in writers.iter_mut().filter(|w| w.log.is_none()) {
        let named = logs.iter().find(|l| w.names(l) && !taken.contains(&l.path));
        w.log = named.map(|l| l.path.clone());
        taken.extend(w.log.clone());
    }
    for log in logs.iter().filter(|l| !taken.contains(&l.path)) {
        let before = |w: &Writer| w.started.zip(log.started).is_some_and(|(w, l)| w <= l);
        let free = |w: &Writer| w.log.is_none() && w.can_write(log);
        let at = writers.iter().rposition(|w| free(w) && before(w));
        if let Some(at) = at.or_else(|| writers.iter().position(free)) {
            writers[at].log = Some(log.path.clone());
        }
    }
}

/// A process table that knows when each process started.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    pub struct Started(pub Vec<(ProcInfo, DateTime<Utc>)>);

    impl ProcessTable for Started {
        fn get(&self, pid: u32) -> Option<ProcInfo> {
            self.all().into_iter().find(|p| p.pid == pid)
        }

        fn all(&self) -> Vec<ProcInfo> {
            self.0.iter().map(|(p, _)| p.clone()).collect()
        }

        fn started_at(&self, pid: u32) -> Option<DateTime<Utc>> {
            self.0.iter().find(|(p, _)| p.pid == pid).map(|(_, at)| *at)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(sec: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + sec, 0).unwrap()
    }

    fn info(pid: u32, argv: &[&str]) -> ProcInfo {
        ProcInfo {
            pid,
            ppid: 1,
            start_time: u64::from(pid),
            argv: argv.iter().map(|a| a.to_string()).collect(),
            cwd: None,
        }
    }

    /// The writer of a process that started at `sec`.
    fn writer(info: &ProcInfo, sec: i64) -> Writer<'_> {
        Writer {
            info,
            started: Some(at(sec)),
            resumes: info.argv.iter().any(|a| a == "resume"),
            log: None,
        }
    }

    fn log(id: &str, started: i64, modified: i64) -> Log {
        Log {
            path: id.into(),
            id: Some(id.into()),
            started: Some(at(started)),
            modified: at(modified),
        }
    }

    /// The log of each writer, by pid.
    fn logs_of(writers: &[Writer]) -> Vec<(u32, Option<String>)> {
        let mut of: Vec<_> = writers
            .iter()
            .map(|w| (w.info.pid, w.log.as_ref().map(|p| p.display().to_string())))
            .collect();
        of.sort();
        of
    }

    fn has(pid: u32, id: &str) -> (u32, Option<String>) {
        (pid, Some(id.into()))
    }

    #[test]
    fn a_log_older_than_a_process_is_not_its_own() {
        let fresh = info(1, &["codex"]);
        let mut writers = [writer(&fresh, 100)];
        // One that ended before, and one that another program still writes, made before this one started.
        pair(&mut writers, &[log("ended", 10, 50), log("elsewhere", 20, 200)]);
        assert_eq!(logs_of(&writers), [(1, None)]);

        let resumed = info(1, &["codex", "resume", "--last"]);
        let mut writers = [writer(&resumed, 100)];
        pair(&mut writers, &[log("ended", 10, 50)]);
        assert_eq!(logs_of(&writers), [(1, None)], "not before it is written to");
        pair(&mut writers, &[log("ended", 10, 101)]);
        assert_eq!(logs_of(&writers), [has(1, "ended")]);
    }

    #[test]
    fn a_session_that_the_command_line_names_is_that_processes_at_once() {
        let one = info(1, &["codex", "resume", "a"]);
        let two = info(2, &["codex", "resume", "b"]);
        let mut writers = [writer(&one, 100), writer(&two, 100)];
        pair(&mut writers, &[log("b", 10, 20), log("a", 30, 40)]);
        assert_eq!(logs_of(&writers), [has(1, "a"), has(2, "b")]);
    }

    #[test]
    fn processes_in_one_folder_keep_their_own_logs() {
        let (one, two) = (info(1, &["codex"]), info(2, &["codex"]));
        let mut writers = [writer(&one, 100), writer(&two, 200)];
        // Only the second has been given something to do.
        pair(&mut writers, &[log("second", 201, 210)]);
        assert_eq!(logs_of(&writers), [(1, None), has(2, "second")]);
        pair(&mut writers, &[log("second", 201, 300), log("first", 101, 310)]);
        assert_eq!(logs_of(&writers), [has(1, "first"), has(2, "second")]);
        // Whichever writes last.
        pair(&mut writers, &[log("second", 201, 400), log("first", 101, 320)]);
        assert_eq!(logs_of(&writers), [has(1, "first"), has(2, "second")]);
    }

    #[test]
    fn a_process_that_is_alone_is_followed_into_a_new_session() {
        let one = info(1, &["codex"]);
        let mut writers = [writer(&one, 100)];
        pair(&mut writers, &[log("first", 101, 110)]);
        pair(&mut writers, &[log("first", 101, 110), log("new", 150, 160)]);
        assert_eq!(logs_of(&writers), [has(1, "new")]);
    }

    #[test]
    fn one_session_in_two_files_goes_to_one_process() {
        let (one, two) = (info(1, &["gemini"]), info(2, &["gemini"]));
        let mut writers = [writer(&one, 100), writer(&two, 100)];
        let copy = |path: &str, modified| Log {
            path: path.into(),
            ..log("same", 101, modified)
        };
        pair(&mut writers, &[copy("old.json", 110), copy("new.jsonl", 120)]);
        assert_eq!(logs_of(&writers), [(1, None), has(2, "new.jsonl")]);
    }
}
