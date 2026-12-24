//! Gets what the user has copied onto the clipboard of their own system, from a terminal.
//!
//! The terminal is asked with OSC 52, which reaches the user's system over SSH too, but not every terminal
//! heeds it: GNOME's (VTE) ignore it. So where the deck runs on the user's own Wayland session, `wl-copy` is
//! given the text as well.

use crate::platform;
use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::channel;
use std::thread;
use std::time::Duration;

/// How the text gets there, besides the OSC 52 that is always written.
#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    /// This program takes it to the clipboard.
    Helper(PathBuf),
    /// The terminal is all there is.
    Terminal,
    /// The terminal is all there is, and it is one that ignores the request.
    Ignored,
}

/// The way from here, as the environment of which `var` reads tells it.
pub fn route(var: impl Fn(&str) -> Option<OsString>) -> Route {
    let set = |name: &str| var(name).is_some_and(|value| !value.is_empty());
    // Over SSH the clipboard of this machine is not the user's.
    let local = !set("SSH_CONNECTION") && !set("SSH_TTY");
    if local
        && set("WAYLAND_DISPLAY")
        && let Some(helper) = var("PATH").and_then(|path| found("wl-copy", &path))
    {
        return Route::Helper(helper);
    }
    if set("VTE_VERSION") {
        Route::Ignored
    } else {
        Route::Terminal
    }
}

/// Where `program` is in the directories of `path`.
fn found(program: &str, path: &OsStr) -> Option<PathBuf> {
    let mut places = std::env::split_paths(path).map(|dir| dir.join(program));
    places.find(|place| place.to_str().is_some_and(|place| platform::on_path(place, path)))
}

/// Gives `text` to `helper` and waits until it has it, which is at once: `wl-copy` goes on in the
/// background for as long as the text is the clipboard's. One that has not ended after `within` is not
/// waited for any longer, so that the deck does not stand with it.
pub fn feed(helper: &Path, text: &str, within: Duration) -> io::Result<()> {
    let (said, hear) = channel();
    let (program, text) = (helper.to_path_buf(), text.to_string());
    thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || said.send(run(&program, &text)))?;
    let silent = || io::Error::other(format!("{} does not answer", helper.display()));
    hear.recv_timeout(within).unwrap_or_else(|_| Err(silent()))
}

fn run(helper: &Path, text: &str) -> io::Result<()> {
    let mut child = Command::new(helper)
        .args(["--type", "text/plain"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // Dropped with the write, which is the end of the text for the program.
    let written = child.stdin.take().map(|mut stdin| stdin.write_all(text.as_bytes()));
    let status = child.wait()?;
    written.transpose()?;
    match status.success() {
        true => Ok(()),
        false => Err(io::Error::other(format!("{} failed: {status}", helper.display()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::testing::{self, TempDir};
    use std::fs;

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        |name| vars.iter().find(|(n, _)| *n == name).map(|(_, v)| v.into())
    }

    /// A `wl-copy` that writes its arguments and what it reads beside itself, and ends as `exit` says.
    fn fake(dir: &TempDir, exit: u8) -> PathBuf {
        let program = dir.path().join("wl-copy");
        let script = format!("#!/bin/sh\necho \"$@\" > \"$0.args\"\ncat > \"$0.text\"\nexit {exit}\n");
        fs::write(&program, script).unwrap();
        testing::set_mode(&program, 0o700).unwrap();
        program
    }

    #[test]
    fn wl_copy_is_used_on_the_users_own_wayland_session_only() {
        let dir = TempDir::new("clip");
        let program = fake(&dir, 0);
        let path = dir.path().to_str().unwrap();
        let wayland = [("WAYLAND_DISPLAY", "wayland-0"), ("PATH", path)];
        assert_eq!(route(env(&wayland)), Route::Helper(program.clone()));
        let vte = [wayland[0], wayland[1], ("VTE_VERSION", "8003")];
        assert_eq!(route(env(&vte)), Route::Helper(program));
        for ssh in ["SSH_CONNECTION", "SSH_TTY"] {
            let away = [wayland[0], wayland[1], (ssh, "x")];
            assert_eq!(route(env(&away)), Route::Terminal, "{ssh}");
        }
        assert_eq!(route(env(&[("PATH", path)])), Route::Terminal, "no Wayland");
        assert_eq!(route(env(&[wayland[0], ("PATH", "/nowhere")])), Route::Terminal);
        let ignored = [("VTE_VERSION", "8003"), ("PATH", path)];
        assert_eq!(route(env(&ignored)), Route::Ignored);
    }

    #[test]
    fn the_helper_is_given_the_text_as_plain_text_and_its_failure_is_told() {
        if !Path::new("/bin/sh").is_file() {
            return;
        }
        let dir = TempDir::new("clip");
        let program = fake(&dir, 0);
        let limit = Duration::from_secs(30);
        feed(&program, "two\nlines, àè", limit).unwrap();
        let read = |name: &str| fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(read("wl-copy.text"), "two\nlines, àè");
        assert_eq!(read("wl-copy.args"), "--type text/plain\n");
        let failed = feed(&fake(&dir, 1), "x", limit).unwrap_err();
        assert!(failed.to_string().contains("failed"), "{failed}");
        assert!(feed(&dir.path().join("missing"), "x", limit).is_err());
    }
}
