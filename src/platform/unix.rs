//! Linux and macOS. macOS keeps the XDG style too.

use super::{Env, Tty, accept_peer, check_socket_path};
use interprocess::local_socket::traits::StreamCommon;
use interprocess::local_socket::{GenericFilePath, Listener, ListenerOptions, Stream, ToFsName};
use interprocess::os::unix::local_socket::ListenerOptionsExt;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use signal_hook::flag;
use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, SystemTime};

mod process;
pub use process::*;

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

/// The longest path a Unix socket can be bound at: `sun_path` less its NUL.
pub const SOCKET_PATH_MAX: usize = if cfg!(target_os = "macos") { 103 } else { 107 };

/// The rule [`runtime_dir_for`] follows.
#[derive(Clone, Copy, Debug, PartialEq)]
enum System {
    Linux,
    MacOs,
}

/// The user this process acts as.
fn my_euid() -> u32 {
    // SAFETY: `geteuid` takes nothing and cannot fail.
    unsafe { libc::geteuid() }
}

/// The directory of the daemon's socket (spec §4.2, §4.6.1). Never `None` here.
pub fn runtime_dir(env: Env) -> Option<PathBuf> {
    let uid = my_euid();
    let mut passes = |dir: &Path| check_private_dir(dir, uid).is_ok();
    if cfg!(target_os = "macos") {
        Some(runtime_dir_for(env, System::MacOs, uid, &mut passes, user_cache_dir()))
    } else {
        Some(runtime_dir_for(env, System::Linux, uid, &mut passes, None))
    }
}

/// The rule itself, with what it asks of the system passed in, so that every case runs here.
/// `run_user_ok` says whether `/run/user/<uid>` exists and passes [`check_private_dir`]; it is
/// asked only when the answer matters. `cache_dir` is macOS's user cache directory.
fn runtime_dir_for(
    env: Env,
    system: System,
    uid: u32,
    run_user_ok: &mut dyn FnMut(&Path) -> bool,
    cache_dir: Option<PathBuf>,
) -> PathBuf {
    let tmp = PathBuf::from(format!("/tmp/stalldeck-{uid}"));
    match system {
        // Not `$TMPDIR`, which the system cleans and a shell may change (spec §4.6.1).
        System::MacOs => cache_dir
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("stalldeck"))
            .filter(|dir| dir.join(crate::runtime::SOCKET).as_os_str().len() <= SOCKET_PATH_MAX)
            .unwrap_or(tmp),
        System::Linux => {
            if let Some(dir) = absolute(env, "XDG_RUNTIME_DIR") {
                return dir.join("stalldeck");
            }
            let run_user = PathBuf::from(format!("/run/user/{uid}"));
            if run_user_ok(&run_user) {
                run_user.join("stalldeck")
            } else {
                tmp
            }
        }
    }
}

/// Whether stalltop can see this system's processes: it reads `/proc`, which Linux has and
/// macOS does not. Without it no pane can be tied to its session (spec §4.6.8).
pub fn has_process_table() -> bool {
    cfg!(target_os = "linux")
}

/// macOS's per-user cache directory, from `confstr`.
#[cfg(target_os = "macos")]
fn user_cache_dir() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    // SAFETY: a null buffer of length 0 only asks for the size, NUL included.
    let size = unsafe { libc::confstr(libc::_CS_DARWIN_USER_CACHE_DIR, std::ptr::null_mut(), 0) };
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    // SAFETY: `buf` has `size` writable bytes and lives across the call.
    let written = unsafe { libc::confstr(libc::_CS_DARWIN_USER_CACHE_DIR, buf.as_mut_ptr().cast(), size) };
    if written == 0 || written > size {
        return None;
    }
    buf.truncate(written - 1);
    Some(PathBuf::from(std::ffi::OsString::from_vec(buf)))
}

#[cfg(not(target_os = "macos"))]
fn user_cache_dir() -> Option<PathBuf> {
    None
}

/// Creates `path` with mode `0700` when it is absent, then checks it as spec §4.2 asks: a
/// directory, not a symlink, owned by this user, mode exactly `0700`. Every refusal names the
/// path. The parent must exist.
pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        // The umask may have taken bits away; it cannot have added any.
        Ok(()) => std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => {
            return Err(io::Error::new(
                e.kind(),
                format!("cannot create {}: {e}", path.display()),
            ));
        }
    }
    check_private_dir(path, my_euid())
}

/// Creates the directory `path` and those above it that are not there, for this user only (`0700`). One that
/// is there stays as it is: it is the user's, and may be a symlink on purpose.
pub fn create_private_dirs(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path)
}

/// Closes the directory at `path` to everybody else (`0700`), when there is one and it is this user's own. A
/// symlink is not followed. What it could not do, [`is_private_dir`] will find.
pub fn close_own_dir(path: &Path) {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // By a handle, so that what is looked at is what is changed.
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path);
    if let Ok(dir) = dir
        && dir.metadata().is_ok_and(|meta| meta.uid() == my_euid())
    {
        let _ = dir.set_permissions(std::fs::Permissions::from_mode(0o700));
    }
}

/// The checks of [`ensure_private_dir`], without creating anything: `NotFound` when nothing is there.
pub fn is_private_dir(path: &Path) -> io::Result<()> {
    check_private_dir(path, my_euid())
}

/// Checks a directory of the user's own choice, for the daemon's socket or what the tap writes: nobody else
/// may be able to put something else in their place. Its mode is left as it is. Every refusal names the path.
pub fn is_safe_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    // Through a symlink, which is the user's too.
    let meta = std::fs::metadata(path).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
    if !meta.is_dir() {
        return refuse(path, "it is not a directory");
    }
    match why_unsafe(path, meta.mode(), meta.uid(), my_euid()) {
        Some(why) => refuse(path, why),
        None => Ok(()),
    }
}

/// Why somebody else than `me` and root can replace a file of mine in the directory `path` of `owner` with
/// this mode, and what to do about it. `None` when nobody can. Where many can write, the sticky bit keeps
/// each to their own files, but not the owner.
fn why_unsafe(path: &Path, mode: u32, owner: u32, me: u32) -> Option<String> {
    let (writable, sticky) = (mode & 0o022 != 0, mode & 0o1000 != 0);
    if owner != me && owner != 0 {
        Some(format!("it belongs to uid {owner}: choose another directory"))
    } else if writable && !sticky {
        let path = path.display();
        Some(format!(
            "others can write to it: chmod go-w {path}, or choose another directory"
        ))
    } else {
        None
    }
}

fn refuse(path: &Path, why: impl std::fmt::Display) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("refusing {}: {why}", path.display()),
    ))
}

fn check_private_dir(path: &Path, uid: u32) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let refuse = |why: String| refuse(path, why);
    let meta =
        std::fs::symlink_metadata(path).map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
    if meta.file_type().is_symlink() {
        return refuse("it is a symlink".into());
    }
    if !meta.is_dir() {
        return refuse("it is not a directory".into());
    }
    if meta.uid() != uid {
        return refuse(format!("it is owned by uid {}, not {uid}", meta.uid()));
    }
    let mode = meta.mode() & 0o7777;
    if mode != 0o700 {
        return refuse(format!("its mode is {mode:04o}, not 0700"));
    }
    Ok(())
}

/// Whether the socket can be given its mode before `bind` makes its file. macOS refuses that,
/// and gets a `chmod` right after.
const MODE_BEFORE_BIND: bool = !cfg!(target_os = "macos");

/// Listens at `path`, on a socket only this user can open (`0600`, spec §4.2, §4.6.2).
///
/// It never removes a file: whatever is at `path`, a live daemon's socket or the one a dead
/// daemon left, makes it fail with `AddrInUse`, and dropping the listener leaves its own file
/// behind. Removing both is up to the daemon, which knows from its pid lock that no other one
/// is alive (spec §4.3).
pub fn bind_listener(path: &Path) -> io::Result<Listener> {
    bind_private(path, MODE_BEFORE_BIND)
}

fn bind_private(path: &Path, mode_before_bind: bool) -> io::Result<Listener> {
    check_socket_path(path)?;
    let bind = || {
        let name = path.to_fs_name::<GenericFilePath>()?;
        let options = ListenerOptions::new().name(name).reclaim_name(false);
        if mode_before_bind {
            return options.mode(0o600).create_sync();
        }
        // Not a umask around `bind`, which the other threads would get too. Until the `chmod`
        // it is the directory, which is `0700`, that keeps others out.
        let listener = options.create_sync()?;
        make_socket_private(path)?;
        Ok(listener)
    };
    bind().map_err(|e| io::Error::new(e.kind(), format!("cannot listen at {}: {e}", path.display())))
}

/// Gives the socket at `path` the mode `0600` and looks whether it took.
fn make_socket_private(path: &Path) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    let mode = std::fs::symlink_metadata(path)?.permissions().mode() & 0o7777;
    if mode != 0o600 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("the socket's mode is {mode:04o}, not 0600"),
        ));
    }
    Ok(())
}

/// Which socket is at a path: another one that is made there later is not equal to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SocketId {
    device: u64,
    inode: u64,
    /// In seconds and nanoseconds. The number of an inode is given out again when its file is gone.
    changed: (i64, i64),
}

/// The socket at `path`, which is not followed when it is a symlink. `None` when nothing is there.
pub fn socket_id(path: &Path) -> Option<SocketId> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).ok()?;
    Some(SocketId {
        device: meta.dev(),
        inode: meta.ino(),
        changed: (meta.ctime(), meta.ctime_nsec()),
    })
}

/// Whether connecting to `path` failed with `e` because no daemon listens there, or not yet:
/// nothing is at the path, or the socket of a daemon that is gone.
pub fn nobody_listens(path: &Path, e: &io::Error) -> bool {
    use std::os::unix::fs::FileTypeExt;
    match e.kind() {
        io::ErrorKind::NotFound => true,
        // Linux also refuses a file that is not a socket, where no daemon will ever be.
        io::ErrorKind::ConnectionRefused => match std::fs::metadata(path) {
            Ok(meta) => meta.file_type().is_socket(),
            // Removed since, as a daemon that starts does.
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        },
        _ => false,
    }
}

/// Whether the other end of `stream` is a process of this user (spec §4.2).
pub fn peer_is_me(stream: &Stream) -> bool {
    let peer = stream.peer_creds().ok().and_then(|creds| creds.euid());
    accept_peer(peer, my_euid())
}

/// The process at the other end of `stream`: for the end of a client, the one that listens. `None` where the
/// system does not say.
pub fn peer_pid(stream: &Stream) -> Option<u32> {
    let peer = stream.peer_creds().ok()?.pid()?;
    u32::try_from(peer).ok()
}

/// Ends the reads and writes on `stream` from another thread: those that are blocked, and every
/// later one too, so a thread that is between two calls is ended by its next. Reads may first
/// hand over what had already arrived. It does not end a blocked `accept`.
pub fn interrupt(stream: &Stream) {
    let Stream::UdSocket(stream) = stream;
    // It fails only when the connection is over already.
    let _ = stream.inner().shutdown(std::net::Shutdown::Both);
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

/// Whether a client's variable `name` goes to the panes it starts (spec §4.3): what tells a program
/// where the user is and what they work with, and nothing that changes how it is loaded. On macOS the
/// list is the same.
pub fn env_allowed(name: &str) -> bool {
    let in_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
    match name {
        "PATH"
        | "VIRTUAL_ENV"
        | "SSH_AUTH_SOCK"
        | "DISPLAY"
        | "WAYLAND_DISPLAY"
        | "DBUS_SESSION_BUS_ADDRESS"
        | "LANG" => true,
        _ => name
            .strip_prefix("LC_")
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(in_name)),
    }
}

/// Whether `program` is an executable file in one of the directories of `path` (a `PATH`
/// value). A program given with a `/` is checked where it is, so it is to be an absolute one: a relative one is
/// run from the pane's folder, which this does not know.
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

/// Creates `path` for writing, new: it must not exist, a symlink at it is not followed, and
/// the mode is `0600`. For state other users must not read or plant.
pub fn create_private_file(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(path)
}

/// Opens the private file `path` for more to be written at its end, whoever else writes to it, and
/// makes it with [`create_private_file`] when it is absent. A symlink at it is not followed, and
/// anything but a regular file is refused.
pub fn append_private_file(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    match create_private_file(path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        // Opened again below, since this handle writes where it is and not at the end.
        _ => {}
    }
    let file = std::fs::OpenOptions::new()
        .append(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    // One that was there may have been opened up since.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    Ok(file)
}

/// Opens a file that is only ever locked, and makes it when it is absent (`0600`). A symlink at it is
/// not followed: it may be in a directory where others can make files.
pub fn open_lock_file(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .mode(0o600)
        .open(path)
        .map_err(|e| io::Error::new(e.kind(), format!("cannot open {}: {e}", path.display())))
}

/// Starts `command` as a program that outlives this one and its terminal: at the head of a session of
/// its own, so that no hang-up and no Ctrl-C of the terminal reaches it, and with nothing to read from
/// or to write to, nor anything else open that this program was itself given.
pub fn spawn_detached(command: &mut Command) -> io::Result<Child> {
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    in_own_session(command).spawn()
}

/// Has `command` run at the head of a session of its own, so without a terminal, and with nothing open that
/// this program was itself given but for its input and its two outputs.
pub fn in_own_session(command: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    let inherited = open_descriptors();
    let on_its_own = move || {
        for &fd in &inherited {
            // SAFETY: `fcntl` takes numbers here, and may be called between `fork` and `exec`. It fails for a
            // descriptor that was closed since, which is as well.
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        // SAFETY: `setsid` takes nothing, and may be called between `fork` and `exec`.
        if unsafe { libc::setsid() } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    };
    // SAFETY: the closure only makes system calls that are allowed there. It allocates nothing, the list was
    // made before, and takes no lock.
    unsafe { command.pre_exec(on_its_own) }
}

/// What this program has open beside its input and its two outputs. Empty when the system does not say.
fn open_descriptors() -> Vec<RawFd> {
    let entries = std::fs::read_dir("/dev/fd").into_iter().flatten().flatten();
    let numbers = entries.filter_map(|entry| entry.file_name().to_str()?.parse().ok());
    numbers.filter(|&fd: &RawFd| fd > libc::STDERR_FILENO).collect()
}

/// Has whoever waits in a read or a write on `master` come back, once the pane of that terminal is gone: the
/// system wakes neither as long as some program has the other end open, nor a write when the last one has
/// ended. From here on what would wait is an error, on every handle of this end. It waits for nothing itself.
/// Should the system not let it have the other end, they go on waiting as they did.
pub fn let_go_of_pty(master: &dyn portable_pty::MasterPty) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let (Some(fd), Some(name)) = (master.as_raw_fd(), master.tty_name()) else {
        return;
    };
    // SAFETY: both calls take a descriptor, which `master` keeps open meanwhile, and numbers.
    let set = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags != -1 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) != -1
    };
    if !set {
        return;
    }
    let other_end = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        // The daemon leads a session without a terminal, and is not to get this one for it.
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(name);
    let Ok(mut other_end) = other_end else {
        return;
    };
    let fd = other_end.as_raw_fd();
    // SAFETY: the calls take a descriptor, which `other_end` keeps open meanwhile, and numbers.
    unsafe {
        // Throwing away what nobody has read is what wakes the write.
        libc::tcflush(fd, libc::TCIFLUSH);
        // After a Ctrl-S nothing gets through. It goes on only for who has stopped it, so that comes first.
        libc::tcflow(fd, libc::TCOOFF);
        libc::tcflow(fd, libc::TCOON);
    }
    // Something to read is what wakes the read.
    let _ = other_end.write(&[0]);
}

/// Has a program that helps out behind the scenes open no window. Here none does.
pub fn quiet(_command: &mut Command) {}

/// The bytes of `path` when it is a regular file of at most `cap` bytes, else `None`: a
/// symlink, a FIFO, a device or a larger file count as absent. It is opened without following
/// a symlink and without blocking, and read through a cap, so a file swapped after the check
/// can neither block nor fill memory (spec §6.5.5).
pub fn read_regular_capped(path: &Path, cap: u64) -> io::Result<Option<Vec<u8>>> {
    read_capped(path, cap, false)
}

/// As [`read_regular_capped`], but a symlink at `path` is followed: for a file the user
/// links on purpose (home-manager, stow). What it ends at must still be a regular file of at
/// most `cap` bytes, opened without blocking and read through the cap.
pub fn read_regular_capped_following(path: &Path, cap: u64) -> io::Result<Option<Vec<u8>>> {
    read_capped(path, cap, true)
}

fn read_capped(path: &Path, cap: u64, follow: bool) -> io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let Some(file) = open_checked(path, follow)? else {
        return Ok(None);
    };
    if file.metadata()?.len() > cap {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(cap.saturating_add(1)).read_to_end(&mut bytes)?;
    // Grown past the cap since the check.
    Ok((bytes.len() as u64 <= cap).then_some(bytes))
}

/// The last `cap` bytes of `path` when it is a regular file, else `None`: a symlink, a FIFO or
/// a device count as absent. It is opened as [`open_regular`] does and only the end read, so
/// neither a swap nor a huge file can block or fill memory (spec §6.5.5, §6.5.12). The flag says
/// the bytes start in the middle of the file, so their first line may be a fragment.
pub fn read_tail_capped(path: &Path, cap: u64) -> io::Result<Option<(Vec<u8>, bool)>> {
    use std::io::{Read, Seek, SeekFrom};
    let Some(mut file) = open_regular(path)? else {
        return Ok(None);
    };
    let from = file.metadata()?.len().saturating_sub(cap);
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    file.take(cap).read_to_end(&mut bytes)?;
    Ok(Some((bytes, from > 0)))
}

/// `path` open for reading when it is a regular file, else `None`: a symlink, a FIFO or a device
/// count as absent, and none of them can block. For a file that is read in pieces, from where its
/// reader stopped; whoever wants all of a small one takes [`read_regular_capped`].
pub fn open_regular(path: &Path) -> io::Result<Option<File>> {
    open_checked(path, false)
}

/// As [`open_regular`]; with `follow`, a symlink at `path` leads to the file it ends at.
fn open_checked(path: &Path, follow: bool) -> io::Result<Option<File>> {
    use std::os::unix::fs::OpenOptionsExt;
    let meta = if follow {
        std::fs::metadata(path)
    } else {
        std::fs::symlink_metadata(path)
    };
    // Looked at first, since only opening some devices already does something.
    match meta {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    }
    let no_follow = if follow { 0 } else { libc::O_NOFOLLOW };
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(no_follow | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        // Removed, or swapped for a symlink (`ELOOP`), since the check.
        Err(e) if e.kind() == io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ELOOP) => return Ok(None),
        Err(e) => return Err(e),
    };
    // Swapped for something else since the check: what was opened is what counts.
    Ok(file.metadata()?.file_type().is_file().then_some(file))
}

/// Which file this is, however much is added to it: another one put in its place, under the same
/// name, is not equal to it. ([`SocketId`] also changes when a file is written to.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileId {
    device: u64,
    inode: u64,
    /// The number of an inode is given out again when its file is gone. `None` where the file
    /// system does not keep the time.
    created: Option<SystemTime>,
}

/// The identity of the file that `meta` describes.
pub fn file_id(meta: &std::fs::Metadata) -> FileId {
    use std::os::unix::fs::MetadataExt;
    FileId {
        device: meta.dev(),
        inode: meta.ino(),
        created: meta.created().ok(),
    }
}

/// The system's side of `platform::testing`.
#[cfg(test)]
pub(super) mod testing {
    use crate::platform::testing::TempDir;
    use std::ffi::OsStr;
    use std::fs::{Permissions, metadata, set_permissions};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    /// The processor time the calling thread has used so far. It grows only while the thread runs, so
    /// what a piece of work costs of it does not grow with what else the machine has to do.
    pub fn thread_cpu_time() -> Duration {
        // SAFETY: a zeroed `timespec` is a valid one, and the call writes only into it.
        let (done, time) = unsafe {
            let mut time: libc::timespec = std::mem::zeroed();
            (libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time), time)
        };
        assert_eq!(done, 0, "{}", io::Error::last_os_error());
        Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
    }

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

    /// A command for [`shell`] that prints the value of the variable `name` in square brackets, or
    /// `[not set]`, on a line of its own.
    pub fn echo_var(name: &str) -> String {
        format!("printf '[%s]\\n' \"${{{name}-not set}}\"")
    }

    /// Where a test's listener is bound: a path no other test has, in a directory of its own
    /// that goes away with it.
    pub struct Endpoint {
        path: PathBuf,
        _dir: TempDir,
    }

    impl Endpoint {
        pub fn path(&self) -> &Path {
            &self.path
        }
    }

    /// A free [`Endpoint`] in a private (`0700`) directory. Its path is shorter than 90 bytes,
    /// so that it can be bound on macOS too, whose temporary directory has a long name.
    pub fn endpoint() -> Endpoint {
        endpoint_under(&std::env::temp_dir())
    }

    /// As [`endpoint`], under `base` unless that is too long.
    pub(super) fn endpoint_under(base: &Path) -> Endpoint {
        // What is added to the base is at most 38 bytes for a six-digit count.
        let short = base.as_os_str().len() <= 50;
        let dir = TempDir::new_in(if short { base } else { Path::new("/tmp") }, "ep");
        let private = dir.path().join("r");
        super::ensure_private_dir(&private).expect("a private directory");
        Endpoint {
            path: private.join(crate::runtime::SOCKET),
            _dir: dir,
        }
    }

    pub fn symlink(target: &Path, link: &Path) -> io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    /// A named pipe at `path`: a file a reader would wait on forever.
    pub fn fifo(path: &Path) -> io::Result<()> {
        let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: a NUL-terminated path that lives across the call.
        if unsafe { libc::mkfifo(c.as_ptr(), 0o600) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// A path that is not UTF-8, as a folder named by a program with another encoding has.
    pub fn path_not_utf8() -> PathBuf {
        PathBuf::from(OsStr::from_bytes(b"/work/caf\xe9"))
    }

    /// Whether there is a process `pid`, if only as one that has ended and was not reaped.
    pub fn is_there(pid: u32) -> bool {
        if super::has_process_table() {
            Path::new(&format!("/proc/{pid}")).exists()
        } else {
            super::process_start(pid).is_some()
        }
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
    use super::testing::{endpoint, endpoint_under, mode_of};
    use super::*;
    use crate::platform::testing::in_thread;
    use interprocess::local_socket::traits::{Listener as _, Stream as _};
    use std::io::{Read, Write};
    use std::time::Instant;

    /// Also when its program, which has the other end open all the time, was stopped with a Ctrl-S.
    #[test]
    fn who_waits_on_a_pty_comes_back_when_it_is_let_go_of() {
        use portable_pty::{PtySize, native_pty_system};
        for stopped in [false, true] {
            let pty = native_pty_system().openpty(PtySize::default()).unwrap();
            let name = pty.master.tty_name().unwrap();
            let options = std::fs::OpenOptions::new().read(true).write(true).open(name);
            let other_end = options.unwrap();
            // SAFETY: a zeroed `termios` is a valid one, and the calls write only into it.
            unsafe {
                let mut raw: libc::termios = std::mem::zeroed();
                libc::tcgetattr(other_end.as_raw_fd(), &mut raw);
                libc::cfmakeraw(&mut raw);
                raw.c_iflag |= libc::IXON;
                assert_eq!(libc::tcsetattr(other_end.as_raw_fd(), libc::TCSANOW, &raw), 0);
            }
            let (mut reader, mut writer) = (
                pty.master.try_clone_reader().unwrap(),
                pty.master.take_writer().unwrap(),
            );
            if stopped {
                writer.write_all(b"\x13").unwrap();
            }
            let read = in_thread(move || while matches!(reader.read(&mut [0; 64]), Ok(1..)) {});
            let written = in_thread(move || {
                let failed = writer.write_all(&[b'x'; 1 << 20]).unwrap_err().kind();
                drop(writer);
                failed
            });
            let moment = Duration::from_millis(100);
            assert!(read.recv_timeout(moment).is_err() && written.recv_timeout(moment).is_err());
            let_go_of_pty(&*pty.master);
            let soon = Duration::from_secs(10);
            assert_eq!(read.recv_timeout(soon), Ok(()), "stopped: {stopped}");
            assert_eq!(
                written.recv_timeout(soon),
                Ok(io::ErrorKind::WouldBlock),
                "stopped: {stopped}"
            );
        }
    }

    #[test]
    fn create_private_file_is_0600() {
        let dir = crate::platform::testing::TempDir::new("cpf-mode");
        let path = dir.path().join("f");
        let mut f = create_private_file(&path).unwrap();
        io::Write::write_all(&mut f, b"x").unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn create_private_file_refuses_an_existing_file() {
        let dir = crate::platform::testing::TempDir::new("cpf-exists");
        let path = dir.path().join("f");
        std::fs::write(&path, "old").unwrap();
        let err = create_private_file(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old");
    }

    #[test]
    fn a_private_file_is_added_to_at_its_end() {
        let dir = crate::platform::testing::TempDir::new("append");
        let path = dir.path().join("f");
        let mut one = append_private_file(&path).unwrap();
        assert_eq!(mode_of(&path), Some(0o600));
        super::testing::set_mode(&path, 0o644).unwrap();
        let mut two = append_private_file(&path).unwrap();
        assert_eq!(mode_of(&path), Some(0o600));
        one.write_all(b"a").unwrap();
        two.write_all(b"b").unwrap();
        one.write_all(b"c").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "abc");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let pipe = dir.path().join("pipe");
        super::testing::fifo(&pipe).unwrap();
        for other in [link, pipe, dir.path().to_path_buf()] {
            assert!(append_private_file(&other).is_err(), "{}", other.display());
        }
    }

    #[test]
    fn a_lock_file_is_private_and_no_symlink() {
        let dir = crate::platform::testing::TempDir::new("lock-file");
        let path = dir.path().join("f");
        drop(open_lock_file(&path).unwrap());
        assert_eq!(mode_of(&path), Some(0o600));
        std::fs::write(&path, "kept").unwrap();
        drop(open_lock_file(&path).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), &link).unwrap();
        let refused = open_lock_file(&link).unwrap_err().to_string();
        assert!(refused.contains(&link.display().to_string()), "{refused}");
        assert!(!dir.path().join("elsewhere").exists());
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
    fn a_detached_child_leads_its_own_session() {
        let mut sleep = Command::new("sleep");
        let child = Ended(spawn_detached(sleep.arg("30")).unwrap());
        let pid = libc::pid_t::try_from(child.0.id()).unwrap();
        // SAFETY: `getsid` only reads, whatever number it is given.
        let session = |pid| unsafe { libc::getsid(pid) };
        assert_eq!(session(pid), pid);
        assert_ne!(session(0), pid);
    }

    /// Whoever started this program may have left something open for it, a pipe that they wait to be closed for
    /// example, and a program that goes on for days is not to hold on to it.
    #[test]
    fn a_detached_child_has_nothing_of_ours_open() {
        use std::os::fd::{FromRawFd, OwnedFd};
        let dir = crate::platform::testing::TempDir::new("detached-open");
        let file = File::create(dir.path().join("ours")).unwrap();
        // SAFETY: `dup` takes a descriptor, which `file` keeps open. The new one is owned from here on, and is
        // handed down to programs, as `file` is not.
        let ours = unsafe { OwnedFd::from_raw_fd(libc::dup(file.as_raw_fd())) };
        let found = |name: &str, start: fn(&mut Command) -> io::Result<Child>| {
            let found = dir.path().join(name);
            let look = format!(
                "[ -e /dev/fd/{} ] && echo open > '{found}' || echo closed > '{found}'",
                ours.as_raw_fd(),
                found = found.display()
            );
            let child = start(Command::new(super::testing::shell()).args(["-c", &look])).unwrap();
            assert!(Ended(child).0.wait().unwrap().success());
            std::fs::read_to_string(found).unwrap()
        };
        assert_eq!(found("another", Command::spawn), "open\n");
        assert_eq!(found("detached", spawn_detached), "closed\n");
    }

    #[test]
    fn a_directory_where_others_can_swap_a_file_is_refused_with_what_to_do() {
        let (me, other) = (1000, 1001);
        let (writable, owned) = (Some("chmod go-w /the/dir, or"), Some("it belongs to uid 1001:"));
        for (mode, owner, why) in [
            (0o700, me, None),
            (0o755, me, None),
            (0o775, me, writable),
            (0o777, me, writable),
            (0o702, me, writable),
            (0o1777, me, None),
            (0o1777, 0, None),
            (0o755, 0, None),
            (0o777, 0, writable),
            // Its owner can do anything there, whatever its mode.
            (0o1777, other, owned),
            (0o777, other, owned),
            (0o755, other, owned),
        ] {
            let said = why_unsafe(Path::new("/the/dir"), mode, owner, me);
            assert_eq!(said.is_some(), why.is_some(), "{mode:o} of {owner}: {said:?}");
            let said = said.unwrap_or_default();
            assert!(said.contains(why.unwrap_or_default()), "{mode:o} of {owner}: {said}");
            assert!(why.is_none() || said.ends_with("choose another directory"), "{said}");
        }
        let dir = crate::platform::testing::TempDir::new("safe-dir");
        super::testing::set_mode(dir.path(), 0o755).unwrap();
        is_safe_dir(dir.path()).unwrap();
        assert_eq!(mode_of(dir.path()), Some(0o755), "it is left as it is");
        super::testing::set_mode(dir.path(), 0o777).unwrap();
        let refused = is_safe_dir(dir.path()).unwrap_err();
        assert!(
            refused.to_string().contains(&dir.path().display().to_string()),
            "{refused}"
        );
        let gone = is_safe_dir(&dir.path().join("gone")).unwrap_err();
        assert_eq!(gone.kind(), io::ErrorKind::NotFound);
        assert!(gone.to_string().contains("gone"), "{gone}");
    }

    #[test]
    fn create_private_file_does_not_follow_a_symlink() {
        let dir = crate::platform::testing::TempDir::new("cpf-link");
        let (victim, link) = (dir.path().join("victim"), dir.path().join("link"));
        std::fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        assert!(create_private_file(&link).is_err());
        let gone = dir.path().join("gone");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &gone).unwrap();
        assert!(create_private_file(&gone).is_err());
        assert!(!dir.path().join("nowhere").exists());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
    }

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

    /// A fake environment holding only `vars`.
    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<std::ffi::OsString> + use<> {
        let vars: Vec<(String, String)> = vars.iter().map(|&(k, v)| (k.into(), v.into())).collect();
        move |name: &str| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.into())
    }

    fn linux(e: &dyn Fn(&str) -> Option<std::ffi::OsString>, run_user_ok: bool) -> PathBuf {
        let mut asked = Vec::new();
        let dir = runtime_dir_for(
            e,
            System::Linux,
            1000,
            &mut |p: &Path| {
                asked.push(p.to_path_buf());
                run_user_ok
            },
            None,
        );
        assert!(asked.iter().all(|p| p == Path::new("/run/user/1000")), "{asked:?}");
        dir
    }

    fn macos(e: &dyn Fn(&str) -> Option<std::ffi::OsString>, cache: Option<&str>) -> PathBuf {
        let mut never = |p: &Path| panic!("macOS looked at {}", p.display());
        runtime_dir_for(e, System::MacOs, 501, &mut never, cache.map(PathBuf::from))
    }

    #[test]
    fn dir_prefers_xdg_runtime_dir() {
        let e = env(&[("XDG_RUNTIME_DIR", "/run/user/1000")]);
        assert_eq!(linux(&e, false), PathBuf::from("/run/user/1000/stalldeck"));
        let e = env(&[("XDG_RUNTIME_DIR", "/elsewhere")]);
        assert_eq!(linux(&e, true), PathBuf::from("/elsewhere/stalldeck"));
        for bad in ["", "run/user/1000"] {
            let e = env(&[("XDG_RUNTIME_DIR", bad)]);
            assert_eq!(linux(&e, false), PathBuf::from("/tmp/stalldeck-1000"), "{bad:?}");
            assert_eq!(linux(&e, true), PathBuf::from("/run/user/1000/stalldeck"), "{bad:?}");
        }
    }

    #[test]
    fn without_xdg_runtime_dir_run_user_comes_before_tmp() {
        let e = env(&[("TMPDIR", "/var/tmp")]);
        assert_eq!(linux(&e, true), PathBuf::from("/run/user/1000/stalldeck"));
        assert_eq!(linux(&e, false), PathBuf::from("/tmp/stalldeck-1000"));
    }

    #[test]
    fn macos_dir_is_under_the_user_cache_dir_when_the_socket_path_fits() {
        let tmp = PathBuf::from("/tmp/stalldeck-501");
        for e in [
            env(&[]),
            env(&[("TMPDIR", "/var/folders/ab/xyz/T/"), ("XDG_RUNTIME_DIR", "/x")]),
        ] {
            let cache = Some("/var/folders/ab/xyz/C/");
            assert_eq!(macos(&e, cache), PathBuf::from("/var/folders/ab/xyz/C/stalldeck"));
            assert_eq!(macos(&e, None), tmp);
            assert_eq!(macos(&e, Some("var/folders/ab/xyz/C/")), tmp);
            assert_eq!(macos(&e, Some("")), tmp);
        }
        // `<cache>/stalldeck/sock` exactly at the limit fits; one byte more does not.
        let e = env(&[]);
        let tail = "/stalldeck/sock".len();
        let at_limit = format!("/{}", "c".repeat(SOCKET_PATH_MAX - tail - 1));
        let over = format!("{at_limit}c");
        assert_eq!(macos(&e, Some(&at_limit)), PathBuf::from(&at_limit).join("stalldeck"));
        assert_eq!(macos(&e, Some(&over)), tmp);
    }

    #[test]
    fn socket_path_max_is_sun_path_less_its_nul() {
        // SAFETY: a `sockaddr_un` is plain bytes, for which all zeroes is a value.
        let addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        assert_eq!(SOCKET_PATH_MAX, addr.sun_path.len() - 1);
    }

    /// A directory of this test's own under the system's temporary one.
    fn scratch(tag: &str) -> crate::platform::testing::TempDir {
        crate::platform::testing::TempDir::new(tag)
    }

    #[test]
    fn ensure_dir_creates_0700() {
        let base = scratch("ensure-new");
        let dir = base.path().join("run");
        ensure_private_dir(&dir).unwrap();
        let meta = std::fs::symlink_metadata(&dir).unwrap();
        assert!(meta.is_dir());
        assert_eq!(meta.permissions().mode() & 0o7777, 0o700);
        // A second call finds it and passes.
        ensure_private_dir(&dir).unwrap();
    }

    #[test]
    fn ensure_dir_refuses_wider_modes() {
        let base = scratch("ensure-wide");
        let dir = base.path().join("run");
        std::fs::create_dir(&dir).unwrap();
        for mode in [0o755, 0o711, 0o770, 0o500, 0o1700] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            let err = ensure_private_dir(&dir).unwrap_err().to_string();
            assert!(err.contains(&dir.display().to_string()), "{mode:o}: {err}");
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        ensure_private_dir(&dir).unwrap();
    }

    #[test]
    fn ensure_dir_refuses_a_symlink() {
        let base = scratch("ensure-link");
        let real = base.path().join("real");
        ensure_private_dir(&real).unwrap();
        let link = base.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = ensure_private_dir(&link).unwrap_err().to_string();
        assert!(err.contains(&link.display().to_string()), "{err}");
        // Nor a file where the directory should be.
        let file = base.path().join("file");
        std::fs::write(&file, "").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).unwrap();
        let err = ensure_private_dir(&file).unwrap_err().to_string();
        assert!(err.contains(&file.display().to_string()), "{err}");
    }

    /// How long a call that must return may take on a loaded machine.
    const SOON: Duration = Duration::from_secs(10);

    /// The file mode of the socket at `path`, which is not followed.
    fn socket_mode(path: &Path) -> u32 {
        use std::os::unix::fs::FileTypeExt;
        let meta = std::fs::symlink_metadata(path).unwrap();
        assert!(meta.file_type().is_socket());
        meta.permissions().mode() & 0o7777
    }

    /// The two ends of a new connection to `listener`, which is at `path`: the one that
    /// connected, then the one that was accepted.
    fn connected(listener: &Listener, path: &Path) -> (Stream, Stream) {
        let client = Stream::connect(path.to_fs_name::<GenericFilePath>().unwrap()).unwrap();
        (client, listener.accept().unwrap())
    }

    /// Both ends of a connection whose endpoint is already gone.
    fn pair() -> (Stream, Stream) {
        let at = endpoint();
        connected(&bind_listener(at.path()).unwrap(), at.path())
    }

    #[test]
    fn an_endpoint_is_short_and_private() {
        let long = PathBuf::from(format!("/{}", "t".repeat(60)));
        for at in [endpoint(), endpoint_under(&long)] {
            assert!(at.path().as_os_str().len() < 90, "{}", at.path().display());
            assert!(!at.path().exists());
            let dir = at.path().parent().unwrap();
            assert_eq!(mode_of(dir), Some(0o700));
        }
        assert_ne!(endpoint().path(), endpoint().path());
    }

    /// Both ways of making the socket private are compiled on every Unix system, so both are
    /// checked here, whichever one `bind_listener` picks.
    #[test]
    fn socket_is_0600_after_bind() {
        type Bind = fn(&Path) -> io::Result<Listener>;
        let ways: [(&str, Bind); 2] = [
            ("as here", bind_listener),
            ("after bind", |path| bind_private(path, false)),
        ];
        for (name, bind) in ways {
            let at = endpoint();
            let _listener = bind(at.path()).unwrap();
            assert_eq!(socket_mode(at.path()), 0o600, "{name}");
        }
    }

    #[test]
    fn bind_refuses_a_path_over_the_limit() {
        let at = endpoint();
        let dir = at.path().parent().unwrap();
        let room = SOCKET_PATH_MAX - dir.as_os_str().len() - 1;
        let over = dir.join("s".repeat(room + 1));
        let err = bind_listener(&over).unwrap_err().to_string();
        assert!(err.contains(&SOCKET_PATH_MAX.to_string()), "{err}");
        assert!(err.contains(&over.display().to_string()), "{err}");
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0, "nothing is bound");
        // The longest path that is allowed can be bound and reached.
        let at_limit = dir.join("s".repeat(room));
        connected(&bind_listener(&at_limit).unwrap(), &at_limit);
    }

    /// Linux would take it for "pick me an abstract name", which no file permission protects.
    #[test]
    fn bind_refuses_an_empty_path() {
        assert_eq!(
            bind_listener(Path::new("")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn bind_refuses_a_name_in_use() {
        let at = endpoint();
        let first = bind_listener(at.path()).unwrap();
        let err = bind_listener(at.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        assert!(err.to_string().contains(&at.path().display().to_string()), "{err}");
        let (mut client, server) = connected(&first, at.path());
        client.write_all(b"x").unwrap();
        (&server).read_exact(&mut [0]).unwrap();
        // Nor does a listener take its file along, or a new one replace what is left.
        drop(first);
        assert_eq!(socket_mode(at.path()), 0o600);
        let err = bind_listener(at.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        assert_eq!(socket_mode(at.path()), 0o600);
    }

    #[test]
    fn a_socket_made_again_is_another_one() {
        let at = endpoint();
        assert_eq!(socket_id(at.path()), None);
        let bind = || (bind_listener(at.path()).unwrap(), socket_id(at.path()).unwrap());
        let (listener, first) = bind();
        drop(connected(&listener, at.path()));
        assert_eq!(socket_id(at.path()), Some(first), "to connect changes nothing");
        drop(listener);
        std::fs::remove_file(at.path()).unwrap();
        // The clock of the file system may move only a few hundred times a second.
        std::thread::sleep(Duration::from_millis(20));
        let (_listener, second) = bind();
        assert_ne!(second, first);
    }

    #[test]
    fn a_peer_of_the_same_user_is_me() {
        let (client, server) = pair();
        assert!(peer_is_me(&client));
        assert!(peer_is_me(&server));
    }

    /// The daemon starts agents: one that held the listener or a client's stream would keep it
    /// open after the daemon is gone.
    #[test]
    fn sockets_are_not_inherited_by_children() {
        let at = endpoint();
        let listener = bind_listener(at.path()).unwrap();
        let (client, server) = connected(&listener, at.path());
        let Listener::UdSocket(listener) = &listener;
        let (Stream::UdSocket(client), Stream::UdSocket(server)) = (&client, &server);
        for (name, fd) in [
            ("listener", listener.as_fd()),
            ("connected", client.as_fd()),
            ("accepted", server.as_fd()),
        ] {
            // SAFETY: `F_GETFD` only reads the flags of a descriptor that is open here.
            let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
            assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0, "{name}: {flags}");
        }
    }

    #[test]
    fn interrupt_unblocks_a_blocked_read() {
        let (_peer, stream) = pair();
        let stream = Arc::new(stream);
        let reader = stream.clone();
        let read = in_thread(move || (&*reader).read(&mut [0; 8]));
        assert!(read.recv_timeout(Duration::from_millis(100)).is_err(), "it blocks");
        interrupt(&stream);
        let read = read.recv_timeout(Duration::from_secs(1)).expect("it is unblocked");
        assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
    }

    #[test]
    fn interrupt_unblocks_a_blocked_write() {
        let (_peer, stream) = pair();
        let stream = Arc::new(stream);
        let writer = stream.clone();
        // Far more than a socket buffer holds.
        let written = in_thread(move || (&*writer).write_all(&vec![0; 16 << 20]));
        assert!(written.recv_timeout(Duration::from_millis(100)).is_err(), "it blocks");
        interrupt(&stream);
        let written = written.recv_timeout(Duration::from_secs(1)).expect("it is unblocked");
        assert!(written.is_err());
    }

    #[test]
    fn interrupt_is_sticky() {
        let (peer, stream) = pair();
        interrupt(&stream);
        // Again, and on an end whose peer is gone: nothing to end, nothing to report.
        interrupt(&stream);
        let after = in_thread(move || {
            let read = (&stream).read(&mut [0; 8]);
            let written = (&stream).write(b"x");
            drop(peer);
            interrupt(&stream);
            (read, written)
        });
        let (read, written) = after.recv_timeout(SOON).expect("neither blocks");
        assert!(matches!(read, Ok(0) | Err(_)), "{read:?}");
        assert!(written.is_err(), "{written:?}");
    }

    #[test]
    fn after_an_interrupt_only_what_had_arrived_is_read() {
        let (mut peer, mut stream) = pair();
        peer.write_all(b"before").unwrap();
        interrupt(&stream);
        assert!(peer.write_all(b"after").is_err());
        let read = in_thread(move || {
            let mut bytes = Vec::new();
            let _ = stream.read_to_end(&mut bytes);
            bytes
        });
        let bytes = read.recv_timeout(SOON).expect("the reads end");
        // Linux still hands it over, macOS throws it away.
        assert!(bytes.is_empty() || bytes == b"before", "{bytes:?}");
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

    #[test]
    fn read_tail_capped_refuses_a_fifo_a_link_and_a_device() {
        let dir = crate::platform::testing::TempDir::new("rtc-refuse");
        let fifo = dir.path().join("fifo");
        crate::platform::testing::fifo(&fifo).unwrap();
        let real = dir.path().join("real");
        std::fs::write(&real, b"x\n").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let zero = dir.path().join("zero");
        std::os::unix::fs::symlink("/dev/zero", &zero).unwrap();
        let start = Instant::now();
        for path in [&fifo, &link, &zero, Path::new("/dev/zero"), &dir.path().join("none")] {
            assert_eq!(read_tail_capped(path, 16).unwrap(), None, "{path:?}");
        }
        assert!(start.elapsed() < Duration::from_secs(1), "it waited");
    }

    #[test]
    fn read_tail_capped_reads_a_small_file_whole_and_a_big_one_by_its_end() {
        let dir = crate::platform::testing::TempDir::new("rtc-read");
        let small = dir.path().join("small");
        std::fs::write(&small, b"abc\n").unwrap();
        assert_eq!(read_tail_capped(&small, 16).unwrap(), Some((b"abc\n".to_vec(), false)));
        let big = dir.path().join("big");
        std::fs::write(&big, b"0123456789").unwrap();
        assert_eq!(read_tail_capped(&big, 4).unwrap(), Some((b"6789".to_vec(), true)));
        assert_eq!(
            read_tail_capped(&big, 10).unwrap(),
            Some((b"0123456789".to_vec(), false))
        );
    }

    #[test]
    fn read_regular_capped_refuses_a_fifo() {
        let dir = crate::platform::testing::TempDir::new("rrc-fifo");
        let fifo = dir.path().join("settings.json");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path that lives across the call.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let start = Instant::now();
        assert_eq!(read_regular_capped(&fifo, 1 << 20).unwrap(), None);
        assert!(start.elapsed() < Duration::from_secs(1), "it waited for a writer");
    }

    #[test]
    fn read_regular_capped_refuses_a_link_to_dev_zero() {
        let dir = crate::platform::testing::TempDir::new("rrc-zero");
        let link = dir.path().join("settings.json");
        std::os::unix::fs::symlink("/dev/zero", &link).unwrap();
        assert_eq!(read_regular_capped(&link, 1 << 20).unwrap(), None);
        // A link to a small regular file is refused too: only the file itself is read.
        let real = dir.path().join("real.json");
        std::fs::write(&real, "{}").unwrap();
        let to_real = dir.path().join("to-real.json");
        std::os::unix::fs::symlink(&real, &to_real).unwrap();
        assert_eq!(read_regular_capped(&to_real, 1 << 20).unwrap(), None);
        assert_eq!(read_regular_capped(Path::new("/dev/zero"), 1 << 20).unwrap(), None);
    }

    #[test]
    fn read_regular_capped_refuses_a_file_over_the_cap() {
        let dir = crate::platform::testing::TempDir::new("rrc-big");
        let path = dir.path().join("settings.json");
        std::fs::write(&path, vec![b' '; 11]).unwrap();
        assert_eq!(read_regular_capped(&path, 10).unwrap(), None);
        std::fs::write(&path, vec![b' '; 10]).unwrap();
        assert_eq!(read_regular_capped(&path, 10).unwrap(), Some(vec![b' '; 10]));
    }

    #[test]
    fn read_regular_capped_reads_a_small_file() {
        let dir = crate::platform::testing::TempDir::new("rrc-small");
        let path = dir.path().join("settings.json");
        std::fs::write(&path, br#"{"statusLine":1}"#).unwrap();
        assert_eq!(
            read_regular_capped(&path, 1 << 20).unwrap(),
            Some(br#"{"statusLine":1}"#.to_vec())
        );
        // A missing file is absent, not an error.
        assert_eq!(read_regular_capped(&dir.path().join("none"), 1 << 20).unwrap(), None);
        // So is a directory.
        assert_eq!(read_regular_capped(dir.path(), 1 << 20).unwrap(), None);
    }

    #[test]
    fn open_regular_opens_a_file_and_refuses_all_else() {
        let dir = crate::platform::testing::TempDir::new("or");
        let [real, fifo, link, zero, none] = ["real", "fifo", "link", "zero", "none"].map(|n| dir.path().join(n));
        std::fs::write(&real, "0123456789").unwrap();
        crate::platform::testing::fifo(&fifo).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        std::os::unix::fs::symlink("/dev/zero", &zero).unwrap();
        let mut text = String::new();
        let mut file = open_regular(&real).unwrap().unwrap();
        file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "0123456789");
        for path in [&fifo, &link, &zero, &none, Path::new("/dev/zero"), dir.path()] {
            let asked = path.to_path_buf();
            let opened = in_thread(move || open_regular(&asked).map(|file| file.is_some()));
            let opened = opened.recv_timeout(Duration::from_secs(5)).expect("it waited");
            assert!(!opened.unwrap(), "{path:?}");
        }
    }

    #[test]
    fn a_file_stays_the_same_one_until_another_takes_its_place() {
        let dir = crate::platform::testing::TempDir::new("file-id");
        let path = dir.path().join("log");
        let id = || file_id(&std::fs::symlink_metadata(&path).unwrap());
        std::fs::write(&path, "one\n").unwrap();
        let first = id();
        // The clock of the file system may move only a few hundred times a second.
        let tick = || std::thread::sleep(Duration::from_millis(20));
        tick();
        let mut file = File::options().append(true).open(&path).unwrap();
        file.write_all(b"two\n").unwrap();
        assert_eq!(id(), first, "it only grew");
        assert_eq!(file_id(&file.metadata().unwrap()), first, "open or not");
        drop(file);
        let other = dir.path().join("other");
        std::fs::write(&other, "one\n").unwrap();
        std::fs::rename(&other, &path).unwrap();
        assert_ne!(id().inode, first.inode);
        std::fs::remove_file(&path).unwrap();
        tick();
        std::fs::write(&path, "one\n").unwrap();
        // Whether or not it was given the number of the first one again.
        assert_ne!(id().created, first.created);
    }

    #[test]
    fn write_private_leaves_a_0600_file_and_no_temporary() {
        let dir = crate::platform::testing::TempDir::new("wp");
        let path = dir.path().join("claude-settings.json");
        crate::platform::write_private(&path, b"one").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        let mode = std::fs::symlink_metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o600);
        // A temporary of a live writer is left alone, and this write fails.
        let tmp = dir.path().join(".claude-settings.json.tmp");
        std::fs::write(&tmp, "live").unwrap();
        assert!(crate::platform::write_private(&path, b"lost").is_err());
        assert_eq!(std::fs::read(&tmp).unwrap(), b"live");
        assert_eq!(std::fs::read(&path).unwrap(), b"one");
        // A dead writer's, older than about 10 s, is removed once and the write retried.
        let old = std::time::SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_modified(old)
            .unwrap();
        crate::platform::write_private(&path, b"two").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["claude-settings.json"]);
        // A symlink at the temporary's name is neither followed nor removed.
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, &tmp).unwrap();
        assert!(crate::platform::write_private(&path, b"three").is_err());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert_eq!(std::fs::read(&path).unwrap(), b"two");
        assert!(std::fs::symlink_metadata(&tmp).unwrap().file_type().is_symlink());
    }

    #[test]
    fn read_regular_capped_following_reads_through_a_link_to_a_small_file() {
        let dir = crate::platform::testing::TempDir::new("rrcf-small");
        let real = dir.path().join("real.json");
        std::fs::write(&real, b"{}").unwrap();
        let link = dir.path().join("settings.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // And a link to that link.
        let chain = dir.path().join("chain.json");
        std::os::unix::fs::symlink(&link, &chain).unwrap();
        for path in [&real, &link, &chain] {
            assert_eq!(read_regular_capped_following(path, 10).unwrap(), Some(b"{}".to_vec()));
        }
        assert_eq!(
            read_regular_capped_following(&dir.path().join("none"), 10).unwrap(),
            None
        );
        let dangling = dir.path().join("dangling.json");
        std::os::unix::fs::symlink(dir.path().join("nowhere"), &dangling).unwrap();
        assert_eq!(read_regular_capped_following(&dangling, 10).unwrap(), None);
    }

    #[test]
    fn read_regular_capped_following_refuses_a_fifo_a_device_and_a_big_file() {
        let dir = crate::platform::testing::TempDir::new("rrcf-bad");
        let fifo = dir.path().join("fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a NUL-terminated path that lives across the call.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let big = dir.path().join("big");
        std::fs::write(&big, vec![b' '; 11]).unwrap();
        for (name, target) in [
            ("to-fifo", fifo.as_path()),
            ("to-zero", Path::new("/dev/zero")),
            ("to-big", &big),
        ] {
            let link = dir.path().join(name);
            std::os::unix::fs::symlink(target, &link).unwrap();
            let start = Instant::now();
            assert_eq!(read_regular_capped_following(&link, 10).unwrap(), None, "{name}");
            assert!(start.elapsed() < Duration::from_secs(1), "{name} waited");
            assert_eq!(read_regular_capped_following(target, 10).unwrap(), None, "{name}");
        }
    }
}
