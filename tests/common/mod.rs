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
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("stalldeck-{tag}-{}-{n}", std::process::id()));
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
