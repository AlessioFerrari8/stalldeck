//! Where the programs are. An application that the desktop starts has the desktop's `PATH`, and not what the
//! user's `~/.bashrc` adds to it for their terminals, where some agents are found only through that.

use stalldeck::app::Deck;
use stalldeck::platform;
use stalldeck::pty::Kind;
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::time::Duration;

/// How long the shell is given: one that asks something or starts a lot must not hold up the first pane.
const WITHIN: Duration = Duration::from_secs(5);
/// Stands before and after the answer, as start-up files print things of their own.
const MARK: &str = "=stalldeck-path=";

/// What came of asking the shell.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    Path(String),
    /// It did not say in time.
    Late,
}

/// The `PATH` of the user's terminals, from their login shell. `None` when there is no shell to tell it.
pub fn of_shell() -> Option<Answer> {
    let shell = platform::process_env("SHELL")?.into_string().ok()?;
    let own = std::env::var("PATH").unwrap_or_default();
    Some(match ask(&shell, WITHIN)? {
        Answer::Path(path) => Answer::Path(with(&path, &own)),
        Answer::Late => Answer::Late,
    })
}

fn ask(shell: &str, within: Duration) -> Option<Answer> {
    let mut command = Command::new(shell);
    // `-i`, since that is what reads `~/.bashrc`.
    command.args(["-ilc", &format!("printf '%s%s%s' '{MARK}' \"$PATH\" '{MARK}'")]);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    // Without the terminal that this may have been started from, which an interactive shell would take over.
    let mut child = platform::in_own_session(&mut command).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let (tell, told) = channel();
    let read = move || {
        let (mut said, mut some) = (Vec::new(), [0; 4096]);
        // Not up to the end: something that a start-up file left running can hold it open.
        while let Ok(n @ 1..) = out.read(&mut some) {
            said.extend_from_slice(&some[..n]);
            if let Some(path) = between_marks(&String::from_utf8_lossy(&said)) {
                let _ = tell.send(path);
                return;
            }
        }
    };
    std::thread::Builder::new().name("path".into()).spawn(read).ok()?;
    let answer = match told.recv_timeout(within) {
        Ok(path) => Some(Answer::Path(path)),
        Err(RecvTimeoutError::Timeout) => Some(Answer::Late),
        // It ended without saying.
        Err(RecvTimeoutError::Disconnected) => None,
    };
    // The answer is all it was asked for: one whose start-up or logout files keep it from ending is not waited for.
    let _ = child.kill();
    let _ = child.wait();
    answer
}

/// Says, once, that the shell was too slow, as soon as the deck is attached: attaching takes the daemon's log
/// for the deck's own, and what was noted before is gone with it.
pub fn say_late(late: &mut bool, deck: &mut Deck) {
    if *late && deck.lost.is_none() {
        let why = "the shell did not give its PATH in time: an agent that only its start-up files add is not found";
        deck.note("PATH", why);
        *late = false;
    }
}

fn between_marks(said: &str) -> Option<String> {
    let (_, rest) = said.split_once(MARK)?;
    let (path, _) = rest.split_once(MARK)?;
    (!path.is_empty()).then(|| path.into())
}

/// The folders of `path`, then those of `own` that it lacks.
fn with(path: &str, own: &str) -> String {
    let mut folders: Vec<&str> = path.split(':').collect();
    for folder in own.split(':').filter(|folder| !folder.is_empty()) {
        if !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    folders.join(":")
}

/// Has the panes that `deck` starts look for programs in `path`, and the deck say which agents are there.
pub fn use_in(deck: &mut Deck, path: &str) {
    deck.available = Kind::ALL.map(|kind| kind == Kind::Shell || platform::on_path(&kind.program(), path.as_ref()));
    deck.env.retain(|(name, _)| name != "PATH");
    deck.env.push(("PATH".into(), path.into()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use stalldeck::app::Prefix;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::time::Instant;

    /// A folder with a program in it, gone with the test.
    struct Folder(PathBuf);

    impl Folder {
        fn with(tag: &str, program: &str, body: &str) -> Folder {
            let dir = std::env::temp_dir().join(format!("stalldeck-app-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join(program);
            std::fs::write(&file, body).unwrap();
            std::fs::set_permissions(&file, PermissionsExt::from_mode(0o755)).unwrap();
            Folder(dir)
        }

        fn file(&self, name: &str) -> String {
            self.0.join(name).to_str().unwrap().into()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_answer_is_found_among_what_start_up_files_print() {
        let shell = "#!/bin/sh\necho welcome\nPATH=/from/rc:$PATH\neval \"$2\"\necho bye\n";
        let folder = Folder::with("shell", "sh", shell);
        let Some(Answer::Path(path)) = ask(&folder.file("sh"), Duration::from_secs(10)) else {
            panic!("no answer");
        };
        assert!(path.starts_with("/from/rc:"), "{path}");
        assert_eq!(ask("/no/such/shell", Duration::from_secs(10)), None);
    }

    #[test]
    fn a_shell_that_does_not_answer_is_given_up() {
        let folder = Folder::with("hangs", "sh", "#!/bin/sh\nexec sleep 20\n");
        let from = Instant::now();
        assert_eq!(ask(&folder.file("sh"), Duration::from_millis(100)), Some(Answer::Late));
        assert!(from.elapsed() < Duration::from_secs(10));
        // One that ends without saying it is not late.
        let folder = Folder::with("silent", "sh", "#!/bin/sh\nexit 0\n");
        assert_eq!(ask(&folder.file("sh"), Duration::from_secs(10)), None);
    }

    #[test]
    fn a_late_shell_is_told_of_once_the_deck_is_attached() {
        let mut deck = Deck::new(Prefix(']'), "/".into());
        let mut late = true;
        deck.lose("starting…");
        say_late(&mut late, &mut deck);
        assert!(late && deck.remote.log.is_empty(), "attaching would drop it");
        deck.lost = None;
        say_late(&mut late, &mut deck);
        say_late(&mut late, &mut deck);
        assert_eq!(deck.remote.log.len(), 1);
        assert!(deck.remote.log[0].body.contains("did not give its PATH in time"));
    }

    #[test]
    fn a_shell_that_answers_and_does_not_end_is_not_waited_for() {
        let folder = Folder::with("stays", "sh", "#!/bin/sh\neval \"$2\"\nexec sleep 20\n");
        let from = Instant::now();
        assert!(ask(&folder.file("sh"), Duration::from_secs(10)).is_some());
        assert!(from.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn no_folder_is_lost_and_none_is_twice() {
        assert_eq!(with("/a:/b", "/b:/c::"), "/a:/b:/c");
        assert_eq!(between_marks("x"), None);
        assert_eq!(between_marks(&format!("{MARK}{MARK}")), None);
    }

    #[test]
    fn a_deck_finds_the_agents_of_that_path() {
        let folder = Folder::with("agents", "opencode", "");
        let mut deck = Deck::new(Prefix(']'), "/".into());
        deck.env = vec![("PATH".into(), "/old".into()), ("LANG".into(), "C".into())];
        let path = folder.0.to_str().unwrap();
        use_in(&mut deck, path);
        assert!(deck.available(Kind::Opencode) && deck.available(Kind::Shell));
        assert!(!deck.available(Kind::Claude));
        assert_eq!(
            deck.env,
            [("LANG".into(), "C".into()), ("PATH".into(), path.to_string())]
        );
        assert!(!Path::new(&folder.file("claude")).exists());
    }
}
