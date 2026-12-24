//! What differs between systems, so that nothing else in the crate has to know which one it
//! runs on.

use std::ffi::{OsStr, OsString};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::*;

/// Looks up an environment variable. The process's own is [`process_env`]; tests pass a fake
/// one, so none of them has to change the real environment.
pub type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// The environment of this process.
pub fn process_env(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

/// The most variables a client gives a pane. The list is far shorter, but for the `LC_*`.
const ENV_VARS_MAX: usize = 64;
/// The longest value one of them can have, in bytes.
const ENV_VALUE_MAX: usize = 64 << 10;

/// What of a client's variables goes to the panes it starts (spec §4.3): those on the list of
/// [`env_allowed`], within the limits, and with a value that can be given to a program. The client
/// asks this of its own, and the daemon asks it again of what it is sent.
pub fn allowed_env(vars: impl IntoIterator<Item = (String, String)>) -> Vec<(String, String)> {
    let allowed = vars
        .into_iter()
        .filter(|(name, value)| env_allowed(name) && env_value_fits(value));
    allowed.take(ENV_VARS_MAX).collect()
}

/// The variables of this process that a client sends with every request that starts panes, and the names of
/// those that are on the list and cannot be sent: a message carries UTF-8 only, and no value over the
/// limit. They will be missing in the panes, which the user is to be told.
///
/// Of `PATH` only the folders that cannot be sent are left out: without it no agent would be found.
pub fn client_env() -> (Vec<(String, String)>, Vec<String>) {
    sendable(std::env::vars_os())
}

fn sendable(vars: impl Iterator<Item = (OsString, OsString)>) -> (Vec<(String, String)>, Vec<String>) {
    let (mut sent, mut left_out) = (Vec::new(), Vec::new());
    for (name, value) in vars {
        let Some(name) = name.into_string().ok().filter(|name| env_allowed(name)) else {
            continue;
        };
        let value = match value.into_string() {
            Err(path) if name.eq_ignore_ascii_case("PATH") => utf8_folders(&path),
            value => value.ok(),
        };
        match value.filter(|value| env_value_fits(value)) {
            Some(value) => sent.push((name, value)),
            None => left_out.push(name),
        }
    }
    (allowed_env(sent), left_out)
}

/// The value of a `PATH` without the folders whose name is not UTF-8. `None` when no other is in it.
fn utf8_folders(path: &OsStr) -> Option<String> {
    let folders: Vec<_> = std::env::split_paths(path)
        .filter(|dir| dir.to_str().is_some())
        .collect();
    if folders.is_empty() {
        return None;
    }
    std::env::join_paths(folders).ok()?.into_string().ok()
}

fn env_value_fits(value: &str) -> bool {
    value.len() <= ENV_VALUE_MAX && !value.contains('\0')
}

/// Whether a daemon can listen at `path` as far as its length goes: an error that names the
/// limit when it is longer than [`SOCKET_PATH_MAX`], or when it is empty, which Linux would take
/// for a request to make up a name that no file permission protects.
pub fn check_socket_path(path: &std::path::Path) -> std::io::Result<()> {
    let len = path.as_os_str().len();
    let why = match len {
        0 => "the socket path is empty".to_string(),
        len if len > SOCKET_PATH_MAX => format!(
            "socket path {} is {len} bytes, longer than the {SOCKET_PATH_MAX} this system allows",
            path.display()
        ),
        _ => return Ok(()),
    };
    Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, why))
}

/// Whether the process at the other end of a connection is let in: only one of the same user.
/// Credentials that cannot be read mean no (spec §4.2).
pub fn accept_peer(peer_euid: Option<u32>, my_euid: u32) -> bool {
    peer_euid == Some(my_euid)
}

/// A temporary this old is a dead writer's, not a live one's.
const STALE_TMP: std::time::Duration = std::time::Duration::from_secs(10);

/// Writes `bytes` to `path` whole or not at all: into `.<name>.tmp` beside it, created new
/// with [`create_private_file`] (mode `0600`, no symlink followed), then renamed over `path`.
/// The temporary has one name per file, so the threads of this process take turns; the one of
/// another process that is writing is an error.
pub fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::{ErrorKind, Write};
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidInput, "a path with no file name"))?;
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    // It guards no data, so a writer that panicked left nothing half done in it.
    let _turn = TURN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut file = match create_private_file(&tmp) {
        // A live writer's temporary is left alone; a dead one's (a plain file older than
        // about 10 s) is removed once and the creation retried.
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let meta = std::fs::symlink_metadata(&tmp)?;
            let old = meta
                .modified()
                .ok()
                .and_then(|m| std::time::SystemTime::now().duration_since(m).ok())
                .is_some_and(|age| age > STALE_TMP);
            if !(meta.file_type().is_file() && old) {
                return Err(e);
            }
            std::fs::remove_file(&tmp)?;
            create_private_file(&tmp)?
        }
        other => other?,
    };
    let written = file.write_all(bytes).and_then(|()| file.flush());
    drop(file);
    let done = written.and_then(|()| std::fs::rename(&tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done
}

/// How a program is told to end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// Its terminal is gone. It can still clean up, or not mind.
    HangUp,
    /// At once.
    Kill,
}

/// What the terminal has for the deck.
#[derive(Debug, PartialEq)]
pub enum Tty {
    /// Bytes to read.
    Input,
    /// Nothing within the timeout.
    Quiet,
    /// Hung up: the window was closed or the multiplexer killed.
    Gone,
}

/// What tests need from the system, so that none of them names one. Integration tests cannot
/// see this and have their own, in `tests/common`.
#[cfg(test)]
pub mod testing {
    #[cfg(unix)]
    pub use super::unix::testing::*;

    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    /// Runs `job` on a thread of its own and hands over what it answers, so that a test waits
    /// for a blocking call with a limit and fails, not hangs, when the call never returns.
    pub fn in_thread<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
        let (tell, answer) = mpsc::channel();
        std::thread::spawn(move || tell.send(job()));
        answer
    }

    /// What a client may send of its environment on every system.
    pub const SENT_EVERYWHERE: [&str; 3] = ["PATH", "VIRTUAL_ENV", "LANG"];
    /// And what it may send everywhere but on Windows, with two for all that start with `LC_`.
    pub const NOT_SENT_ON_WINDOWS: [&str; 6] = [
        "SSH_AUTH_SOCK",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "DBUS_SESSION_BUS_ADDRESS",
        "LC_ALL",
        "LC_CTYPE",
    ];

    /// What a client may send on this system. Spelled out here, and not asked of the list that is tested: a name
    /// that is missing there would not be missed.
    pub fn client_names() -> Vec<&'static str> {
        let more = NOT_SENT_ON_WINDOWS.iter().filter(|_| !cfg!(windows));
        SENT_EVERYWHERE.iter().chain(more).copied().collect()
    }

    /// A directory under the system's temporary one, removed with what is in it on drop.
    pub struct TempDir(PathBuf);

    impl TempDir {
        /// An empty one, unique to this process and call; `tag` says whose it is.
        pub fn new(tag: &str) -> TempDir {
            TempDir::new_in(&std::env::temp_dir(), tag)
        }

        /// As [`TempDir::new`], under `base`.
        pub fn new_in(base: &Path, tag: &str) -> TempDir {
            static N: AtomicUsize = AtomicUsize::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let dir = base.join(format!("stalldeck-{tag}-{}-{n}", std::process::id()));
            // Left over by an earlier process of the same id that did not get to drop it.
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir(&dir).expect("a temporary directory");
            TempDir(dir)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn temp_dirs_are_unique_exist_and_go_away() {
            let (a, b) = (TempDir::new("x"), TempDir::new("x"));
            assert_ne!(a.path(), b.path());
            assert!(a.path().is_dir() && b.path().is_dir());
            let gone = a.path().to_path_buf();
            std::fs::write(gone.join("f"), "").unwrap();
            drop(a);
            assert!(!gone.exists());
        }

        #[test]
        fn script_gives_the_unix_form_here() {
            if cfg!(unix) {
                assert_eq!(shell(), "/bin/sh");
                let sh = ("/bin/sh".to_string(), vec!["-c".to_string(), "echo a".to_string()]);
                assert_eq!(script("echo a", Some("echo b")), Some(sh));
                assert!(script("x", None).is_some());
                let bash_form = ("/bin/bash".to_string(), vec!["-c".to_string(), "x".to_string()]);
                assert_eq!(bash("x"), Some(bash_form));
            }
        }

        #[test]
        fn modes_are_set_and_read() {
            let dir = TempDir::new("modes");
            let (file, link) = (dir.path().join("f"), dir.path().join("l"));
            std::fs::write(&file, "").unwrap();
            set_mode(&file, 0o640).unwrap();
            assert_eq!(mode_of(&file), Some(0o640));
            symlink(&file, &link).unwrap();
            assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    /// What only `src/platform/` may name anywhere, put together from pieces so that the list
    /// does not match itself. The last two are what a grouped `use std::{..}` leaves.
    fn tokens() -> [&'static str; 7] {
        [
            concat!("li", "bc::"),
            concat!("signal", "_hook"),
            concat!("windows", "_sys"),
            concat!("interprocess", "::os"),
            concat!("std", "::os::"),
            concat!("os", "::un", "ix"),
            concat!("os", "::win", "dows"),
        ]
    }

    /// Whether `c` can be part of an identifier.
    fn in_word(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    /// The words of a `cfg` condition that name a system.
    const SYSTEMS: [&str; 4] = [
        concat!("un", "ix"),
        concat!("win", "dows"),
        concat!("target", "_os"),
        concat!("target", "_family"),
    ];

    /// Where, from the start of `inside`, a condition names one of `words`, up to the
    /// parenthesis that closes it.
    fn words_in(inside: &str, words: &[&str]) -> Vec<usize> {
        let mut depth = 0usize;
        let end = inside.find(|c| match c {
            '(' => {
                depth += 1;
                false
            }
            ')' if depth == 0 => true,
            ')' => {
                depth -= 1;
                false
            }
            _ => false,
        });
        let inside = &inside[..end.unwrap_or(inside.len())];
        let mut found = Vec::new();
        let mut at = 0;
        for word in inside.split(|c| !in_word(c)) {
            if words.contains(&word) {
                found.push(at);
            }
            // Every separator is one byte or more; take its real length.
            at += word.len();
            at += inside[at..].chars().next().map_or(0, char::len_utf8);
        }
        found
    }

    /// The numbers (from 1) of the lines of `text` that name one system, in code or comments:
    /// one of the [`tokens`], or a system in the condition of a `cfg`, however it is wrapped.
    fn violations(text: &str) -> Vec<usize> {
        let line_of = |at: usize| text[..at].matches('\n').count() + 1;
        let mut lines = std::collections::BTreeSet::new();
        for token in tokens() {
            lines.extend(text.match_indices(token).map(|(at, _)| line_of(at)));
        }
        for open in [concat!("cf", "g("), concat!("cf", "g!("), concat!("cf", "g_attr(")] {
            for (at, _) in text.match_indices(open) {
                if text[..at].ends_with(in_word) {
                    continue;
                }
                let start = at + open.len();
                lines.extend(
                    words_in(&text[start..], &SYSTEMS)
                        .into_iter()
                        .map(|i| line_of(start + i)),
                );
            }
        }
        lines.into_iter().collect()
    }

    /// The `.rs` files under `dir`, without the directory `skip`.
    fn sources(dir: &Path, skip: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path != skip {
                    sources(&path, skip, found);
                }
            } else if path.extension().is_some_and(|e| e == "rs") {
                found.push(path);
            }
        }
    }

    #[test]
    fn violations_finds_each_token() {
        let flagged = [
            concat!("#[cf", "g(un", "ix)]"),
            concat!("#[cf", "g(win", "dows)]"),
            concat!("#[cf", "g(target", "_os = \"linux\")]"),
            concat!("#[cf", "g_attr(un", "ix, ignore)]"),
            concat!("#[cf", "g_attr(win", "dows, ignore)]"),
            concat!("#[cf", "g_attr(target", "_os = \"macos\", ignore)]"),
            concat!("let n = li", "bc::poll(p, 1, 0);"),
            concat!("use signal", "_hook::flag;"),
            concat!("use windows", "_sys::Win32;"),
            concat!("use interprocess", "::os::unix;"),
            concat!("use std", "::os::fd::RawFd;"),
            concat!("// as li", "bc::select does"),
            concat!("if cf", "g!(un", "ix) {"),
            concat!("if cf", "g!(win", "dows) {"),
            concat!("if cf", "g!(target", "_os = \"macos\") {"),
            concat!("#[cf", "g(not(win", "dows))]"),
            concat!("#[cf", "g(all(un", "ix, test))]"),
            concat!("#[cf", "g(any(target", "_os = \"linux\", test))]"),
            concat!("#[cf", "g(target", "_family = \"unix\")]"),
            concat!("#[cf", "g_attr(not(un", "ix), ignore)]"),
            concat!("use std::{os", "::un", "ix::fs, path::Path};"),
            concat!("use std::{io, os", "::win", "dows};"),
        ];
        for line in flagged {
            assert_eq!(violations(line), [1], "{line}");
        }
        let text = format!("fn a() {{}}\n{}\n\n    /// {}\n", flagged[0], flagged[6]);
        assert_eq!(violations(&text), [2, 4]);
        // As rustfmt wraps a long list: the line reported is the one that names the system.
        let wrapped = concat!(
            "#[cf",
            "g(any(\n    test,\n    all(un",
            "ix, debug_assertions),\n))]\nfn a() {}"
        );
        assert_eq!(violations(wrapped), [3]);
        let fine = "#[cfg(test)]\nif cfg!(debug_assertions) {}\nuse std::ffi::OsString;\n// unix, windows, libc\n\
                    #[cfg(all(test, feature = \"unix_like\"))]\nfn windows(unix: u8) {}";
        assert_eq!(violations(fine), [0usize; 0]);
    }

    #[test]
    fn no_platform_code_outside_the_seam() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let src = root.join("src");
        let mut files = Vec::new();
        sources(&src, &src.join("platform"), &mut files);
        files.sort();
        assert!(files.contains(&src.join("lib.rs")), "nothing was scanned: {files:?}");
        let mut hits = Vec::new();
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            let name = file.strip_prefix(root).unwrap().display();
            hits.extend(violations(&text).into_iter().map(|line| format!("{name}:{line}")));
        }
        assert!(
            hits.is_empty(),
            "only src/platform may name a system:\n{}",
            hits.join("\n")
        );
    }

    /// Where code may be built only with stalltop (spec §4.6.8): the stats source, the pane
    /// matcher, the stalltop parts of the limits dock, phase 5's usage, and the `mod` lines
    /// that declare them. Several do not exist yet.
    const STALLTOP_MODULES: [&str; 8] = [
        "src/lib.rs",
        "src/stats.rs",
        "src/link.rs",
        "src/limits/mod.rs",
        "src/limits/codex.rs",
        "src/limits/banner.rs",
        "src/limits/collect.rs",
        "src/usage/",
    ];

    /// The numbers (from 1) of the lines of `text` that put code behind stalltop: the word in
    /// the condition of a `cfg`, however it is wrapped.
    fn stalltop_cfgs(text: &str) -> Vec<usize> {
        let line_of = |at: usize| text[..at].matches('\n').count() + 1;
        let mut lines = std::collections::BTreeSet::new();
        for open in [concat!("cf", "g("), concat!("cf", "g!("), concat!("cf", "g_attr(")] {
            for (at, _) in text.match_indices(open) {
                if text[..at].ends_with(in_word) {
                    continue;
                }
                let start = at + open.len();
                let found = words_in(&text[start..], &[concat!("stall", "top")]);
                lines.extend(found.into_iter().map(|i| line_of(start + i)));
            }
        }
        lines.into_iter().collect()
    }

    #[test]
    fn stalltop_cfgs_finds_each_form() {
        let flagged = [
            concat!("#[cf", "g(stall", "top)]"),
            concat!("#[cf", "g(not(stall", "top))]"),
            concat!("#[cf", "g(all(test, stall", "top))]"),
            concat!("#[cf", "g_attr(stall", "top, ignore)]"),
            concat!("if cf", "g!(stall", "top) {"),
        ];
        for line in flagged {
            assert_eq!(stalltop_cfgs(line), [1], "{line}");
        }
        let wrapped = concat!("#[cf", "g(any(\n    test,\n    stall", "top,\n))]\nfn a() {}");
        assert_eq!(stalltop_cfgs(wrapped), [3]);
        let fine = "#[cfg(test)]\n// stalltop is optional\nuse crate::model;\n#[cfg(feature = \"stalltop_x\")]";
        assert_eq!(stalltop_cfgs(fine), [0usize; 0]);
    }

    #[test]
    fn stalltop_cfg_only_in_its_modules() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let src = root.join("src");
        let mut files = Vec::new();
        // The platform directory too: nothing there depends on stalltop.
        sources(&src, Path::new(""), &mut files);
        files.sort();
        assert!(files.contains(&src.join("stats.rs")), "nothing was scanned: {files:?}");
        let mut hits = Vec::new();
        for file in files {
            let name = file.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
            if STALLTOP_MODULES
                .iter()
                .any(|m| name == *m || (m.ends_with('/') && name.starts_with(m)))
            {
                continue;
            }
            let text = std::fs::read_to_string(&file).unwrap();
            hits.extend(stalltop_cfgs(&text).into_iter().map(|line| format!("{name}:{line}")));
        }
        assert!(
            hits.is_empty(),
            "only the modules of spec §4.6.8 may depend on stalltop:\n{}",
            hits.join("\n")
        );
    }

    #[test]
    fn two_threads_can_write_the_same_private_file() {
        let dir = testing::TempDir::new("wp-threads");
        let path = dir.path().join("settings.json");
        let start = std::sync::Barrier::new(8);
        let body = |thread: u8| vec![b'a' + thread; 4096];
        let write = &|thread| -> Vec<std::io::Error> {
            start.wait();
            (0..50)
                .filter_map(|_| write_private(&path, &body(thread)).err())
                .collect()
        };
        let failures: Vec<_> = std::thread::scope(|scope| {
            let writers: Vec<_> = (0..8).map(|n| scope.spawn(move || write(n))).collect();
            writers.into_iter().flat_map(|w| w.join().unwrap()).collect()
        });
        assert!(failures.is_empty(), "{} writes failed: {}", failures.len(), failures[0]);
        let written = std::fs::read(&path).unwrap();
        assert!((0..8).any(|n| written == body(n)), "one of them, whole");
        let left = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(left, 1, "no temporary is left behind");
    }

    #[test]
    fn accept_peer_table() {
        assert!(accept_peer(Some(1000), 1000));
        assert!(!accept_peer(Some(1001), 1000));
        // Root is another user too.
        assert!(!accept_peer(Some(0), 1000));
        assert!(!accept_peer(None, 1000), "credentials that cannot be read mean no");
    }

    #[test]
    fn a_process_table_only_on_linux() {
        assert_eq!(has_process_table(), cfg!(target_os = "linux"));
    }

    /// A fake environment holding only `vars`.
    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let map: HashMap<String, OsString> = vars.iter().map(|&(k, v)| (k.into(), v.into())).collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn the_allow_list_per_system() {
        let windows = cfg!(windows);
        for name in testing::SENT_EVERYWHERE {
            assert!(env_allowed(name), "{name}");
        }
        for name in ["PATHEXT", "Path"] {
            assert_eq!(env_allowed(name), windows, "{name}");
        }
        for name in testing::NOT_SENT_ON_WINDOWS {
            assert_eq!(env_allowed(name), !windows, "{name}");
        }
        for name in [
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
            "STALLDECK_CLAUDE_TAP",
            "STALLDECK_LIMITS_DIR",
            "HOME",
            "SHELL",
            "TERM",
            "COLORTERM",
            "NO_COLOR",
            // Those of the terminal or the session the client is in, which the pane is not.
            "TMUX",
            "SSH_TTY",
            "TERM_PROGRAM",
            "XAUTHORITY",
            "LANGUAGE",
            // Those that have a program run something else first.
            "NODE_OPTIONS",
            "BASH_ENV",
            "ENV",
            "PYTHONPATH",
            "",
            "PATH ",
            "MANPATH",
            "LC",
            "LC_",
            // These would set another variable than the one they name, or none.
            "LC_ALL=x",
            "LC_ALL\0",
        ] {
            assert!(!env_allowed(name), "{name:?}");
        }
    }

    #[test]
    fn what_a_client_sends_has_limits() {
        let var = |name: &str, value: &str| (name.to_string(), value.to_string());
        let longest = "x".repeat(64 << 10);
        let given = vec![
            var("PATH", "/client/bin"),
            var("LD_PRELOAD", "/evil.so"),
            var("LANG", ""),
            var("VIRTUAL_ENV", "/a\0b"),
            var("DISPLAY", &format!("{longest}x")),
            var("LC_ALL", &longest),
            // Fewer characters than the limit has bytes, and more bytes.
            var("LC_CTYPE", &"\u{20ac}".repeat(30_000)),
        ];
        let kept = allowed_env(given);
        let sizes: Vec<_> = kept.iter().map(|(name, value)| (name.as_str(), value.len())).collect();
        assert_eq!(sizes, [("PATH", 11), ("LANG", 0), ("LC_ALL", 64 << 10)]);
        // Those that are not let in take nobody's place.
        let many = (0..100).flat_map(|n| [var("NO", ""), var(&format!("LC_{n}"), "C")]);
        let kept: Vec<_> = (0..64).map(|n| var(&format!("LC_{n}"), "C")).collect();
        assert_eq!(allowed_env(many), kept);
    }

    #[test]
    fn a_client_sends_what_a_message_can_carry() {
        let broken = testing::path_not_utf8().into_os_string();
        let vars = [
            // One that cannot be sent keeps none of those after it back.
            ("VIRTUAL_ENV".into(), broken.clone()),
            ("PATH".into(), "/client/bin".into()),
            ("SSH_AUTH_SOCK".into(), "/agent".into()),
            ("LANG".into(), "C.UTF-8".into()),
            (broken.clone(), "x".into()),
            ("HOME".into(), broken),
            ("DISPLAY".into(), "x".repeat((64 << 10) + 1).into()),
        ];
        let (sent, left_out) = sendable(vars.into_iter());
        let var = |name: &str, value: &str| (name.to_string(), value.to_string());
        let mut expected = vec![var("PATH", "/client/bin"), var("LANG", "C.UTF-8")];
        if !cfg!(windows) {
            expected.insert(1, var("SSH_AUTH_SOCK", "/agent"));
        }
        assert_eq!(sent, expected);
        assert_eq!(
            left_out,
            ["VIRTUAL_ENV", "DISPLAY"],
            "what is not on the list is no loss"
        );
        // The variables of the tests' own process, of which it has this one everywhere.
        let (own, _) = client_env();
        let text = |(name, value): (OsString, OsString)| Some((name.into_string().ok()?, value.into_string().ok()?));
        assert_eq!(own, allowed_env(std::env::vars_os().filter_map(text)));
        let path = own.iter().find(|(name, _)| name.eq_ignore_ascii_case("PATH"));
        assert_eq!(path.map(|(_, value)| value.into()), process_env("PATH"));
    }

    #[test]
    fn a_path_is_sent_without_the_folders_that_cannot_be() {
        let broken = testing::path_not_utf8();
        let path = |dirs: &[&std::path::Path]| std::env::join_paths(dirs).unwrap();
        let (a, b) = (std::path::Path::new("/a"), std::path::Path::new("/b"));
        let (sent, left_out) = sendable([("PATH".into(), path(&[a, &broken, b]))].into_iter());
        let kept = path(&[a, b]).into_string().unwrap();
        assert_eq!(sent, [("PATH".to_string(), kept)]);
        assert!(left_out.is_empty());
        let (sent, left_out) = sendable([("PATH".into(), path(&[&broken]))].into_iter());
        assert!(sent.is_empty());
        assert_eq!(left_out, ["PATH"]);
    }

    #[test]
    fn config_dir_prefers_xdg_config_home() {
        let e = env(&[("XDG_CONFIG_HOME", "/c"), ("HOME", "/h")]);
        assert_eq!(config_dir(&e), Some(PathBuf::from("/c/stalldeck")));
    }

    #[test]
    fn config_dir_falls_back_to_home_dot_config() {
        let e = env(&[("HOME", "/h")]);
        assert_eq!(config_dir(&e), Some(PathBuf::from("/h/.config/stalldeck")));
    }

    #[test]
    fn empty_and_relative_values_are_ignored() {
        let fallback = Some(PathBuf::from("/h/.config/stalldeck"));
        for bad in ["", "rel/path"] {
            let e = env(&[("XDG_CONFIG_HOME", bad), ("HOME", "/h")]);
            assert_eq!(config_dir(&e), fallback, "XDG_CONFIG_HOME={bad:?}");
            let e = env(&[("HOME", bad)]);
            assert_eq!(home_dir(&e), None, "HOME={bad:?}");
            assert_eq!(config_dir(&e), None, "HOME={bad:?}");
            assert_eq!(state_dir(&e), None, "HOME={bad:?}");
        }
    }

    #[test]
    fn state_dir_uses_xdg_state_home_then_local_state() {
        let e = env(&[("XDG_STATE_HOME", "/s"), ("HOME", "/h")]);
        assert_eq!(state_dir(&e), Some(PathBuf::from("/s/stalldeck")));
        let e = env(&[("HOME", "/h")]);
        assert_eq!(state_dir(&e), Some(PathBuf::from("/h/.local/state/stalldeck")));
    }

    #[test]
    fn no_home_means_no_directories() {
        let e = env(&[]);
        assert_eq!(home_dir(&e), None);
        assert_eq!(config_dir(&e), None);
        assert_eq!(state_dir(&e), None);
    }
}
