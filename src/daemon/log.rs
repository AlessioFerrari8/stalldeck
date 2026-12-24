//! What the daemon writes down about itself, since it has no terminal to say it on (spec §4.1).
//!
//! The log is for fixed words, numbers and places in the code. No text that a program printed, that a
//! client sent or that stands in an error gets into it, and so [`Event`] has no room for one.

use super::report::Report;
use crate::platform;
use crate::wake::lock;
use chrono::{SecondsFormat, Utc};
use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// The file in the state directory.
const FILE: &str = "daemon.log";
/// How large the file gets, in bytes, before it is put aside as `daemon.log.1`, in place of the one
/// that was there.
const SIZE_MAX: u64 = 1 << 20;
/// What happens again and again gets a line only once in this time, with how often it was. So a program
/// that connects in a loop does not push everything else out of the log.
const AGAIN_AFTER: Duration = Duration::from_secs(60);

/// Something for the log.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Event {
    /// The daemon listens.
    Started,
    NotStarted(ErrorKind),
    Reported(Report),
    Panicked(PanicPlace),
}

/// Where a thread panicked. What it said is left out: it can quote what is on a screen.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PanicPlace {
    thread: String,
    code: String,
}

impl From<&PanicHookInfo<'_>> for PanicPlace {
    /// Of the thread that calls it, as a panic hook does.
    fn from(info: &PanicHookInfo) -> PanicPlace {
        PanicPlace {
            thread: std::thread::current().name().unwrap_or("without a name").into(),
            code: info.location().map(ToString::to_string).unwrap_or_default(),
        }
    }
}

impl fmt::Display for Event {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Event::Started => f.write_str("the daemon listens"),
            Event::NotStarted(kind) => write!(f, "the daemon did not start: {kind}"),
            Event::Reported(report) => report.fmt(f),
            Event::Panicked(PanicPlace { thread, code }) => write!(f, "thread {thread} panicked at {code}"),
        }
    }
}

impl Event {
    /// The event without what tells it from others of its kind: which client it was, or which thread.
    fn kind(&self) -> Event {
        match self.clone() {
            Event::Reported(Report::ClientDropped { why, .. }) => {
                Event::Reported(Report::ClientDropped { client: 0, why })
            }
            Event::Reported(Report::MessageSkipped { message, .. }) => {
                Event::Reported(Report::MessageSkipped { client: 0, message })
            }
            Event::Panicked(PanicPlace { code, .. }) => Event::Panicked(PanicPlace {
                thread: String::new(),
                code,
            }),
            other => other,
        }
    }
}

/// The log. Whatever goes wrong with it, the daemon goes on without.
pub struct Log(Mutex<Inner>);

struct Inner {
    /// `None` when there is no place for it.
    path: Option<PathBuf>,
    /// Why there is none.
    refused: Option<String>,
    file: Option<File>,
    /// What has a line already, by [`Event::kind`].
    told: HashMap<Event, Told>,
}

struct Told {
    /// When it can get the next line.
    again: Instant,
    /// How often it has happened since the last one.
    more: u64,
    /// The last time.
    last: Event,
}

impl Log {
    /// The log in the state directory `dir`, which is made when it is absent, and made private.
    pub fn open(dir: Option<&Path>) -> Log {
        let made = dir.map(make_state_dir).transpose();
        let path = dir.filter(|_| made.is_ok()).map(|dir| dir.join(FILE));
        Log(Mutex::new(Inner {
            path,
            refused: made.err().map(|e| e.to_string()),
            file: None,
            told: HashMap::new(),
        }))
    }

    /// What is wrong with the directory it was given, when there is no log for that.
    pub fn refused(&self) -> Option<String> {
        lock(&self.0).refused.clone()
    }

    /// Writes `event` down, or counts it when one of its kind was just written.
    pub fn note(&self, event: Event) {
        lock(&self.0).note(event, Instant::now());
    }

    /// Writes down what is reported until the daemon has ended, or nobody is left to report.
    pub fn follow(&self, reports: &Receiver<Report>) {
        loop {
            let due = lock(&self.0).catch_up(Instant::now());
            let next = match due {
                None => reports.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(at) => reports.recv_timeout(at.saturating_duration_since(Instant::now())),
            };
            match next {
                Err(RecvTimeoutError::Timeout) => {}
                Ok(report) if report != Report::Ended => self.note(Event::Reported(report)),
                last => {
                    let mut inner = lock(&self.0);
                    inner.write_counts(|_| true);
                    if let Ok(ended) = last {
                        inner.write(&Event::Reported(ended), 0);
                    }
                    return;
                }
            }
        }
    }
}

fn make_state_dir(dir: &Path) -> io::Result<()> {
    if let Some(above) = dir.parent() {
        std::fs::create_dir_all(above)?;
    }
    // Made by hand or out of a backup it may be open, and without a log nobody would ever learn why.
    platform::close_own_dir(dir);
    platform::ensure_private_dir(dir)
}

impl Inner {
    fn note(&mut self, event: Event, now: Instant) {
        self.catch_up(now);
        let kind = event.kind();
        if let Some(told) = self.told.get_mut(&kind) {
            told.more += 1;
            told.last = event;
            return;
        }
        self.write(&event, 0);
        let told = Told {
            again: now + AGAIN_AFTER,
            more: 0,
            last: event,
        };
        self.told.insert(kind, told);
    }

    /// Writes the counts that are due. Returns when the next one is.
    fn catch_up(&mut self, now: Instant) -> Option<Instant> {
        self.write_counts(|told| told.again <= now);
        self.told.retain(|_, told| {
            let due = told.again <= now;
            let goes_on = told.more > 0;
            if due {
                told.again = now + AGAIN_AFTER;
                told.more = 0;
            }
            !due || goes_on
        });
        self.told.values().filter(|t| t.more > 0).map(|t| t.again).min()
    }

    fn write_counts(&mut self, due: impl Fn(&Told) -> bool) {
        let counted = self.told.values().filter(|t| t.more > 0 && due(t));
        let counted: Vec<(Event, u64)> = counted.map(|t| (t.last.clone(), t.more)).collect();
        for (last, more) in counted {
            self.write(&last, more);
        }
    }

    /// One line. `more` is how often it has happened since the last one like it, this time included.
    fn write(&mut self, event: &Event, more: u64) {
        let at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let count = if more > 0 {
            format!(" ({more} times since the last such line)")
        } else {
            String::new()
        };
        // Several daemons can have one log.
        let line = format!("{at} {} {event}{count}\n", std::process::id());
        // There is nobody to tell that it failed.
        let _ = self.append(line.as_bytes());
    }

    fn append(&mut self, line: &[u8]) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if !fits(self.file.as_ref(), line) {
            // Not open yet, or another daemon may have put the full one aside already.
            self.file = Some(platform::append_private_file(path)?);
            if !fits(self.file.as_ref(), line) {
                std::fs::rename(path, path.with_extension("log.1"))?;
                self.file = Some(platform::append_private_file(path)?);
            }
        }
        self.file.as_mut().map_or(Ok(()), |file| file.write_all(line))
    }
}

fn fits(file: Option<&File>, line: &[u8]) -> bool {
    let len = file.and_then(|f| f.metadata().ok()).map(|m| m.len());
    len.is_some_and(|len| len + line.len() as u64 <= SIZE_MAX)
}

#[cfg(test)]
mod tests {
    use super::super::report::Why;
    use super::*;
    use crate::platform::testing::{TempDir, mode_of, set_mode, symlink};
    use std::sync::mpsc::channel;

    fn dropped(client: u64, why: Why) -> Event {
        Event::Reported(Report::ClientDropped { client, why })
    }

    /// The lines of the log in `dir`, without the time and the process at their beginning.
    fn lines(dir: &Path) -> Vec<String> {
        let text = std::fs::read_to_string(dir.join(FILE)).unwrap_or_default();
        let pid = std::process::id().to_string();
        let line = |line: &str| {
            let (at, rest) = line.split_once(' ').unwrap();
            at.parse::<chrono::DateTime<Utc>>().expect("a time");
            rest.strip_prefix(&pid).expect("the process").trim_start().to_string()
        };
        text.lines().map(line).collect()
    }

    #[test]
    fn a_log_is_private_and_goes_on_where_it_was() {
        let base = TempDir::new("log-private");
        // Not even the directory above is there.
        let dir = base.path().join("local/state");
        Log::open(Some(&dir)).note(Event::Started);
        Log::open(Some(&dir)).note(Event::NotStarted(ErrorKind::AddrInUse));
        assert_eq!(
            lines(&dir),
            ["the daemon listens", "the daemon did not start: address in use"]
        );
        assert_eq!(mode_of(&dir).unwrap_or(0o700), 0o700);
        assert_eq!(mode_of(&dir.join(FILE)).unwrap_or(0o600), 0o600);
    }

    #[test]
    fn a_log_that_cannot_be_written_stops_nobody() {
        Log::open(None).note(Event::Started);
        let base = TempDir::new("log-nowhere");
        let file = base.path().join("file");
        std::fs::write(&file, "").unwrap();
        for dir in [file.clone(), file.join("state")] {
            Log::open(Some(&dir)).note(Event::Started);
        }
        // It went away meanwhile.
        let gone = base.path().join("gone");
        let log = Log::open(Some(&gone));
        std::fs::remove_dir(&gone).unwrap();
        log.note(Event::Started);
    }

    /// Made by hand, by an older tool or out of a backup: what lies in it is as private as in a new one.
    #[test]
    fn a_state_directory_that_others_can_enter_is_closed_to_them() {
        let base = TempDir::new("log-open");
        for mode in [0o755, 0o750, 0o1777] {
            let dir = base.path().join(format!("{mode:o}"));
            std::fs::create_dir(&dir).unwrap();
            set_mode(&dir, mode).unwrap();
            Log::open(Some(&dir)).note(Event::Started);
            assert_eq!(mode_of(&dir).unwrap_or(0o700), 0o700);
            assert_eq!(lines(&dir), ["the daemon listens"], "{mode:o}");
        }
    }

    #[test]
    fn a_log_without_a_place_says_why() {
        assert_eq!(
            Log::open(None).refused(),
            None,
            "there is no home, which is no fault of a directory"
        );
        let base = TempDir::new("log-link");
        let [theirs, link] = ["theirs", "link"].map(|name| base.path().join(name));
        std::fs::create_dir(&theirs).unwrap();
        set_mode(&theirs, 0o755).unwrap();
        assert_eq!(Log::open(Some(&base.path().join("new"))).refused(), None);
        if symlink(&theirs, &link).is_err() {
            return;
        }
        let log = Log::open(Some(&link));
        log.note(Event::Started);
        let refused = log.refused().expect("a symlink is not followed");
        assert!(
            refused.contains(&link.display().to_string()) && refused.contains("symlink"),
            "{refused}"
        );
        assert_eq!(mode_of(&theirs).unwrap_or(0o755), 0o755, "it is left as it is");
        assert_eq!(std::fs::read_dir(&theirs).unwrap().count(), 0);
    }

    #[test]
    fn what_happens_in_a_loop_is_counted() {
        let dir = TempDir::new("log-loop");
        let dir = dir.path().join("state");
        let log = Log::open(Some(&dir));
        let mut inner = lock(&log.0);
        let from = Instant::now();
        assert_eq!(inner.catch_up(from), None);
        // Two kinds that take turns.
        for n in 0..500 {
            let now = from + Duration::from_millis(n);
            inner.note(dropped(2 * n, Why::TooManySilent), now);
            inner.note(dropped(2 * n + 1, Why::Silent), now);
        }
        let first = [
            "client 0 was dropped: too many others had not said who they are",
            "client 1 was dropped: it did not say who it is",
        ];
        assert_eq!(lines(&dir), first);
        let due = inner
            .catch_up(from + Duration::from_secs(1))
            .expect("the counts are due");
        assert_eq!(due, from + AGAIN_AFTER);
        inner.catch_up(due + Duration::from_secs(1));
        let mut counted = lines(&dir).split_off(2);
        counted.sort();
        let times = "(499 times since the last such line)";
        assert_eq!(
            counted,
            [
                format!("client 998 was dropped: too many others had not said who they are {times}"),
                format!("client 999 was dropped: it did not say who it is {times}"),
            ]
        );
        // It goes on: no new line before its time. Once it has stopped, the next one is news again.
        let again = due + Duration::from_secs(2);
        inner.note(dropped(1000, Why::Silent), again);
        assert_eq!(lines(&dir).len(), 4);
        let later = again + 2 * AGAIN_AFTER;
        assert_eq!(inner.catch_up(later), None);
        assert_eq!(lines(&dir).len(), 5);
        inner.catch_up(later + 2 * AGAIN_AFTER);
        assert_eq!(lines(&dir).len(), 5);
        inner.note(dropped(1001, Why::Silent), later + 2 * AGAIN_AFTER);
        assert_eq!(lines(&dir)[5], "client 1001 was dropped: it did not say who it is");
    }

    #[test]
    fn the_counts_are_written_before_the_end() {
        let dir = TempDir::new("log-end");
        let dir = dir.path().join("state");
        let skipped = |client| Report::MessageSkipped {
            client,
            message: "Panes",
        };
        for ends in [true, false] {
            let _ = std::fs::remove_dir_all(&dir);
            let (tell, told) = channel();
            for client in [4, 5, 6] {
                tell.send(skipped(client)).unwrap();
            }
            if ends {
                tell.send(Report::Ended).unwrap();
                // From a thread that was left behind: not waited for.
                tell.send(skipped(7)).unwrap();
            } else {
                drop(tell);
            }
            Log::open(Some(&dir)).follow(&told);
            let mut expected = vec![
                "a message to client 4 was too large to be sent: Panes",
                "a message to client 6 was too large to be sent: Panes (2 times since the last such line)",
            ];
            expected.extend(ends.then_some("the daemon has ended"));
            assert_eq!(lines(&dir), expected);
        }
    }

    #[test]
    fn a_full_log_is_put_aside() {
        let dir = TempDir::new("log-full");
        let dir = dir.path().join("state");
        assert_eq!(SIZE_MAX, 1024 * 1024);
        // Two daemons with one log.
        let logs = [Log::open(Some(&dir)), Log::open(Some(&dir))];
        logs.iter().for_each(|log| log.note(Event::Started));
        let len = |name: &str| std::fs::metadata(dir.join(name)).unwrap().len();
        let line = len(FILE) / 2;
        let full = File::options().append(true).open(dir.join(FILE)).unwrap();
        full.set_len(SIZE_MAX - line).unwrap();
        let ended = Event::Reported(Report::Ended);
        let write = |log: &Log| lock(&log.0).write(&Event::Started, 0);
        write(&logs[0]);
        assert_eq!(len(FILE), SIZE_MAX, "one more fits");
        logs[0].note(ended.clone());
        assert_eq!(lines(&dir), ["the daemon has ended"]);
        assert_eq!(len("daemon.log.1"), SIZE_MAX);
        // The other one still has the full file, and does not put the new one aside.
        logs[1].note(ended);
        assert_eq!(lines(&dir).len(), 2);
        assert_eq!(len("daemon.log.1"), SIZE_MAX);
        assert_eq!(mode_of(&dir.join(FILE)).unwrap_or(0o600), 0o600);
    }
}
