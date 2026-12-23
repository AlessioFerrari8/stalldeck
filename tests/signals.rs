#![cfg(unix)]
//! How the deck ends, with the real binary on a terminal: a signal or a terminal that goes away must hand
//! the terminal back, not only a normal end, and none of them may touch the panes, which are the daemon's.

mod common;

use common::{OnTerminal, Scene, cpu_time, has, is_alive, wait_for};
use stalldeck::proto::DaemonMsg;
use std::process::Command;
use std::time::Duration;

const BRACKETED_PASTE_OFF: &[u8] = b"\x1b[?2004l";
const MOUSE_OFF: &[u8] = b"\x1b[?1000l";
const ALTERNATE_SCREEN: &[u8] = b"\x1b[?1049h";
const MAIN_SCREEN: &[u8] = b"\x1b[?1049l";
/// Ctrl-], the prefix.
const PREFIX: &str = "\x1d";

/// Runs the deck, sends it `signal` once it has drawn a frame and returns what it printed.
fn printed_until_killed_by(signal: &str, env: &[(&str, &str)]) -> Vec<u8> {
    let scene = Scene::new("sig");
    let mut cmd = scene.deck(&[]);
    for (name, value) in env {
        cmd.env(name, value);
    }
    let mut deck = scene.on_a_terminal(cmd);
    let sent = Command::new("kill")
        .args([format!("-{signal}"), deck.pid().to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
    deck.ends();
    deck.printed()
}

fn assert_restored(out: &[u8], after: &str) {
    let text = String::from_utf8_lossy(out);
    for (what, code) in [
        ("bracketed paste", BRACKETED_PASTE_OFF),
        ("mouse reporting", MOUSE_OFF),
        ("alternate screen", MAIN_SCREEN),
    ] {
        assert!(has(out, code), "{what} left on after {after}: {text:?}");
    }
}

#[test]
fn sigterm_restores_the_terminal() {
    assert_restored(&printed_until_killed_by("TERM", &[]), "TERM");
}

#[test]
fn sighup_restores_the_terminal() {
    assert_restored(&printed_until_killed_by("HUP", &[]), "HUP");
}

#[test]
fn sigint_restores_the_terminal() {
    assert_restored(&printed_until_killed_by("INT", &[]), "INT");
}

/// With colours switched off by crossterm, a colour change would still print an empty SGR
/// (`ESC [ m`), which resets every attribute, so the reverse-video chips of the mono theme
/// would lose their reverse.
#[test]
fn no_color_keeps_reverse_video() {
    let out = printed_until_killed_by("TERM", &[("NO_COLOR", "1")]);
    assert_restored(&out, "TERM");
    let text = String::from_utf8_lossy(&out);
    assert!(has(&out, b"\x1b[7m"), "no reverse video: {text:?}");
    assert!(!has(&out, b"\x1b[m"), "an empty SGR resets the attributes: {text:?}");
    assert!(!has(&out, b"\x1b[;m"), "an empty SGR resets the attributes: {text:?}");
}

/// Starts a deck with one shell, and returns when the shell has printed `word`.
fn deck_with_a_shell(scene: &Scene, word: &str) -> OnTerminal {
    // Polls once. What a poll costs is `daemon_idle.rs`'s to measure, and here it would only be in the way.
    let mut deck = scene.on_a_terminal(scene.deck(&["shell", "--interval", "3600000"]));
    // The command line shows `$((`; only the shell's answer has the number.
    deck.types(&format!("echo {word}$((6*7))\r"));
    wait_for("the shell's answer", || deck.shows(&format!("{word}42")));
    deck
}

/// The terminal goes away under the deck (a closed window, `tmux kill-server`): the deck must
/// end instead of spinning, and the `last` layout has the panes it had.
#[test]
fn a_closed_terminal_ends_the_deck() {
    let scene = Scene::new("sig-hangup");
    let mut deck = deck_with_a_shell(&scene, "up");
    deck.close();
    deck.ends();
    let last = scene.path("config").join("stalldeck/layouts/last.json");
    wait_for("the last layout", || last.is_file());
}

/// v2 left a shell behind that spun without its terminal. Now the shell is meant to stay, in a daemon that
/// does nothing while nobody looks.
#[test]
fn closing_the_client_terminal_keeps_the_panes() {
    let scene = Scene::new("sig-keeps");
    let mut deck = deck_with_a_shell(&scene, "kept");
    let mut client = scene.attach();
    let daemon = client.pid;
    let shell = client.until("the panes", |msg| match msg {
        DaemonMsg::Panes(panes) => panes.first().map(|p| p.pid.unwrap()),
        _ => None,
    });
    drop(client);
    deck.close();
    deck.ends();

    if let Some(before) = cpu_time(daemon) {
        // Not a wait: this is how long it is watched.
        std::thread::sleep(Duration::from_secs(2));
        let used = cpu_time(daemon).unwrap() - before;
        assert!(used < Duration::from_millis(100), "the daemon used {used:?} in 2 s");
    }
    assert!(is_alive(daemon) && is_alive(shell));
    let next = scene.on_a_terminal(scene.deck(&[]));
    wait_for("the shell's screen", || next.shows("kept42"));
}

/// A resize wakes the deck with a signal while crossterm also learns of it. If crossterm is
/// left to find the resize together with the next keys, it reports the resize and loses the
/// keys' wake-up: they stay unread until another key comes, and the loop spins meanwhile.
#[test]
fn keys_typed_after_a_resize_reach_the_pane() {
    let scene = Scene::new("sig-resize");
    let mut deck = deck_with_a_shell(&scene, "ready");
    for round in 1..=3u16 {
        deck.resize(30, 100 + round);
        // The keys are to come when the deck has settled into waiting for them again, which nothing shows.
        std::thread::sleep(Duration::from_millis(300));
        deck.types(&format!("echo RR$((6*7)){round}\r"));
        wait_for(&format!("the keys after resize {round}"), || {
            deck.shows(&format!("RR42{round}"))
        });
    }
}

/// The daemon alone keeps `last`. A client that wrote it on leaving could do so while another one's layout is
/// still loading, and leave half a deck there.
#[test]
fn a_client_that_leaves_does_not_write_the_last_layout() {
    for (how, keys) in [
        ("d", format!("{PREFIX}d")),
        ("q", format!("{PREFIX}q")),
        ("a signal", String::new()),
    ] {
        let scene = Scene::new("sig-last");
        let mut deck = deck_with_a_shell(&scene, "here");
        let last = scene.path("config").join("stalldeck/layouts/last.json");
        wait_for("the daemon to write it", || last.is_file());
        std::fs::remove_file(&last).unwrap();
        if keys.is_empty() {
            let sent = Command::new("kill").arg(deck.pid().to_string()).status().unwrap();
            assert!(sent.success());
        } else {
            deck.types(&keys);
        }
        deck.ends();
        // Whatever the client had asked of it before it left has been done by the time this is answered.
        assert_eq!(scene.run(&["ls"]).code, Some(0));
        assert!(!last.exists(), "written after {how}");
    }
}

/// The daemon opens the pane while the user types on, as they could when the deck did it by itself.
#[test]
fn what_is_typed_right_after_a_new_pane_goes_to_it() {
    let scene = Scene::new("sig-ahead");
    let mut deck = deck_with_a_shell(&scene, "old");
    deck.types("WHERE=first\r");
    deck.types(&format!("{PREFIX}ns\recho ${{WHERE:-new}}$((6*7))\r"));
    wait_for("an answer", || deck.shows("new42") || deck.shows("first42"));
    assert!(deck.shows("new42"), "it went to the pane that was focused before");
}

#[test]
fn leaving_with_d_says_what_goes_on() {
    let scene = Scene::new("sig-leave");
    let mut deck = deck_with_a_shell(&scene, "stays");
    deck.types(&format!("{PREFIX}d"));
    assert_eq!(deck.ends(), 0);
    let out = deck.printed();
    assert_restored(&out, "d");
    let text = String::from_utf8_lossy(&out).into_owned();
    let (_, after) = text.rsplit_once("\x1b[?1049l").unwrap();
    assert!(after.contains("detached · 1 agent running"), "{after:?}");
    assert!(!after.contains("cost by session"), "only with --summary: {after:?}");

    // Nothing runs, nothing to say of it.
    let empty = Scene::new("sig-leave-empty");
    let mut deck = empty.on_a_terminal(empty.deck(&[]));
    deck.types(&format!("{PREFIX}q"));
    assert_eq!(deck.ends(), 0);
    assert!(deck.shows("detached\r\n"));
}

/// The variables of the client that opens a pane count, not those the daemon happens to have been started
/// with. How a client draws is its own affair.
#[test]
fn a_pane_has_the_environment_of_the_client_that_opened_it() {
    let scene = Scene::new("sig-env");
    let mut cmd = scene.deck(&["shell"]);
    cmd.env("VIRTUAL_ENV", "/first");
    let first = scene.on_a_terminal(cmd);
    let mut cmd = scene.deck(&["shell", "--color", "16"]);
    cmd.env("VIRTUAL_ENV", "/second");
    cmd.env("NO_COLOR", "1");
    let mut second = scene.on_a_terminal(cmd);
    second.types("echo \"<$VIRTUAL_ENV|$NO_COLOR>\"\r");
    wait_for("the second client's variable", || second.shows("</second|>"));
    assert!(has(&second.printed(), b"\x1b[7m"), "the mono theme is this client's");
    // The first one draws on in colour, with the new pane's tab beside its own.
    wait_for("the second pane", || first.shows("2 shell"));
    assert!(has(&first.printed(), b"\x1b[38;5;"), "256 colours, out of its TERM");
    assert!(!has(&first.printed(), b"\x1b[7m"));
}

#[test]
fn a_variable_that_cannot_be_sent_is_named_and_not_shown() {
    let scene = Scene::new("sig-long");
    let mut cmd = scene.deck(&[]);
    cmd.env("VIRTUAL_ENV", "s3cret".repeat(11_000));
    let deck = scene.on_a_terminal(cmd);
    let printed = String::from_utf8_lossy(&deck.printed()).into_owned();
    let (before, _) = printed.split_once("\x1b[?1049h").unwrap();
    assert!(before.contains("too long: VIRTUAL_ENV"), "{before:?}");
    assert!(!printed.contains("s3cret"));
}

/// Nothing is drawn over it, and the daemon that was started for it goes.
#[test]
fn a_layout_that_is_not_there_is_a_plain_error() {
    let scene = Scene::new("sig-layout");
    let mut deck = OnTerminal::start(scene.deck(&["-l", "nope"]));
    assert_eq!(deck.ends(), 1);
    let printed = deck.printed();
    let text = String::from_utf8_lossy(&printed);
    assert!(text.contains("nope"), "{text:?}");
    assert!(!has(&printed, ALTERNATE_SCREEN), "{text:?}");
    wait_for("the daemon to go", || !scene.socket().exists());
}

#[test]
fn r_attaches_to_a_new_daemon_when_the_first_is_gone() {
    let scene = Scene::new("sig-again");
    let mut deck = deck_with_a_shell(&scene, "first");
    let ended = scene.run(&["kill-server", "--yes"]);
    assert_eq!(ended.code, Some(0), "{ended:?}");
    wait_for("the footer", || deck.shows("reconnect"));
    deck.types("xr");
    wait_for("a new daemon", || scene.socket().exists());
    // An empty deck says how to start.
    wait_for("the empty deck", || deck.shows("Several"));
    deck.types(&format!("{PREFIX}q"));
    assert_eq!(deck.ends(), 0);
}
