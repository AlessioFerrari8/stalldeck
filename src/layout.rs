//! Saved layouts: which panes were open, where, under what name, and on which session, so a
//! deck can be opened again as it was. Plain files, no terminal: `<name>.json` in the
//! `layouts` folder of the configuration directory.

use crate::command::CommandLine;
use crate::platform;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The format written today. A file with another version is refused, not guessed at.
pub const VERSION: u32 = 1;
/// The layout the daemon keeps up to date by itself, at every change of the panes.
pub const LAST: &str = "last";
/// What [`LAST`] held before a daemon first wrote it: the deck of the time before.
pub const PREVIOUS: &str = "previous";
/// Why no layout is saved under either name.
pub const KEPT_BY_DAEMON: &str = "the daemon writes `last` and `previous` itself: use another name";
/// The longest layout name.
pub const NAME_MAX: usize = 64;
/// The largest layout file read. One of a hundred panes is some 20 KB.
const FILE_MAX: u64 = 1 << 20;

/// How long another process that writes the same layout is waited for, and how long between two looks. It
/// takes about a millisecond, but for one that died in the middle.
const TURN_WITHIN: Duration = Duration::from_millis(500);
const TURN_PAUSE: Duration = Duration::from_millis(2);

/// One pane as saved.
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
pub struct SavedPane {
    /// `Kind::label`: claude, gemini, codex, agy, opencode or shell.
    pub kind: String,
    pub cwd: PathBuf,
    pub name: Option<String>,
    /// The id of the last session the pane's agent ran, for `--resume`.
    pub session: Option<String>,
    /// The program and arguments of a pane that runs a command; its `kind` is then `command`. A layout that
    /// has one is not opened before the user has read it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// The custom agent that command is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
}

impl SavedPane {
    /// The command it runs, when it runs one.
    pub fn runs(&self) -> Option<CommandLine> {
        (!self.command.is_empty()).then(|| CommandLine {
            argv: self.command.clone(),
            agent: self.agent.clone(),
        })
    }
}

/// A whole deck as saved.
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
pub struct Layout {
    pub version: u32,
    pub panes: Vec<SavedPane>,
    pub focus: usize,
    pub grid: bool,
    pub sidebar: bool,
}

/// Where layouts live, under the deck's configuration directory (`platform::config_dir`).
pub fn dir(config: &Path) -> PathBuf {
    config.join("layouts")
}

/// A name that is safe as a file name: 1 to 64 of `A-Z a-z 0-9 . _ -`, not starting with a
/// dot (no hidden files, no `..`).
pub fn valid_name(s: &str) -> bool {
    (1..=NAME_MAX).contains(&s.len())
        && !s.starts_with('.')
        && !s.contains("..")
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Whether `name` is the file of [`LAST`] or of [`PREVIOUS`], also where a file system does not tell `Last`
/// from `last`.
pub fn is_kept(name: &str) -> bool {
    name.eq_ignore_ascii_case(LAST) || name.eq_ignore_ascii_case(PREVIOUS)
}

/// That `name` can be one, or an error that says what a name is.
pub fn check_name(name: &str) -> Result<()> {
    if !valid_name(name) {
        bail!("`{name}` is not a layout name: use letters, digits, . _ -");
    }
    Ok(())
}

fn path(dir: &Path, name: &str) -> Result<PathBuf> {
    check_name(name)?;
    Ok(dir.join(format!("{name}.json")))
}

/// Whether there is a layout of this name in `dir`.
pub fn exists(dir: &Path, name: &str) -> bool {
    path(dir, name).is_ok_and(|file| file.exists())
}

/// Writes `l` as `<dir>/<name>.json`, creating `dir` if needed. Both are for this user only: the names of
/// the folders and the ids of the sessions say what somebody works on. The file is written beside its place
/// and then renamed over it, so a crash never leaves half a layout. Of several processes that write it at the
/// same time (each daemon keeps `last`, and a closed tmux server ends many decks) each waits for the others
/// for a moment, and the last one wins whole.
pub fn save(dir: &Path, name: &str, l: &Layout) -> Result<PathBuf> {
    let target = path(dir, name)?;
    platform::create_private_dirs(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let json = serde_json::to_string_pretty(l)? + "\n";
    let until = Instant::now() + TURN_WITHIN;
    let written = loop {
        match platform::write_private(&target, json.as_bytes()) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists && Instant::now() < until => std::thread::sleep(TURN_PAUSE),
            written => break written,
        }
    };
    written.with_context(|| format!("cannot write {}", target.display()))?;
    Ok(target)
}

/// Reads `<dir>/<name>.json`, which may be a link. What is no regular file is refused, since a read
/// of it may never end.
pub fn load(dir: &Path, name: &str) -> Result<Layout> {
    let file = path(dir, name)?;
    let read = platform::read_regular_capped_following(&file, FILE_MAX);
    let Some(text) = read.with_context(|| format!("cannot read {}", file.display()))? else {
        if !file.exists() {
            bail!("no layout named `{name}` in {}", dir.display());
        }
        bail!(
            "{} is not a regular file of at most {} MiB",
            file.display(),
            FILE_MAX >> 20
        );
    };
    let l: Layout = serde_json::from_slice(&text).with_context(|| format!("{} is not a layout", file.display()))?;
    if l.version != VERSION {
        bail!(
            "{} is layout version {}; this stalldeck reads version {VERSION}",
            file.display(),
            l.version
        );
    }
    Ok(l)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::testing::{self, TempDir, mode_of, set_mode};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fresh directory under the system temp dir, unique to this process and call.
    fn scratch() -> PathBuf {
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("stalldeck-layout-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn sample() -> Layout {
        Layout {
            version: VERSION,
            panes: vec![
                SavedPane {
                    kind: "claude".into(),
                    cwd: "/work/api".into(),
                    name: Some("review".into()),
                    session: Some("abc".into()),
                    command: Vec::new(),
                    agent: None,
                },
                SavedPane {
                    kind: "shell".into(),
                    cwd: "/tmp".into(),
                    name: None,
                    session: None,
                    command: Vec::new(),
                    agent: None,
                },
            ],
            focus: 1,
            grid: true,
            sidebar: false,
        }
    }

    #[test]
    fn a_layout_survives_a_roundtrip() {
        let l = sample();
        let json = serde_json::to_string(&l).unwrap();
        assert_eq!(serde_json::from_str::<Layout>(&json).unwrap(), l);
    }

    #[test]
    fn a_command_is_kept_as_its_words() {
        let mut l = sample();
        l.panes[1] = SavedPane {
            kind: "command".into(),
            command: ["sh", "-c", "npm run dev && true"].map(String::from).into(),
            agent: Some("web".into()),
            ..l.panes[1].clone()
        };
        let json = serde_json::to_string(&l).unwrap();
        assert!(
            json.contains(r#""command":["sh","-c","npm run dev && true"]"#),
            "{json}"
        );
        assert_eq!(serde_json::from_str::<Layout>(&json).unwrap(), l);
        let runs = l.panes[1].runs().unwrap();
        assert_eq!((runs.argv.len(), runs.agent.as_deref()), (3, Some("web")));
        assert_eq!(l.panes[0].runs(), None);
    }

    #[test]
    fn a_layout_of_an_older_stalldeck_still_loads() {
        // As 2.5 wrote it, without what was added since.
        let old = r#"{"version":1,"panes":[{"kind":"claude","cwd":"/work/api","name":null,"session":"abc"}],
            "focus":0,"grid":true,"sidebar":true}"#;
        let l: Layout = serde_json::from_str(old).unwrap();
        assert_eq!(l.panes[0].runs(), None);
        assert!(l.grid);
        // And one without commands is written as before, which an older one reads.
        let json = serde_json::to_string(&sample()).unwrap();
        assert!(!json.contains("command") && !json.contains("agent"), "{json}");
    }

    #[test]
    fn names_are_safe_file_names() {
        assert!(valid_name("work"));
        assert!(valid_name("a.b-c_1"));
        assert!(valid_name(&"a".repeat(64)));
        for bad in ["", "../x", "a/b", ".hidden", "a..b", "with space", "ünï"] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        assert!(!valid_name(&"a".repeat(65)));
    }

    #[test]
    fn layouts_live_in_the_config_dir() {
        assert_eq!(dir(Path::new("/c/stalldeck")), PathBuf::from("/c/stalldeck/layouts"));
    }

    #[test]
    fn save_then_load() {
        let d = scratch();
        let l = sample();
        let file = save(&d, "work", &l).unwrap();
        assert_eq!(file, d.join("work.json"));
        let left: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .collect();
        assert_eq!(
            left,
            vec![std::ffi::OsString::from("work.json")],
            "the temporary file is renamed"
        );
        let back = load(&d, "work");
        let missing = load(&d, "nope");
        std::fs::write(
            d.join("future.json"),
            r#"{"version":2,"panes":[],"focus":0,"grid":false,"sidebar":true}"#,
        )
        .unwrap();
        let future = load(&d, "future");
        let unsafe_name = save(&d, "../x", &l);
        std::fs::remove_dir_all(&d).unwrap();
        assert_eq!(back.unwrap(), l);
        assert!(missing.unwrap_err().to_string().contains("no layout named `nope`"));
        assert!(future.unwrap_err().to_string().contains("version 2"));
        assert!(unsafe_name.is_err());
    }

    #[test]
    fn a_layout_is_for_its_user_only() {
        let config = TempDir::new("layout-modes");
        let dir = config.path().join("stalldeck/layouts");
        let file = save(&dir, "work", &sample()).unwrap();
        let modes = || [&file, &dir, &config.path().join("stalldeck")].map(|path| mode_of(path));
        assert_eq!(modes(), [Some(0o600), Some(0o700), Some(0o700)]);
        // What the user has opened up stays so, but the file is made anew.
        set_mode(&file, 0o644).unwrap();
        set_mode(&dir, 0o755).unwrap();
        save(&dir, "work", &sample()).unwrap();
        assert_eq!(modes(), [Some(0o600), Some(0o755), Some(0o700)]);
    }

    #[test]
    fn another_process_that_writes_the_layout_is_waited_for() {
        let dir = TempDir::new("layout-turn");
        // What it has not renamed yet.
        let half = dir.path().join(".last.json.tmp");
        std::fs::write(&half, "{").unwrap();
        let from = Instant::now();
        assert!(save(dir.path(), LAST, &sample()).is_err(), "it takes too long");
        assert!(from.elapsed() >= TURN_WITHIN);
        let (file, done) = (dir.path().to_path_buf(), half.clone());
        let saved = testing::in_thread(move || save(&file, LAST, &sample()).map(drop).map_err(|e| e.to_string()));
        std::thread::sleep(Duration::from_millis(50));
        std::fs::remove_file(&done).unwrap();
        assert_eq!(saved.recv_timeout(Duration::from_secs(10)), Ok(Ok(())));
        assert_eq!(load(dir.path(), LAST).unwrap(), sample());
    }

    #[test]
    fn only_a_regular_file_of_a_reasonable_size_is_read() {
        let d = TempDir::new("layout-files");
        let l = sample();
        let real = save(d.path(), "real", &l).unwrap();
        // Linked on purpose, as from a folder of dotfiles.
        testing::symlink(&real, &d.path().join("linked.json")).unwrap();
        assert_eq!(load(d.path(), "linked").unwrap(), l);

        testing::fifo(&d.path().join("fifo.json")).unwrap();
        std::fs::write(d.path().join("big.json"), vec![b' '; FILE_MAX as usize + 1]).unwrap();
        for name in ["fifo", "big"] {
            let dir = d.path().to_path_buf();
            let loaded = testing::in_thread(move || load(&dir, name));
            let loaded = loaded.recv_timeout(Duration::from_secs(10)).expect("it does not wait");
            let refused = loaded.unwrap_err().to_string();
            assert!(refused.ends_with("is not a regular file of at most 1 MiB"), "{refused}");
        }
    }

    #[test]
    fn decks_saving_the_same_layout_at_once_all_succeed() {
        let d = scratch();
        let l = sample();
        let results: Vec<_> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| scope.spawn(|| (0..25).all(|_| save(&d, LAST, &l).is_ok())))
                .collect();
            workers.into_iter().map(|w| w.join().unwrap()).collect()
        });
        let back = load(&d, LAST);
        let left = std::fs::read_dir(&d).unwrap().count();
        std::fs::remove_dir_all(&d).unwrap();
        assert!(results.iter().all(|&ok| ok), "every save went through");
        assert_eq!(back.unwrap(), l);
        assert_eq!(left, 1, "no temporary file is left behind");
    }
}
