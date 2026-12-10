//! Saved layouts: which panes were open, where, under what name, and on which session, so a
//! deck can be opened again as it was. Plain files, no terminal: `<name>.json` in
//! `$XDG_CONFIG_HOME/stalldeck/layouts`.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// The format written today. A file with another version is refused, not guessed at.
pub const VERSION: u32 = 1;
/// The layout written every time the deck ends normally.
pub const LAST: &str = "last";
/// The longest layout name.
pub const NAME_MAX: usize = 64;

/// One pane as saved.
#[derive(Serialize, Deserialize, Debug, PartialEq, Clone)]
pub struct SavedPane {
    /// `Kind::label`: claude, gemini, codex or shell.
    pub kind: String,
    pub cwd: PathBuf,
    pub name: Option<String>,
    /// The id of the last session the pane's agent ran, for `--resume`.
    pub session: Option<String>,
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

/// Where layouts live: `$XDG_CONFIG_HOME/stalldeck/layouts`, else
/// `$HOME/.config/stalldeck/layouts`. Empty or relative values are ignored, as the XDG spec
/// asks.
pub fn dir(env_xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    let absolute = |v: Option<&OsStr>| v.map(PathBuf::from).filter(|p| p.is_absolute());
    let config = absolute(env_xdg).or_else(|| absolute(home).map(|h| h.join(".config")))?;
    Some(config.join("stalldeck").join("layouts"))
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

fn path(dir: &Path, name: &str) -> Result<PathBuf> {
    if !valid_name(name) {
        bail!("`{name}` is not a layout name: use letters, digits, . _ -");
    }
    Ok(dir.join(format!("{name}.json")))
}

/// Writes `l` as `<dir>/<name>.json`, creating `dir` if needed. The file is written beside
/// its place and then renamed over it, so a crash never leaves half a layout.
pub fn save(dir: &Path, name: &str, l: &Layout) -> Result<PathBuf> {
    let target = path(dir, name)?;
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    let tmp = dir.join(format!("{name}.json.tmp"));
    let json = serde_json::to_string_pretty(l)?;
    std::fs::write(&tmp, json + "\n").with_context(|| format!("cannot write {}", tmp.display()))?;
    std::fs::rename(&tmp, &target).with_context(|| format!("cannot write {}", target.display()))?;
    Ok(target)
}

/// Reads `<dir>/<name>.json`.
pub fn load(dir: &Path, name: &str) -> Result<Layout> {
    let file = path(dir, name)?;
    let text = match std::fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!("no layout named `{name}` in {}", dir.display())
        }
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", file.display())),
    };
    let l: Layout = serde_json::from_str(&text).with_context(|| format!("{} is not a layout", file.display()))?;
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
                },
                SavedPane {
                    kind: "shell".into(),
                    cwd: "/tmp".into(),
                    name: None,
                    session: None,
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
    fn layouts_live_under_the_config_dir() {
        let xdg = OsStr::new("/x/config");
        let home = OsStr::new("/home/u");
        assert_eq!(
            dir(Some(xdg), Some(home)),
            Some(PathBuf::from("/x/config/stalldeck/layouts"))
        );
        assert_eq!(
            dir(None, Some(home)),
            Some(PathBuf::from("/home/u/.config/stalldeck/layouts"))
        );
        assert_eq!(
            dir(Some(OsStr::new("")), Some(home)),
            Some(PathBuf::from("/home/u/.config/stalldeck/layouts")),
            "an empty XDG_CONFIG_HOME is ignored"
        );
        assert_eq!(dir(None, None), None);
    }

    #[test]
    fn save_then_load() {
        let d = scratch();
        let l = sample();
        let file = save(&d, "work", &l).unwrap();
        assert_eq!(file, d.join("work.json"));
        assert!(!d.join("work.json.tmp").exists(), "the temporary file is renamed");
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
}
