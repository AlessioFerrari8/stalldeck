#![allow(dead_code)]
// Every integration test file includes this with `mod common;` and uses a different part of
// it, and an unused function would fail `clippy -D warnings`.

//! What the integration tests need from the system. The library's own is
//! `platform::testing`, which only its unit tests can see.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

pub fn shell() -> &'static str {
    if cfg!(windows) { "cmd.exe" } else { "/bin/sh" }
}

/// The program and arguments that run a test's script: `unix`, or `windows` on Windows, where
/// there is `None` for a test that has no twin and so returns early.
pub fn script(unix: &str, windows: Option<&str>) -> Option<(String, Vec<String>)> {
    let (flags, script): (&[&str], &str) = if cfg!(windows) {
        (&["/d", "/c"], windows?)
    } else {
        (&["-c"], unix)
    };
    let args = flags.iter().copied().chain([script]).map(String::from).collect();
    Some((shell().into(), args))
}

/// As [`script`], for what only bash does. `None` on Windows.
pub fn bash(script: &str) -> Option<(String, Vec<String>)> {
    (!cfg!(windows)).then(|| ("/bin/bash".into(), vec!["-c".into(), script.into()]))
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

/// Where a test's daemon listens: a path no other test has, in a directory of its own that
/// goes away with it.
pub struct Endpoint {
    path: PathBuf,
    _dir: TempDir,
}

impl Endpoint {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// A free [`Endpoint`] in a private (`0700`) directory. Its path is shorter than 90 bytes, so
/// that it can be bound on macOS too, whose temporary directory has a long name.
pub fn endpoint() -> Endpoint {
    // What is added to the base is at most 38 bytes for a six-digit count.
    let base = Some(std::env::temp_dir())
        .filter(|base| base.as_os_str().len() <= 50)
        .unwrap_or_else(|| "/tmp".into());
    let dir = TempDir::new_in(&base, "ep");
    let private = dir.path().join("r");
    stalldeck::runtime::ensure_dir(&private).expect("a private directory");
    Endpoint {
        path: private.join(stalldeck::runtime::SOCKET),
        _dir: dir,
    }
}
