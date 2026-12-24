//! The process around a [`Daemon`]: `stalldeck __daemon`, which a client starts (see
//! [`crate::runtime::autostart`]).
//!
//! It is the only one at its place, by a lock it holds until the system takes it back at the exit. Two
//! things rely on that. It removes a socket that a daemon which died left behind. And threads it leaves
//! behind on its way out can do no harm to the next daemon: that one cannot start before this process, and
//! all its threads with it, is gone.
//!
//! The lock is no longer one when somebody deletes its file, as a cleaner of old files may do. So nothing
//! that others could be using is touched on the strength of it alone: a socket that answers stays (see
//! `remove_leftover`), and on its way out a daemon removes the socket it has made and no other.
//!
//! A signal that asks it to end (`SIGTERM`, `SIGINT`) has it end as a client's request does.
//!
//! It stays in the folder it was started in, as a relative `CLAUDE_CONFIG_DIR`, `CODEX_HOME` or
//! `STALLDECK_LIMITS_DIR` counts from there for as long as it runs.

use super::log::{Event, Log};
use super::report::Report;
use super::{Config, Daemon, Deadlines};
use crate::config;
use crate::hub::{Hub, LogLevel};
use crate::kept;
use crate::layout;
use crate::limits::launch::TapSetup;
use crate::platform;
use crate::proto::DaemonOpts;
use crate::pty::DEFAULT_HISTORY;
use crate::runtime::{self, LEAVING, Place, looked_in};
use crate::stats::{self, Options};
use crate::wake::Wake;
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::thread;
use std::time::Duration;

/// How long the last lines of the log are waited for: a disk that does not answer holds up no exit.
const LOG_WITHIN: Duration = Duration::from_secs(1);

/// The flags a daemon is started with, by a client that was given them.
#[derive(clap::Args, Debug, Clone, PartialEq, Eq)]
pub struct Flags {
    /// Refresh interval of the stats in milliseconds.
    #[arg(long, default_value_t = 1000, value_parser = clap::value_parser!(u64).range(200..))]
    pub interval: u64,
    /// Lines of scrollback each pane keeps, from 100 to 100000. A full history of 5000 lines at
    /// 200 columns takes about 24 MB per pane.
    #[arg(
        long,
        value_name = "N",
        default_value_t = DEFAULT_HISTORY,
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(100..=100_000)
    )]
    pub history: usize,
    /// Do not send desktop notifications.
    #[arg(long)]
    pub no_notify: bool,
    /// Read agent data from this directory instead of $HOME.
    #[arg(long)]
    pub home: Option<PathBuf>,
    /// The daemon's socket, in place of the one in the runtime directory. STALLDECK_SOCKET does the
    /// same.
    #[arg(long, value_name = "PATH", global = true)]
    pub socket: Option<PathBuf>,
}

impl Flags {
    /// The command line, after the program, of a daemon with these flags that listens at `socket`,
    /// started by a client in the folder `cwd`. Every flag is spelled out, so that the daemon has no
    /// defaults of its own.
    pub fn daemon_args(&self, socket: &Path, cwd: &Path) -> Vec<OsString> {
        // One word each: a path may begin with a dash.
        let flag = |name: &str, value: OsString| {
            let mut arg = OsString::from(format!("--{name}="));
            arg.push(value);
            arg
        };
        let mut args = vec![
            "__daemon".into(),
            flag("socket", socket.into()),
            flag("interval", self.interval.to_string().into()),
            flag("history", self.history.to_string().into()),
        ];
        if self.no_notify {
            args.push("--no-notify".into());
        }
        if let Some(home) = &self.home {
            // Clients in other folders are told of it.
            args.push(flag("home", cwd.join(home).into()));
        }
        args
    }
}

/// Runs a daemon until it ends, which is until the process is to end: threads can be left behind, and
/// the lock is still held.
pub fn run(flags: &Flags) -> Result<()> {
    let log = Arc::new(Log::open(platform::state_dir(&platform::process_env).as_deref()));
    let ran = serve(flags, &log);
    if let Err(e) = &ran {
        let cause = e.chain().find_map(|e| e.downcast_ref::<io::Error>());
        log.note(Event::NotStarted(cause.map_or(ErrorKind::Other, io::Error::kind)));
    }
    ran
}

fn serve(flags: &Flags, log: &Arc<Log>) -> Result<()> {
    let place = Place::find(&platform::process_env, flags.socket.as_deref())?;
    place.prepare()?;
    let alone = runtime::lock(&place.pid_file(), LEAVING)?.ok_or_else(|| taken(&place))?;
    remove_leftover(&place)?;

    let hook = log.clone();
    std::panic::set_hook(Box::new(move |info| hook.note(Event::Panicked(info.into()))));
    let (reports, told) = channel();
    let (done, written) = channel::<()>();
    let follower = log.clone();
    thread::Builder::new()
        .name("log".into())
        .spawn(move || {
            follower.follow(&told);
            drop(done);
        })
        .context("cannot start the log's thread")?;
    // Before there is anything to end: a signal that comes meanwhile is seen to as soon as there is.
    let (running, started) = channel::<Arc<Daemon>>();
    platform::daemon_signals(move || {
        if let Ok(daemon) = started.recv() {
            daemon.shutdown();
        }
    })
    .context("cannot wait for signals")?;
    let daemon = Arc::new(Daemon::start(config(flags, &place, log.refused(), reports))?);
    let _ = running.send(daemon.clone());
    log.note(Event::Started);
    // What the log makes of a panic can be seen only with a real one.
    #[cfg(debug_assertions)]
    if std::env::var_os("STALLDECK_TEST_PANIC").is_some() {
        let _ = thread::Builder::new()
            .name("test".into())
            .spawn(|| panic!("the text of a pane"));
    }
    daemon.wait();
    daemon.remove_socket();
    let _ = written.recv_timeout(LOG_WITHIN);
    std::mem::forget(alone);
    Ok(())
}

fn taken(place: &Place) -> io::Error {
    let text = format!("a daemon is running already ({})", looked_in(place.socket()));
    io::Error::new(ErrorKind::AddrInUse, text)
}

/// Removes the socket of a daemon that is no more. To be called with the lock held. Should anybody
/// answer there all the same, a daemon whose lock file was deleted, it stays.
fn remove_leftover(place: &Place) -> Result<()> {
    if place.connect()?.is_some() {
        return Err(taken(place).into());
    }
    match std::fs::remove_file(place.socket()) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            Err(e).with_context(|| format!("cannot remove the old socket {}", place.socket().display()))
        }
        _ => Ok(()),
    }
}

/// What the stats thread is told: of the flags, and where the tap has the panes write.
fn stats_options(flags: &Flags, tap: &TapSetup) -> Options {
    Options {
        home: flags.home.clone(),
        desktop: !flags.no_notify,
        interval: Duration::from_millis(flags.interval),
        limits_dir: tap.enabled.then(|| tap.limits_dir.clone()),
    }
}

/// The folder a daemon reads the agents' data in, as `--home` would name it: the one it was given, else its own.
/// `None` when no `--home` could say it: without the flag `CLAUDE_CONFIG_DIR` and `CODEX_HOME` are honoured, which
/// may lead elsewhere.
fn home_read(flags: &Flags, env: platform::Env) -> Option<PathBuf> {
    flags.home.clone().or_else(|| {
        let moved = ["CLAUDE_CONFIG_DIR", "CODEX_HOME"]
            .into_iter()
            .any(|var| env(var).is_some());
        platform::home_dir(env).filter(|_| !moved)
    })
}

/// `no_log` says why there is no log, when that is to be told.
fn config(flags: &Flags, place: &Place, no_log: Option<String>, reports: Sender<Report>) -> Config {
    let wake = Arc::new(Wake::default());
    let (tap, notes) = TapSetup::from_env(flags.home.as_deref());
    let mut hub = Hub::new(stats::start(stats_options(flags, &tap), wake.clone()), wake);
    hub.desktop = !flags.no_notify;
    hub.history = flags.history;
    // The rest of the file is for the clients, which pass what it says of the daemon as flags. A wrong one is
    // told of here too: a client that started the daemon may be gone before its error is read.
    let loaded = config::load(&platform::process_env);
    if let Some(shares) = loaded.config.warn_at {
        hub.warn_limits_at(shares);
    }
    if let Some(why) = loaded.error {
        hub.alert(None, LogLevel::Warn, "configuration".into(), why);
    }
    hub.layouts_dir = platform::config_dir(&platform::process_env).map(|c| layout::dir(&c));
    hub.state_dir = platform::state_dir(&platform::process_env);
    if let Some(dir) = &hub.state_dir {
        let left = kept::leftovers(dir, &platform::process_start);
        hub.report_leftovers(left);
    }
    hub.tap = tap;
    // The path of the flag counts from the folder the daemon was started in, and a pane has its own.
    hub.socket = std::path::absolute(place.socket()).ok();
    for note in notes {
        hub.limits_note(note);
    }
    if let Some(why) = no_log {
        let body = format!("{why}; the daemon keeps none until it is started again with a directory of yours there");
        hub.alert(None, LogLevel::Warn, "no daemon.log".into(), body);
    }
    Config {
        socket: place.socket().to_path_buf(),
        hub,
        opts: DaemonOpts {
            home: home_read(flags, &platform::process_env).map(|home| home.to_string_lossy().into_owned()),
            interval_ms: flags.interval,
            history: u32::try_from(flags.history).unwrap_or(u32::MAX),
            notify: !flags.no_notify,
        },
        deadlines: Deadlines::default(),
        reports,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// The flags of the command line `args`.
    fn flags(args: &[&str]) -> Flags {
        #[derive(Parser)]
        struct Line {
            #[command(flatten)]
            flags: Flags,
        }
        Line::parse_from([&["stalldeck"], args].concat()).flags
    }

    #[test]
    fn a_daemon_tells_the_home_it_reads_also_without_the_flag() {
        let env = |moved: &'static str| {
            move |name: &str| match name {
                "HOME" => Some(OsString::from("/home/me")),
                _ => (name == moved).then(|| OsString::from("/elsewhere")),
            }
        };
        let other = flags(&["--home", "/other"]);
        assert_eq!(home_read(&flags(&[]), &env("")), Some("/home/me".into()));
        assert_eq!(home_read(&other, &env("")), Some("/other".into()));
        // Without the flag these take the agents' data elsewhere, which no `--home` can say.
        for moved in ["CLAUDE_CONFIG_DIR", "CODEX_HOME"] {
            assert_eq!(home_read(&flags(&[]), &env(moved)), None, "{moved}");
            assert_eq!(home_read(&other, &env(moved)), Some("/other".into()), "{moved}");
        }
    }

    /// A daemon tells its clients what its flags say. This is whether it does as they say.
    #[test]
    fn the_flags_reach_the_stats() {
        let dir = PathBuf::from("/run/limits");
        let tap = TapSetup {
            enabled: true,
            limits_dir: dir.clone(),
            ..TapSetup::off()
        };
        let given = flags(&["--home", "/other/home", "--no-notify", "--interval", "300"]);
        let options = stats_options(&given, &tap);
        assert_eq!(options.home, Some("/other/home".into()));
        assert!(!options.desktop);
        assert_eq!(options.interval, Duration::from_millis(300));
        assert_eq!(options.limits_dir, Some(dir.clone()));

        let off = TapSetup { enabled: false, ..tap };
        let options = stats_options(&flags(&[]), &off);
        assert_eq!(options.home, None);
        assert!(options.desktop);
        assert_eq!(options.interval, Duration::from_secs(1));
        assert_eq!(options.limits_dir, None, "nobody writes there");
    }
}
