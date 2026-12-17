//! Linux and macOS. macOS keeps the XDG style too.

use super::{Env, Tty};
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::flag;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// The variable `name` as a path. Empty or relative values count as unset, as the XDG spec
/// asks.
fn absolute(env: Env, name: &str) -> Option<PathBuf> {
    env(name).map(PathBuf::from).filter(|p| p.is_absolute())
}

pub fn home_dir(env: Env) -> Option<PathBuf> {
    absolute(env, "HOME")
}

/// Where configuration lives: `$XDG_CONFIG_HOME/stalldeck`, else `$HOME/.config/stalldeck`.
pub fn config_dir(env: Env) -> Option<PathBuf> {
    let base = absolute(env, "XDG_CONFIG_HOME").or_else(|| home_dir(env).map(|h| h.join(".config")))?;
    Some(base.join("stalldeck"))
}

/// Where state lives: `$XDG_STATE_HOME/stalldeck`, else `$HOME/.local/state/stalldeck`.
pub fn state_dir(env: Env) -> Option<PathBuf> {
    let base = absolute(env, "XDG_STATE_HOME").or_else(|| home_dir(env).map(|h| h.join(".local/state")))?;
    Some(base.join("stalldeck"))
}

/// Why [`config_dir`] found nothing, to finish an error sentence.
pub fn config_dir_missing() -> &'static str {
    "neither XDG_CONFIG_HOME nor HOME is set"
}

/// The shell of a shell pane: `$SHELL`, else `/bin/sh`. An empty value counts as unset.
pub fn default_shell(env: Env) -> String {
    env("SHELL")
        .and_then(|shell| shell.into_string().ok())
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| "/bin/sh".into())
}

/// Whether `program` is an executable file in one of the directories of `path` (a `PATH`
/// value). A program given with a `/` is checked where it is.
pub fn on_path(program: &str, path: &OsStr) -> bool {
    let executable = |p: &Path| {
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        return executable(Path::new(program));
    }
    std::env::split_paths(path).any(|dir| executable(&dir.join(program)))
}

/// The deck's own handle on its terminal, only to notice when it goes away (see
/// [`tty_state`]).
pub struct TtyWatch(File);

impl TtyWatch {
    /// `None` when the process has no terminal it can open.
    pub fn open() -> Option<TtyWatch> {
        File::open("/dev/tty").ok().map(TtyWatch)
    }
}

/// Waits up to `timeout` for the terminal. crossterm cannot be asked this: on a terminal that
/// hung up, its event reader loops forever on reads that return nothing, so the deck must find
/// out first and never call it then.
pub fn tty_state(watch: &TtyWatch, timeout: Duration) -> io::Result<Tty> {
    // Not `poll` on macOS, where it does not work on terminals.
    if cfg!(target_os = "macos") {
        wait_select(watch.0.as_fd(), timeout)
    } else {
        wait_poll(watch.0.as_fd(), timeout)
    }
}

/// A wait cut short by a signal (a resize, or one that ends the deck) is a quiet one: the loop
/// looks at the signal next.
fn interrupted() -> io::Result<Tty> {
    let e = io::Error::last_os_error();
    if e.kind() == io::ErrorKind::Interrupted {
        Ok(Tty::Quiet)
    } else {
        Err(e)
    }
}

fn wait_poll(fd: BorrowedFd, timeout: Duration) -> io::Result<Tty> {
    let mut p = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: one valid `pollfd` that lives across the call, and a count of 1.
    let n = unsafe { libc::poll(&mut p, 1, ms) };
    if n < 0 {
        return interrupted();
    }
    Ok(if p.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
        Tty::Gone
    } else if p.revents & libc::POLLIN != 0 {
        Tty::Input
    } else {
        Tty::Quiet
    })
}

/// Whether `fd` has a place in an `fd_set`.
fn fits_select(fd: RawFd) -> bool {
    usize::try_from(fd).is_ok_and(|fd| fd < libc::FD_SETSIZE)
}

/// As [`wait_poll`], with `select`. It reports no hang-up of its own, only that a read would
/// not block: when that is so and nothing is waiting, the terminal is gone.
fn wait_select(fd: BorrowedFd, timeout: Duration) -> io::Result<Tty> {
    let fd = fd.as_raw_fd();
    if !fits_select(fd) {
        return Err(io::Error::other(format!("descriptor {fd} is too high for select")));
    }
    let mut wait = libc::timeval {
        tv_sec: timeout.as_secs().min(i32::MAX as u64) as libc::time_t,
        tv_usec: timeout.subsec_micros() as libc::suseconds_t,
    };
    // SAFETY: an `fd_set` is plain integers, for which all zeroes is a value.
    let mut read: libc::fd_set = unsafe { std::mem::zeroed() };
    // SAFETY: `fits_select` holds, so `FD_SET` writes inside the set.
    unsafe { libc::FD_SET(fd, &mut read) };
    // SAFETY: the set and the timeout live across the call, the other two sets are left out,
    // and the first argument is one more than the only descriptor in the set.
    let n = unsafe { libc::select(fd + 1, &mut read, std::ptr::null_mut(), std::ptr::null_mut(), &mut wait) };
    if n < 0 {
        return interrupted();
    }
    if n == 0 {
        return Ok(Tty::Quiet);
    }
    let mut waiting: libc::c_int = 0;
    // SAFETY: `FIONREAD` writes one `int`, into `waiting`, which lives across the call.
    let asked = unsafe { libc::ioctl(fd, libc::FIONREAD, &mut waiting) };
    // A terminal that hung up may also refuse the question.
    Ok(if asked == 0 && waiting > 0 {
        Tty::Input
    } else {
        Tty::Gone
    })
}

/// Makes `SIGTERM`, `SIGHUP` and `SIGINT` turn `stop` true, for the client to end. Raw mode
/// hides Ctrl-C from the kernel, so these come from `kill`, a closing terminal or a shutdown;
/// without a handler they would end the process with the terminal still in raw mode, on the
/// alternate screen, reporting the mouse. A second signal ends the process at once, in case the
/// first finds the loop stuck.
pub fn register_shutdown(stop: &Arc<AtomicBool>) -> io::Result<()> {
    for sig in [SIGTERM, SIGHUP, SIGINT] {
        flag::register_conditional_shutdown(sig, 1, stop.clone())?;
        flag::register(sig, stop.clone())?;
    }
    Ok(())
}

/// The system's side of `platform::testing`.
#[cfg(test)]
pub(super) mod testing {
    use std::fs::{Permissions, metadata, set_permissions};
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    pub fn shell() -> &'static str {
        "/bin/sh"
    }

    fn run_by(program: &str, script: &str) -> (String, Vec<String>) {
        (program.into(), vec!["-c".into(), script.into()])
    }

    /// The program and arguments that run a test's script: `unix` here, `windows` on Windows,
    /// where there is `None` for a test that has no twin and so returns early.
    pub fn script(unix: &str, _windows: Option<&str>) -> Option<(String, Vec<String>)> {
        Some(run_by(shell(), unix))
    }

    /// As [`script`], for what only bash does. `None` on Windows.
    pub fn bash(script: &str) -> Option<(String, Vec<String>)> {
        Some(run_by("/bin/bash", script))
    }

    pub fn symlink(target: &Path, link: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    /// A no-op on Windows.
    pub fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
        set_permissions(path, Permissions::from_mode(mode))
    }

    /// The permission bits of `path`. `None` on Windows.
    pub fn mode_of(path: &Path) -> Option<u32> {
        metadata(path).ok().map(|m| m.permissions().mode() & 0o7777)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::time::Instant;

    /// Both ways of waiting are compiled on every Unix system, so both are checked here,
    /// whichever one `tty_state` picks.
    #[test]
    fn a_hang_up_is_told_apart_from_quiet() {
        type Wait = fn(BorrowedFd, Duration) -> io::Result<Tty>;
        for (name, variant) in [("poll", wait_poll as Wait), ("select", wait_select as Wait)] {
            let (mut reader, mut writer) = io::pipe().unwrap();
            let wait = |r: &io::PipeReader, t| variant(r.as_fd(), t).unwrap();
            assert_eq!(wait(&reader, Duration::from_millis(10)), Tty::Quiet, "{name}");
            writer.write_all(b"x").unwrap();
            assert_eq!(wait(&reader, Duration::ZERO), Tty::Input, "{name}");
            // `poll` tells a hang-up with a byte still waiting, as v2 checked. `select` can only
            // tell one once nothing is waiting, so for it the byte is taken off the pipe first,
            // as crossterm would.
            if name == "select" {
                reader.read_exact(&mut [0]).unwrap();
            }
            drop(writer);
            // Another test's pane may fork between `pipe` and the drop: the child holds a copy
            // of the write end until it execs, and the hang-up shows only once that copy closes.
            let end = Instant::now() + Duration::from_secs(5);
            while wait(&reader, Duration::from_millis(20)) != Tty::Gone && Instant::now() < end {}
            assert_eq!(
                wait(&reader, Duration::ZERO),
                Tty::Gone,
                "{name}: the other end is closed"
            );
        }
    }

    #[test]
    fn select_is_only_used_below_fd_setsize() {
        assert!(fits_select(0));
        assert!(fits_select(1023));
        assert!(!fits_select(1024));
        assert!(!fits_select(-1));
    }

    #[test]
    fn default_shell_is_shell_then_bin_sh() {
        let shell = |value: Option<&str>| default_shell(&|name| value.filter(|_| name == "SHELL").map(Into::into));
        assert_eq!(shell(Some("/usr/bin/zsh")), "/usr/bin/zsh");
        assert_eq!(shell(None), "/bin/sh");
        assert_eq!(shell(Some("")), "/bin/sh");
    }

    #[test]
    fn programs_are_found_on_the_path() {
        let dir = std::env::temp_dir().join(format!("stalldeck-on-path-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let agent = dir.join("fakeagent");
        std::fs::write(&agent, "#!/bin/sh\n").unwrap();
        let path = std::env::join_paths(["/nonexistent".into(), dir.clone()]).unwrap();
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o755)).unwrap();
        let found = on_path("fakeagent", &path);
        std::fs::set_permissions(&agent, std::fs::Permissions::from_mode(0o644)).unwrap();
        let not_executable = on_path("fakeagent", &path);
        let missing = on_path("otheragent", &path);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(found);
        assert!(!not_executable);
        assert!(!missing);
    }
}
