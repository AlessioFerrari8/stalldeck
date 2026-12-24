//! The runtime directory: where the daemon's socket and the limits files live (spec §4.2), and how a
//! client comes to a daemon there, or starts one (spec §4.3).
//!
//! **Two lock files** lie beside the socket. They are only ever locked, never read or written, and
//! nobody removes them.
//! - `daemon.lock` is held by a client while it starts a daemon, so that only one does at a time.
//! - `daemon.pid` is held by the daemon as long as it lives, so that there is only one. Who gets it knows
//!   that a socket which is there was left behind.
//!
//! **A client removes nothing**, least of all a socket that does not answer: another client may have
//! just started the daemon that is about to listen there. The daemon does it, with its lock held.

use crate::platform::{self, Env};
use crate::transport::{Conn, ConnectError};
use anyhow::{Context, Result, bail};
use std::ffi::OsStr;
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

/// The daemon's socket, in the runtime directory.
pub const SOCKET: &str = "sock";
/// The variable that tells the programs in a pane whose pane it is: the socket of its daemon, as an absolute
/// path. A deck that finds its own daemon there would be drawn in one of the panes it draws.
pub const PANE_OF: &str = "STALLDECK_PANE_OF";
/// The limits tap's directory, in the runtime directory (spec §6.5).
pub const LIMITS: &str = "limits";

/// Creates the private directory `path` or checks the one there (spec §4.2).
pub fn ensure_dir(path: &Path) -> io::Result<()> {
    platform::ensure_private_dir(path)
}

/// Where the daemon's socket is: `flag` (`--socket`), else `STALLDECK_SOCKET`, else `sock` in
/// the runtime directory. A path the system cannot bind is an error that names the limit.
pub fn socket_path(env: Env, flag: Option<&Path>) -> Result<PathBuf> {
    let path = match flag {
        Some(flag) if flag.as_os_str().is_empty() => bail!("--socket was given an empty path"),
        Some(flag) => flag.to_path_buf(),
        None => match env("STALLDECK_SOCKET").filter(|v| !v.is_empty()) {
            Some(value) => PathBuf::from(value),
            None => match platform::runtime_dir(env) {
                Some(dir) => dir.join(SOCKET),
                None => bail!("no runtime directory: {}", platform::config_dir_missing()),
            },
        },
    };
    platform::check_socket_path(&path)?;
    Ok(path)
}

fn dir_of(socket: &Path) -> &Path {
    let dir = socket.parent().filter(|d| !d.as_os_str().is_empty());
    dir.unwrap_or(Path::new("."))
}

/// The directory a client looked in for `socket`, for `stalldeck ls` and every "not found"
/// message, so that two clients that disagree about it show why.
pub fn looked_in(socket: &Path) -> String {
    format!("looked in {}", dir_of(socket).display())
}

/// The message for a socket with no daemon behind it.
pub fn no_daemon(socket: &Path) -> String {
    format!("no daemon is running ({})", looked_in(socket))
}

/// How long to leave a lock or a socket alone that was not to be had.
pub const RETRY: Duration = Duration::from_millis(25);
/// How long a daemon that has removed its socket is given to be gone. It waits for the programs in its panes to
/// clean up, which is over in four seconds at the very most (see [`crate::daemon`]).
pub const LEAVING: Duration = Duration::from_secs(5);

/// A lock file that is held, until this is dropped.
#[derive(Debug)]
pub struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        // To close it would do only when no other handle is left, and a program that another thread is
        // starting has a copy for a moment.
        let _ = self.0.unlock();
    }
}

/// Locks the file at `path`, which is made when it is absent. `None` when somebody else had it all the
/// time for `limit`; there is no limit to a wait of the system's own, so it is asked again and again.
pub fn lock(path: &Path, limit: Duration) -> io::Result<Option<Lock>> {
    let until = Instant::now() + limit;
    let file = platform::open_lock_file(path)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(Lock(file))),
            Err(TryLockError::WouldBlock) if Instant::now() >= until => return Ok(None),
            Err(TryLockError::WouldBlock) => std::thread::sleep(RETRY),
            Err(TryLockError::Error(e)) => {
                return Err(io::Error::new(e.kind(), format!("cannot lock {}: {e}", path.display())));
            }
        }
    }
}

/// Where a daemon is, or would be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Place {
    socket: PathBuf,
    /// Whether the socket is the one in the runtime directory, which is stalldeck's own and is to be
    /// private. The directory of another one is the user's. Nothing else depends on it.
    own_dir: bool,
}

impl Place {
    /// The place [`socket_path`] finds. A client and the daemon it starts find the same one, since the
    /// daemon has the client's environment.
    pub fn find(env: Env, flag: Option<&Path>) -> Result<Place> {
        let socket = socket_path(env, flag)?;
        let own = platform::runtime_dir(env).map(|dir| dir.join(SOCKET));
        Ok(Place {
            own_dir: own.as_ref() == Some(&socket),
            socket,
        })
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Whether this process runs in a pane of the daemon that listens here, however the path is spelled. Not
    /// in one that a daemon which is gone has left behind.
    pub fn is_around(&self, env: Env) -> bool {
        // The socket that is reached, through whatever links.
        let reached = |socket: &Path| platform::socket_id(&std::fs::canonicalize(socket).ok()?);
        let around = env(PANE_OF).and_then(|socket| reached(Path::new(&socket)));
        around.is_some() && around == reached(&self.socket)
    }

    /// Held by a client that starts a daemon.
    pub fn lock_file(&self) -> PathBuf {
        self.beside("lock")
    }

    /// Held by the daemon as long as it lives.
    pub fn pid_file(&self) -> PathBuf {
        self.beside("pid")
    }

    /// The files go by the socket's name alone, whatever this process takes for the runtime directory and
    /// however the path is spelled: with others, two daemons could be at one socket. Those of [`SOCKET`]
    /// have the names of spec §4.3. Any other has its own in them, since a directory of the user's can
    /// have the sockets of several daemons. One called `daemon` beside a `sock` would have the same
    /// ones: the second of the two does not start.
    fn beside(&self, ending: &str) -> PathBuf {
        let name = self.socket.file_name().filter(|name| *name != SOCKET);
        let mut file = name.unwrap_or(OsStr::new("daemon")).to_os_string();
        file.push(format!(".{ending}"));
        dir_of(&self.socket).join(file)
    }

    /// Makes the directory ready for a daemon, or refuses it when another user could get at the socket.
    /// One of the user's own has to be there, and is not changed.
    pub fn prepare(&self) -> io::Result<()> {
        let dir = dir_of(&self.socket);
        if self.own_dir {
            ensure_dir(dir)
        } else {
            platform::is_safe_dir(dir)
        }
    }

    /// The checks of `prepare`, for who starts nothing and so makes nothing either. Whether there is a
    /// directory at all.
    pub fn is_there(&self) -> io::Result<bool> {
        let dir = dir_of(&self.socket);
        let checked = if self.own_dir {
            platform::is_private_dir(dir)
        } else {
            platform::is_safe_dir(dir)
        };
        match checked {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            checked => checked.map(|()| true),
        }
    }

    /// Connects to the daemon here. `None` when there is none, or none yet. Another user's program that
    /// listens here is an error.
    pub fn connect(&self) -> io::Result<Option<Conn>> {
        let (kind, text) = match Conn::connect(&self.socket) {
            Ok(conn) if conn.peer_is_me() => return Ok(Some(conn)),
            Err(ConnectError::NotThere) => return Ok(None),
            Err(ConnectError::Other(e)) => (e.kind(), e.to_string()),
            Ok(_) => {
                let text = format!("refusing {}: another user listens there", self.socket.display());
                (io::ErrorKind::PermissionDenied, text)
            }
        };
        Err(io::Error::new(kind, format!("{text} ({})", looked_in(&self.socket))))
    }

    /// As `connect`, for who is to rely on it that there is none. A daemon whose socket is not there
    /// is given `leaving` to be gone: it removes that before it ends. One that stays had its socket
    /// taken away, by a cleaner of old files for example, which is an error: nobody can get to it, and
    /// no other one can start.
    pub fn find_daemon(&self, leaving: Duration) -> Result<Option<Conn>> {
        let until = Instant::now() + leaving;
        loop {
            if let Some(conn) = self.connect()? {
                return Ok(Some(conn));
            }
            if !is_held(&self.pid_file())? {
                return Ok(None);
            }
            if Instant::now() >= until {
                let (dir, socket) = (dir_of(&self.socket).display(), self.socket.display());
                // As `daemon_args` spells it. The lock tells that it is held, not by which process.
                bail!(
                    "a daemon is running but its socket is gone ({dir}), so nothing can reach it: end its process, \
                     and its panes with it, with kill; pgrep -f '__daemon --socket={socket}' finds it"
                );
            }
            std::thread::sleep(RETRY);
        }
    }
}

/// Whether somebody holds the lock file at `path`. It is not made when it is absent.
fn is_held(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        // Let go of at once: it is the daemon's.
        _ => lock(path, Duration::ZERO).map(|lock| lock.is_none()),
    }
}

/// How long a client that starts a daemon waits (spec §4.3).
#[derive(Debug, Clone, Copy)]
pub struct StartLimits {
    /// For another client that is starting one.
    pub lock: Duration,
    /// For a daemon that is on its way out to be gone.
    pub leaving: Duration,
    /// For the daemon to listen.
    pub listen: Duration,
}

impl Default for StartLimits {
    fn default() -> StartLimits {
        StartLimits {
            lock: Duration::from_secs(5),
            leaving: LEAVING,
            listen: Duration::from_secs(3),
        }
    }
}

/// What came of [`autostart`].
#[derive(Debug)]
pub struct Connected {
    /// Nothing has been said on it yet.
    pub conn: Conn,
    /// Whether this call started the daemon.
    pub started: bool,
}

/// Connects to the daemon at `place`, and starts one with `daemon` when there is none. Of several that
/// do so at once one starts it, and all get to the same one. The order of the steps is what keeps a
/// second daemon from being started, and a live socket from being removed (spec §4.3).
pub fn autostart(place: &Place, daemon: &mut Command, limits: StartLimits) -> Result<Connected> {
    place.prepare()?;
    if let Some(conn) = place.connect()? {
        return Ok(Connected { conn, started: false });
    }
    let file = place.lock_file();
    let Some(_starting) = lock(&file, limits.lock)? else {
        bail!(
            "another stalldeck has been starting a daemon for {:?} and still holds {}",
            limits.lock,
            file.display()
        );
    };
    // Who had the lock before may have started one.
    if let Some(conn) = place.find_daemon(limits.leaving)? {
        return Ok(Connected { conn, started: false });
    }
    let mut child = platform::spawn_detached(daemon)
        .with_context(|| format!("cannot start a daemon ({})", looked_in(&place.socket)))?;
    let until = Instant::now() + limits.listen;
    loop {
        // Asked first, so that whoever listens when it has ended is found.
        let ended = child.try_wait()?;
        if let Some(conn) = place.connect()? {
            reap(child);
            return Ok(Connected { conn, started: true });
        }
        let looked_in = looked_in(&place.socket);
        if let Some(status) = ended {
            bail!(
                "the daemon ended while it was starting ({status}); `daemon.log` in stalldeck's state directory \
                 may say why ({looked_in})"
            );
        }
        if Instant::now() >= until {
            bail!("the daemon does not listen after {:?} ({looked_in})", limits.listen);
        }
        std::thread::sleep(RETRY);
    }
}

/// As [`autostart`], for who starts none: the daemon at `place`, which has to be there.
pub fn running(place: &Place) -> Result<Connected> {
    if place.is_there()?
        && let Some(conn) = place.find_daemon(LEAVING)?
    {
        return Ok(Connected { conn, started: false });
    }
    bail!("{}: start one with stalldeck", no_daemon(place.socket()))
}

/// Takes note of the end of a daemon that this process started, whenever that is: a deck can outlive it, and
/// it would stay in the list of processes as one that ended and nobody asked about.
fn reap(mut child: Child) {
    // Without the thread it stays there until the deck ends, which does no harm.
    let _ = std::thread::Builder::new()
        .name("daemon-end".into())
        .spawn(move || child.wait());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::SOCKET_PATH_MAX;
    use crate::platform::testing::{TempDir, in_thread, mode_of, set_mode, symlink};
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let vars: Vec<(String, String)> = vars.iter().map(|&(k, v)| (k.into(), v.into())).collect();
        move |name: &str| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.into())
    }

    #[test]
    fn socket_path_honours_the_override() {
        let e = env(&[("STALLDECK_SOCKET", "/from/env/sock")]);
        assert_eq!(socket_path(&e, None).unwrap(), PathBuf::from("/from/env/sock"));
        // The flag comes before the variable.
        let flag = Path::new("/from/flag/sock");
        assert_eq!(socket_path(&e, Some(flag)).unwrap(), flag);
        assert_eq!(socket_path(&env(&[]), Some(flag)).unwrap(), flag);

        // Exactly at the limit is fine; one byte more names the limit and the path.
        let at_limit = format!("/{}", "s".repeat(SOCKET_PATH_MAX - 1));
        assert_eq!(
            socket_path(&env(&[]), Some(Path::new(&at_limit))).unwrap(),
            PathBuf::from(&at_limit)
        );
        let long = format!("{at_limit}s");
        for err in [
            socket_path(&env(&[]), Some(Path::new(&long))).unwrap_err(),
            socket_path(&env(&[("STALLDECK_SOCKET", &long)]), None).unwrap_err(),
        ] {
            let msg = format!("{err:#}");
            assert!(msg.contains(&SOCKET_PATH_MAX.to_string()), "{msg}");
            assert!(msg.contains(&long), "{msg}");
        }

        // An empty variable counts as unset; an empty flag is a mistake.
        // `XDG_RUNTIME_DIR` is set so that Linux looks at nothing on disk.
        let unset = socket_path(&env(&[("XDG_RUNTIME_DIR", "/x")]), None).unwrap();
        let empty = socket_path(&env(&[("XDG_RUNTIME_DIR", "/x"), ("STALLDECK_SOCKET", "")]), None).unwrap();
        assert_eq!(empty, unset);
        assert_eq!(unset.file_name().unwrap(), SOCKET);
        assert!(socket_path(&env(&[]), Some(Path::new(""))).is_err());
    }

    #[test]
    fn not_found_messages_name_the_directory() {
        let socket = Path::new("/run/user/1000/stalldeck/sock");
        for msg in [no_daemon(socket), looked_in(socket)] {
            assert!(msg.contains("/run/user/1000/stalldeck"), "{msg}");
        }
        assert!(no_daemon(socket).contains("no daemon"));
    }

    /// The runtime directory of these tests, which nothing looks at.
    const RUNTIME: (&str, &str) = ("XDG_RUNTIME_DIR", "/x");

    #[test]
    fn the_locks_lie_beside_the_socket() {
        let place = |flag: Option<&Path>| Place::find(&env(&[RUNTIME]), flag).unwrap();
        let files = |place: Place| [place.lock_file(), place.pid_file()];
        let own = place(None);
        let dir = own.socket().parent().unwrap().to_path_buf();
        assert_eq!(files(own), [dir.join("daemon.lock"), dir.join("daemon.pid")]);
        // Two in one directory have files of their own.
        let [a, b] = ["/work/a", "/work/b.sock"].map(|p| files(place(Some(Path::new(p)))));
        assert_eq!(a, ["/work/a.lock", "/work/a.pid"].map(PathBuf::from));
        assert_eq!(b, ["/work/b.sock.lock", "/work/b.sock.pid"].map(PathBuf::from));
    }

    #[test]
    fn one_socket_has_one_pair_of_locks_however_it_is_found() {
        let files = |place: &Place| [place.lock_file(), place.pid_file()];
        let own = Place::find(&env(&[RUNTIME]), None).unwrap();
        let elsewhere = env(&[("XDG_RUNTIME_DIR", "/y")]);
        let named = Place::find(&elsewhere, Some(own.socket())).unwrap();
        assert_eq!(files(&named), files(&own));

        let base = TempDir::new("runtime-spelled");
        let [dir, link] = ["run", "link"].map(|name| base.path().join(name));
        std::fs::create_dir(&dir).unwrap();
        if symlink(&dir, &link).is_err() {
            return;
        }
        let own = Place {
            socket: dir.join(SOCKET),
            own_dir: true,
        };
        let linked = Place::find(&elsewhere, Some(&link.join(SOCKET))).unwrap();
        let _held = files(&own).map(|file| lock(&file, Duration::ZERO).unwrap().unwrap());
        for file in files(&linked) {
            assert!(lock(&file, Duration::ZERO).unwrap().is_none(), "{}", file.display());
        }
    }

    #[test]
    fn a_directory_of_the_users_is_checked_and_left_as_it_is() {
        let base = TempDir::new("runtime-users");
        let place = |dir: &Path| Place::find(&env(&[RUNTIME]), Some(&dir.join("sock"))).unwrap();
        set_mode(base.path(), 0o755).unwrap();
        place(base.path()).prepare().unwrap();
        assert!(place(base.path()).is_there().unwrap());
        assert_eq!(mode_of(base.path()).unwrap_or(0o755), 0o755);
        // One that is not there is not made up.
        let gone = base.path().join("gone");
        let refused = place(&gone).prepare().unwrap_err().to_string();
        assert!(refused.contains(&gone.display().to_string()), "{refused}");
        assert!(!place(&gone).is_there().unwrap());
        assert!(!gone.exists());
        set_mode(base.path(), 0o777).unwrap();
        if mode_of(base.path()).is_some() {
            let place = place(base.path());
            for refused in [place.prepare().unwrap_err(), place.is_there().unwrap_err()] {
                assert!(
                    refused.to_string().contains(&base.path().display().to_string()),
                    "{refused}"
                );
            }
        }
    }

    #[test]
    fn the_runtime_directory_is_made_only_to_start_a_daemon() {
        let base = TempDir::new("runtime-own");
        let place = Place {
            socket: base.path().join("own/sock"),
            own_dir: true,
        };
        assert!(!place.is_there().unwrap());
        assert!(!base.path().join("own").exists());
        place.prepare().unwrap();
        assert!(place.is_there().unwrap());
        assert_eq!(mode_of(&base.path().join("own")).unwrap_or(0o700), 0o700);
        set_mode(&base.path().join("own"), 0o755).unwrap();
        if mode_of(base.path()).is_some() {
            assert!(place.prepare().is_err());
            assert!(place.is_there().is_err());
        }
    }

    #[test]
    fn second_lock_fails() {
        let dir = TempDir::new("runtime-lock");
        let path = dir.path().join("daemon.lock");
        let first = lock(&path, Duration::ZERO).unwrap().expect("the first gets it");
        let second = platform::open_lock_file(&path).unwrap();
        assert!(matches!(second.try_lock(), Err(TryLockError::WouldBlock)));
        assert!(lock(&path, Duration::ZERO).unwrap().is_none());
        // Also while a program that is being started still has a copy of the handle.
        let _copy = first.0.try_clone().unwrap();
        drop(first);
        assert!(lock(&path, Duration::ZERO).unwrap().is_some());
        second.try_lock().expect("a lock that was dropped is free");
    }

    #[test]
    fn a_lock_is_waited_for_with_a_limit() {
        let dir = TempDir::new("runtime-lock-wait");
        let path = dir.path().join("daemon.lock");
        let held = lock(&path, Duration::ZERO).unwrap().unwrap();
        let from = Instant::now();
        assert_eq!(RETRY, Duration::from_millis(25));
        let limit = Duration::from_millis(80);
        assert!(lock(&path, limit).unwrap().is_none());
        assert!(from.elapsed() >= limit, "{:?}", from.elapsed());
        let waits = in_thread(move || lock(&path, Duration::from_secs(10)).unwrap().is_some());
        assert!(waits.recv_timeout(limit).is_err(), "it waits");
        drop(held);
        assert_eq!(waits.recv_timeout(Duration::from_secs(10)), Ok(true));
    }

    #[test]
    fn a_daemon_that_is_leaving_is_waited_for() {
        let dir = TempDir::new("runtime-leaving");
        let place = Place::find(&env(&[RUNTIME]), Some(&dir.path().join("sock"))).unwrap();
        // Nobody has the lock, and nothing is made to find that out.
        assert!(place.find_daemon(Duration::ZERO).unwrap().is_none());
        assert!(!place.pid_file().exists());
        let leaving = lock(&place.pid_file(), Duration::ZERO).unwrap().unwrap();
        let limit = Duration::from_millis(80);
        assert!(place.find_daemon(limit).is_err());
        let finds = in_thread(move || place.find_daemon(Duration::from_secs(10)).unwrap().is_none());
        assert!(finds.recv_timeout(limit).is_err(), "it waits");
        drop(leaving);
        assert_eq!(finds.recv_timeout(Duration::from_secs(10)), Ok(true));
    }

    #[test]
    fn ensure_dir_is_the_private_check() {
        let base = crate::platform::testing::TempDir::new("runtime-ensure");
        let dir = base.path().join("run");
        ensure_dir(&dir).unwrap();
        assert_eq!(crate::platform::testing::mode_of(&dir).unwrap_or(0o700), 0o700);
        crate::platform::testing::set_mode(&dir, 0o755).unwrap();
        if crate::platform::testing::mode_of(&dir).is_some() {
            assert!(ensure_dir(&dir).is_err());
        }
    }
}
