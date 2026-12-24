//! StallDeck among the applications of the user: an entry and an icon in their own folders, so nothing asks for
//! a password.

use anyhow::{Context, Result};
use stalldeck::platform;
use std::path::{Path, PathBuf};

/// The name of the window too, by which the desktop finds the entry, and with it the icon, of a window.
pub const APP_ID: &str = "stalldeck";
const ICON: &str = include_str!("../stalldeck.svg");

/// The two files in the folder `data` for the user's data.
fn files(data: &Path) -> [PathBuf; 2] {
    [
        data.join(format!("applications/{APP_ID}.desktop")),
        data.join(format!("icons/hicolor/scalable/apps/{APP_ID}.svg")),
    ]
}

/// Puts StallDeck among the applications, or takes it away.
pub fn run(install: bool) -> Result<()> {
    let data = platform::process_env("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute());
    let home = || platform::home_dir(&platform::process_env).map(|home| home.join(".local/share"));
    let data = data
        .or_else(home)
        .context("cannot tell where your applications are: HOME is not set")?;
    if install {
        let exe = std::env::current_exe().context("cannot find where this program is")?;
        for file in add(&data, &exe)? {
            println!("wrote {}", file.display());
        }
        println!("StallDeck is among your applications now");
    } else {
        for file in remove(&data)? {
            println!("removed {}", file.display());
        }
    }
    Ok(())
}

fn add(data: &Path, exe: &Path) -> Result<[PathBuf; 2]> {
    let files = files(data);
    for (file, content) in files.iter().zip([entry(exe)?, ICON.into()]) {
        let dir = file.parent().unwrap_or(data);
        std::fs::create_dir_all(dir).with_context(|| format!("cannot make {}", dir.display()))?;
        std::fs::write(file, content).with_context(|| format!("cannot write {}", file.display()))?;
    }
    Ok(files)
}

/// Removes what is there of the two, and returns that.
fn remove(data: &Path) -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    for file in files(data) {
        match std::fs::remove_file(&file) {
            Ok(()) => removed.push(file),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("cannot remove {}", file.display())),
        }
    }
    Ok(removed)
}

fn entry(exe: &Path) -> Result<String> {
    let exe = exe
        .to_str()
        .context("this program is in a folder whose name is not UTF-8")?;
    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=StallDeck\n\
         GenericName=AI agent deck\n\
         Comment=Run several AI coding agents side by side\n\
         Exec={}\n\
         Icon={APP_ID}\n\
         Terminal=false\n\
         Categories=Development;\n\
         Keywords=claude;opencode;agy;codex;gemini;terminal;agents;\n\
         StartupNotify=true\n\
         StartupWMClass={APP_ID}\n",
        quoted(exe)
    ))
}

/// A path as one word of `Exec`, by the rules of desktop entries: escaped once for the quotes and once more for
/// the file, and with `%`, which stands for arguments, doubled.
fn quoted(path: &str) -> String {
    let mut out = String::from("\"");
    for c in path.chars() {
        match c {
            '\\' => out.push_str("\\\\\\\\"),
            '"' | '`' | '$' => out.extend(["\\\\", c.encode_utf8(&mut [0; 4])]),
            '%' => out.push_str("%%"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_installed_can_be_taken_away() {
        let data = std::env::temp_dir().join(format!("stalldeck-app-install-{}", std::process::id()));
        let [entry, icon] = add(&data, Path::new("/opt/my apps/stalldeck-app")).unwrap();
        let text = std::fs::read_to_string(&entry).unwrap();
        assert!(entry.ends_with("applications/stalldeck.desktop"));
        assert!(text.contains("\nExec=\"/opt/my apps/stalldeck-app\"\n"), "{text}");
        assert!(text.contains("\nIcon=stalldeck\n") && text.contains("\nTerminal=false\n"));
        assert!(std::fs::read_to_string(&icon).unwrap().starts_with("<svg"));
        // Again, as after an update.
        add(&data, Path::new("/opt/stalldeck-app")).unwrap();
        assert_eq!(remove(&data).unwrap(), [entry.clone(), icon.clone()]);
        assert!(!entry.exists() && !icon.exists());
        assert!(remove(&data).unwrap().is_empty(), "nothing is left to remove");
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn a_path_is_one_word_of_the_command() {
        assert_eq!(quoted("/a b/c"), "\"/a b/c\"");
        assert_eq!(quoted("/50%"), "\"/50%%\"");
        assert_eq!(quoted("/a$b"), "\"/a\\\\$b\"");
    }
}
