//! StallDeck among the applications of the user: an entry and an icon in their own folders, so nothing asks for
//! a password.

use anyhow::{Context, Result};
use stalldeck::platform;
use std::path::{Path, PathBuf};

/// The name of the window too, by which the desktop finds the entry, and with it the icon, of a window.
pub const APP_ID: &str = "stalldeck";
const ICON: &str = include_str!("../stalldeck.svg");

/// Where the icon can be, in the folder `data` for the user's data: among the themed icons, by the name of
/// the window; in stalldeck's own folder when that one cannot be written, as when something once made it for
/// root.
fn icons(data: &Path) -> [PathBuf; 2] {
    [
        data.join(format!("icons/hicolor/scalable/apps/{APP_ID}.svg")),
        data.join(format!("{APP_ID}/{APP_ID}.svg")),
    ]
}

fn entry_file(data: &Path) -> PathBuf {
    data.join(format!("applications/{APP_ID}.desktop"))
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

/// Writes the icon and the entry that names it, and returns where they are, the entry first.
fn add(data: &Path, exe: &Path) -> Result<[PathBuf; 2]> {
    let [themed, own] = icons(data);
    let (icon, named) = match write(&themed, ICON) {
        Ok(()) => (themed, APP_ID.into()),
        Err(_) => {
            write(&own, ICON)?;
            // Found by its path, then.
            let path = own.to_str().context("your data folder has a name that is not UTF-8")?;
            let named = path.replace('\\', "\\\\");
            (own, named)
        }
    };
    let file = entry_file(data);
    write(&file, &entry(exe, &named)?)?;
    Ok([file, icon])
}

fn write(file: &Path, content: &str) -> Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot make {}", dir.display()))?;
    }
    std::fs::write(file, content).with_context(|| format!("cannot write {}", file.display()))
}

/// Removes what is there of them, and returns that.
fn remove(data: &Path) -> Result<Vec<PathBuf>> {
    use std::io::ErrorKind;
    let mut removed = Vec::new();
    for file in std::iter::once(entry_file(data)).chain(icons(data)) {
        match std::fs::remove_file(&file) {
            Ok(()) => removed.push(file),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {}
            Err(e) => return Err(e).with_context(|| format!("cannot remove {}", file.display())),
        }
    }
    // Stalldeck's folder goes only when nothing else is in it.
    let _ = std::fs::remove_dir(data.join(APP_ID));
    Ok(removed)
}

fn entry(exe: &Path, icon: &str) -> Result<String> {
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
         Icon={icon}\n\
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
    fn an_icon_folder_that_cannot_be_written_is_gone_round() {
        let data = std::env::temp_dir().join(format!("stalldeck-app-noicons-{}", std::process::id()));
        std::fs::create_dir_all(&data).unwrap();
        // A file where a folder should be: nothing can be made under it, whoever runs this.
        std::fs::write(data.join("icons"), "").unwrap();
        let [entry, icon] = add(&data, Path::new("/opt/stalldeck-app")).unwrap();
        assert_eq!(icon, data.join("stalldeck/stalldeck.svg"));
        let text = std::fs::read_to_string(&entry).unwrap();
        assert!(text.contains(&format!("\nIcon={}\n", icon.display())), "{text}");
        assert_eq!(remove(&data).unwrap(), [entry.clone(), icon.clone()]);
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn a_path_is_one_word_of_the_command() {
        assert_eq!(quoted("/a b/c"), "\"/a b/c\"");
        assert_eq!(quoted("/50%"), "\"/50%%\"");
        assert_eq!(quoted("/a$b"), "\"/a\\\\$b\"");
    }
}
