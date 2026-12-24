#![cfg(unix)]
//! How the deck ends, with the real binary on a terminal: a signal or a terminal that goes away must hand
//! the terminal back, not only a normal end, and none of them may touch the panes, which are the daemon's.

mod common;

use chrono::DateTime;
use common::{OnTerminal, SOON, Scene, cpu_time, has, is_alive, wait_for, write_program};
use stalldeck::proto::{
    ClientMsg, DaemonMsg, FRAME_MAX, HandshakeAnswer, LedgerView, LimitsView, LogEntryView, PRE_WELCOME_MAX,
    PROTO_MAJOR, PROTO_MINOR, PaneMeta, Request, StatsView, UiState, WireKind, WireLevel, decode, read_frame,
    write_frame,
};
use stalldeck::transport::{Conn, Listener};
use std::path::Path;
use std::process::Command;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

const BRACKETED_PASTE_OFF: &[u8] = b"\x1b[?2004l";
const MOUSE_OFF: &[u8] = b"\x1b[?1000l";
const FOCUS_REPORTS_OFF: &[u8] = b"\x1b[?1004l";
/// The kitty keyboard flags the deck asks of its terminal (disambiguate, shifted keys), and their end.
const KEYBOARD_ASKED: &[u8] = b"\x1b[>5u";
const KEYBOARD_GIVEN_BACK: &[u8] = b"\x1b[<1u";
const ALTERNATE_SCREEN: &[u8] = b"\x1b[?1049h";
const MAIN_SCREEN: &[u8] = b"\x1b[?1049l";
/// Ctrl-], the prefix.
const PREFIX: &str = "\x1d";

fn send_signal(signal: &str, pid: u32) {
    let sent = Command::new("kill")
        .args([format!("-{signal}"), pid.to_string()])
        .status()
        .unwrap();
    assert!(sent.success());
}

/// Holds the daemon still until it goes, so that the daemon is behind with all that is sent meanwhile.
struct Stopped(u32);

impl Stopped {
    fn new(daemon: u32) -> Stopped {
        send_signal("STOP", daemon);
        Stopped(daemon)
    }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        // Not `send_signal`: this runs also while a failed test unwinds, and is not to panic then.
        let _ = Command::new("kill").args(["-CONT", &self.0.to_string()]).status();
    }
}

/// Runs the deck, sends it `signal` once it has drawn a frame and returns what it printed.
fn printed_until_killed_by(signal: &str, env: &[(&str, &str)]) -> Vec<u8> {
    let scene = Scene::new("sig");
    let mut cmd = scene.deck(&[]);
    for (name, value) in env {
        cmd.env(name, value);
    }
    let mut deck = scene.on_a_terminal(cmd);
    send_signal(signal, deck.pid());
    deck.ends();
    deck.printed()
}

fn assert_restored(out: &[u8], after: &str) {
    let text = String::from_utf8_lossy(out);
    for (what, code) in [
        ("bracketed paste", BRACKETED_PASTE_OFF),
        ("mouse reporting", MOUSE_OFF),
        ("focus reporting", FOCUS_REPORTS_OFF),
        ("the keyboard protocol", KEYBOARD_GIVEN_BACK),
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
/// (`ESC [ m`), which resets every attribute, so the bold names of the mono theme would not
/// be bold.
#[test]
fn no_color_keeps_bold() {
    let out = printed_until_killed_by("TERM", &[("NO_COLOR", "1")]);
    assert_restored(&out, "TERM");
    let text = String::from_utf8_lossy(&out);
    assert!(has(&out, b"\x1b[1m"), "nothing is bold: {text:?}");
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

/// A terminal that knows the kitty keyboard protocol (kitty, foot, WezTerm, Ghostty, Alacritty) then tells
/// Shift+Enter from Enter, and the deck types it as a new line; so is a chord that comes in that form.
#[test]
fn shift_enter_of_a_terminal_that_tells_it_is_a_new_line_in_the_pane() {
    let scene = Scene::new("sig-kitty");
    let mut deck = deck_with_a_shell(&scene, "ask");
    assert!(has(&deck.printed(), KEYBOARD_ASKED), "the deck did not ask");
    deck.types("stty raw -echo; echo go$((6*7)); head -c 1 | od -An -tx1; stty sane\r");
    wait_for("the program to read", || deck.shows("go42"));
    deck.types("\x1b[13;2u");
    wait_for("a line feed", || deck.shows("0a"));
    // Alt+H as such a terminal sends it.
    deck.types("\x1b[104;3u");
    wait_for("the help", || deck.shows("One chord"));
}

/// A terminal without that protocol sends Ctrl+\\, Ctrl+^ and Ctrl+_ as the bytes 0x1c, 0x1e and 0x1f, which
/// crossterm calls Ctrl+4, 6 and 7. A program that asked the deck for the protocol is told the keys that were
/// pressed, not those digits.
#[test]
fn the_control_bytes_of_a_terminal_without_the_protocol_keep_their_keys() {
    let scene = Scene::new("sig-legacy");
    let mut deck = deck_with_a_shell(&scene, "ask");
    deck.types("printf '\\033[>1u'; stty raw -echo; echo go$((6*7)); head -c 21 | cat -v; stty sane\r");
    wait_for("the program to read", || deck.shows("go42"));
    deck.types("\x1c\x1e\x1f");
    wait_for("the three keys", || deck.on_screen("^[[92;5u^[[94;5u^[[95;5u"));
}

/// Where `text` starts on the screen, as the terminal numbers columns and rows: from 1.
fn place_of(deck: &OnTerminal, text: &str) -> (usize, usize) {
    let rows = deck.screen();
    let found = rows.iter().enumerate().find_map(|(row, line)| {
        let at = line.find(text)?;
        Some((line[..at].chars().count() + 1, row + 1))
    });
    found.unwrap_or_else(|| panic!("{text} is not on screen: {rows:#?}"))
}

/// A drag with the mouse, as a terminal tells of it, copies what it goes over: to the terminal with OSC 52,
/// and on a Wayland session to `wl-copy` as well. Without `--osc52`, which is about programs.
#[test]
fn what_the_mouse_drags_over_reaches_the_clipboard() {
    let scene = Scene::new("sig-drag");
    let bin = scene.path("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // A stand-in that only writes down what it was given: the clipboard of the session is never touched.
    write_program(&bin.join("wl-copy"), "cat > \"$0.text\"\n");
    let mut cmd = scene.deck(&["shell", "--interval", "3600000"]);
    cmd.env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
    cmd.env("WAYLAND_DISPLAY", "stalldeck-test-none");
    for name in ["SSH_CONNECTION", "SSH_TTY", "VTE_VERSION"] {
        cmd.env_remove(name);
    }
    let mut deck = scene.on_a_terminal(cmd);
    deck.types("echo drag$((6*7))me\r");
    wait_for("the shell's answer", || deck.on_screen("drag42me"));
    let (col, row) = place_of(&deck, "drag42me");
    let last = col + "drag42me".len() - 1;
    deck.types(&format!(
        "\x1b[<0;{col};{row}M\x1b[<32;{last};{row}M\x1b[<0;{last};{row}m"
    ));
    let given = bin.join("wl-copy.text");
    wait_for("wl-copy to have the text", || {
        std::fs::read_to_string(&given).is_ok_and(|text| text == "drag42me")
    });
    wait_for("the terminal to be asked", || deck.shows("\x1b]52;c;ZHJhZzQybWU=\x07"));
    wait_for("the footer to say so", || deck.on_screen("copied 8 characters"));
}

/// GNOME's terminals ignore OSC 52. With nothing else to take the text, the deck says so instead of
/// claiming a copy.
#[test]
fn a_terminal_that_ignores_the_copy_is_told_of() {
    let scene = Scene::new("sig-vte");
    let mut cmd = scene.deck(&["shell", "--interval", "3600000"]);
    cmd.env("VTE_VERSION", "8003");
    for name in ["WAYLAND_DISPLAY", "SSH_CONNECTION", "SSH_TTY"] {
        cmd.env_remove(name);
    }
    let mut deck = scene.on_a_terminal(cmd);
    deck.types("echo keys$((6*7))me\r");
    wait_for("the shell's answer", || deck.on_screen("keys42me"));
    // Copy mode with the keys: up to the answer, and its line.
    deck.types(&format!("{PREFIX}vky"));
    wait_for("the warning", || {
        deck.on_screen("not copied: this terminal ignores OSC 52")
    });
    assert!(deck.shows("\x1b]52;c;a2V5czQybWU=\x07"), "asked all the same");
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
            send_signal("TERM", deck.pid());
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
    typed_ahead(None);
}

/// However long that takes.
#[test]
fn what_is_typed_while_the_daemon_stands_still_goes_to_the_new_pane() {
    typed_ahead(Some(Duration::from_secs(3)));
}

/// Types a command right after a new pane was asked for, from a daemon that stands still for `pause`.
fn typed_ahead(pause: Option<Duration>) {
    let scene = Scene::new("sig-ahead");
    let mut deck = deck_with_a_shell(&scene, "old");
    deck.types("WHERE=first\r");
    let daemon = scene.attach().pid;
    if pause.is_some() {
        send_signal("STOP", daemon);
    }
    deck.types(&format!("{PREFIX}ns\recho ${{WHERE:-new}}$((6*7))\r"));
    if let Some(pause) = pause {
        std::thread::sleep(pause);
        send_signal("CONT", daemon);
    }
    wait_for("an answer", || deck.shows("new42") || deck.shows("first42"));
    assert!(deck.shows("new42"), "it went to the pane that was focused before");
}

/// The names of the panes, and which of them the last view that the daemon was told has the focus on.
fn panes_and_focus(scene: &Scene) -> (Vec<String>, Option<String>) {
    let mut client = scene.attach();
    let ui = view_of(&mut client);
    let panes = client.until("the panes", |msg| match msg {
        DaemonMsg::Panes(panes) => Some(panes.clone()),
        _ => None,
    });
    let focused = panes.iter().find(|p| Some(p.id) == ui.focus);
    let name = |p: &stalldeck::proto::PaneMeta| p.name.clone().unwrap_or_default();
    (panes.iter().map(name).collect(), focused.map(name))
}

/// The view a client that attaches starts from.
fn view_of(client: &mut common::Client) -> UiState {
    client.until("the saved view", |msg| match msg {
        DaemonMsg::Attached { ui, .. } => Some(*ui),
        _ => None,
    })
}

#[test]
fn the_panes_asked_for_at_the_start_open_and_the_first_has_the_focus() {
    let scene = Scene::new("sig-specs");
    let specs = ["shell:/no/such/folder=bad", "shell=one", "shell=two"];
    let deck = scene.on_a_terminal(scene.deck(&specs));
    assert!(deck.shows("/no/such/folder is not a directory"), "the refusal is told");
    let focused = |name: &str| Some(name.to_string());
    let mut found = panes_and_focus(&scene);
    wait_for("the view", || {
        found = panes_and_focus(&scene);
        found.1.is_some()
    });
    assert_eq!(found, (vec!["one".into(), "two".into()], focused("one")));

    // The panes of a layout come first, and its focus stays.
    let mut client = scene.attach();
    let last = client.until("the panes", |msg| match msg {
        DaemonMsg::Panes(panes) => panes.last().map(|p| p.id),
        _ => None,
    });
    client.show(last);
    client.ask(Request::SaveLayout { name: "work".into() }).unwrap();
    drop(client);
    drop(deck);
    assert_eq!(scene.run(&["kill-server", "--yes"]).code, Some(0));
    let deck = scene.on_a_terminal(scene.deck(&["-l", "work", "shell:/no/such/folder", "shell=three"]));
    assert!(deck.shows("/no/such/folder is not a directory"));
    let names = ["one", "two", "three"].map(String::from).to_vec();
    wait_for("the view of the layout", || {
        found = panes_and_focus(&scene);
        found.1.is_some()
    });
    assert_eq!(found, (names, focused("two")));
}

/// Its program sees the size at once, and need not draw everything a second time.
#[test]
fn the_first_pane_starts_with_the_size_it_is_drawn_with() {
    let scene = Scene::new("sig-size");
    let (shell, size) = (scene.path("shell"), scene.path("size"));
    write_program(&shell, &format!("stty size >> '{}'\nexec /bin/sh\n", size.display()));
    let mut cmd = scene.deck(&["shell"]);
    cmd.env("SHELL", &shell);
    let _deck = scene.on_a_terminal(cmd);
    let mut client = scene.attach();
    let drawn = client.until("the size it is drawn with", |msg| match msg {
        DaemonMsg::Panes(panes) => panes.first().map(|p| format!("{} {}\n", p.rows, p.cols)),
        _ => None,
    });
    wait_for("the program to look", || {
        std::fs::read_to_string(&size).is_ok_and(|s| !s.is_empty())
    });
    assert_eq!(std::fs::read_to_string(&size).unwrap(), drawn);
    assert_ne!(drawn, "24 80\n", "the size nobody has given it");
}

/// A daemon that never answers. Says when a client has come.
fn silent_daemon(scene: &Scene) -> Receiver<()> {
    let listener = Listener::bind(scene.socket()).unwrap();
    let (tell, came) = channel();
    std::thread::spawn(move || {
        let conn = listener.accept().unwrap();
        read_frame(&conn, PRE_WELCOME_MAX).unwrap();
        tell.send(()).unwrap();
        let _ = read_frame(&conn, PRE_WELCOME_MAX);
    });
    came
}

/// What was printed once the terminal was as before.
fn after_the_screen(deck: &OnTerminal) -> String {
    let printed = String::from_utf8_lossy(&deck.printed()).into_owned();
    let (_, after) = printed.rsplit_once("\x1b[?1049l").unwrap();
    after.to_string()
}

/// Ends the daemon of `deck` with `kill-server`, and returns when the deck knows and the daemon is gone.
fn loses_its_daemon(scene: &Scene, deck: &OnTerminal) {
    assert_eq!(scene.run(&["kill-server", "--yes"]).code, Some(0));
    wait_for("the footer", || deck.on_screen("r reconnect"));
    wait_for("the daemon to go", || !scene.socket().exists());
}

/// The deck can be left as it can when it does nothing: `leave` is given its process. Why the first daemon went
/// is its last word, since there is no other one that it could be detached from.
fn leaves_while_it_reconnects(tag: &str, how: &str, leave: impl FnOnce(&mut OnTerminal)) {
    let scene = Scene::new(tag);
    let mut deck = scene.on_a_terminal(scene.deck(&[]));
    loses_its_daemon(&scene, &deck);
    let came = silent_daemon(&scene);
    deck.types("r");
    came.recv_timeout(SOON).unwrap();
    let from = Instant::now();
    leave(&mut deck);
    assert_eq!(deck.ends(), 0);
    // It would wait for an answer for five.
    assert!(from.elapsed() < Duration::from_secs(4), "{:?}", from.elapsed());
    assert_restored(&deck.printed(), how);
    let after = after_the_screen(&deck);
    assert!(after.contains("stalldeck: the daemon was told to end"), "{after:?}");
    assert!(!after.contains("detached"), "{after:?}");
}

#[test]
fn a_signal_ends_a_deck_that_reconnects_to_a_silent_daemon() {
    leaves_while_it_reconnects("sig-silent-again", "TERM", |deck| send_signal("TERM", deck.pid()));
}

#[test]
fn q_ends_a_deck_that_reconnects_to_a_silent_daemon() {
    leaves_while_it_reconnects("sig-silent-q", "q", |deck| deck.types("xq"));
}

/// It is typed for a deck that has no pane yet, and by who sees none: a second `r` is the first that comes to mind.
#[test]
fn what_is_typed_while_the_deck_reconnects_goes_to_no_pane() {
    let scene = Scene::new("sig-again-typed");
    let mut deck = scene.on_a_terminal(scene.deck(&[]));
    loses_its_daemon(&scene, &deck);
    let _daemon = scene.start(&[]);
    let mut client = scene.attach();
    let pane = client.open(&[]);
    client.show(pane);
    deck.types("rr\recho LEAK$((6*7))\r\x1b[200~echo PASTE$((6*7))\r\x1b[201~");
    wait_for("the pane", || deck.on_screen("Alt+Q"));
    deck.types("echo then$((6*7))\r");
    client.picture_until(pane, "what is typed after that", |rows| {
        assert!(
            !rows.iter().any(|row| row.contains("LEAK") || row.contains("PASTE")),
            "{rows:?}"
        );
        rows.iter().any(|row| row.contains("then42"))
    });
}

/// A deck lives longer than the program it was started with, after an update for example.
#[test]
fn r_starts_a_daemon_with_the_program_that_is_there_now() {
    let scene = Scene::new("sig-again-new");
    let program = scene.path("stalldeck");
    // Not written by this process: a program that another test starts meanwhile would have it open for a moment,
    // and what is open for writing cannot be run.
    let copy = |to: &Path| {
        let copied = Command::new("cp")
            .arg(env!("CARGO_BIN_EXE_stalldeck"))
            .arg(to)
            .status()
            .unwrap();
        assert!(copied.success());
    };
    copy(&program);
    let mut cmd = scene.deck(&[]);
    cmd.get_argv_mut()[0] = program.clone().into();
    let mut deck = scene.on_a_terminal(cmd);

    let new = scene.path("new");
    copy(&new);
    std::fs::rename(&new, &program).unwrap();
    loses_its_daemon(&scene, &deck);
    deck.types("r");
    wait_for("the new daemon's deck", || deck.on_screen("Alt+Q"));

    std::fs::remove_file(&program).unwrap();
    loses_its_daemon(&scene, &deck);
    deck.types("r");
    wait_for("what to do", || {
        deck.on_screen("q quit   quit and start stalldeck again: its program was moved")
    });
}

/// It is not asked for the second pane, and the deck does not show itself as if there were one.
#[test]
fn a_daemon_that_opens_no_pane_is_an_error() {
    let scene = Scene::new("sig-mute");
    let asked = scripted_daemon(&scene, vec![]);
    let mut deck = OnTerminal::start(scene.deck(&["shell", "shell"]));
    assert_eq!(deck.ends(), 1);
    assert!(deck.shows("does not answer") && !has(&deck.printed(), ALTERNATE_SCREEN));
    let requests = asked.iter().filter(|msg| matches!(msg, ClientMsg::Req { .. }));
    assert_eq!(requests.count(), 1);
}

/// The daemon is there and says nothing. Nothing is on the screen yet that would have to be put back.
#[test]
fn ctrl_c_ends_a_deck_that_waits_for_a_silent_daemon() {
    let scene = Scene::new("sig-silent");
    let came = silent_daemon(&scene);
    let mut deck = OnTerminal::start(scene.deck(&["shell"]));
    came.recv_timeout(SOON).unwrap();
    let from = Instant::now();
    deck.types("\x03");
    assert_ne!(deck.ends(), 0);
    // It would wait for an answer for five.
    assert!(from.elapsed() < Duration::from_secs(4), "{:?}", from.elapsed());
    assert!(!deck.shows("does not answer") && !has(&deck.printed(), ALTERNATE_SCREEN));
}

/// What is set right before leaving counts too, though no frame has shown it.
#[test]
fn leaving_tells_the_daemon_the_last_view() {
    let scene = Scene::new("sig-view");
    let mut deck = deck_with_a_shell(&scene, "seen");
    deck.types(&format!("{PREFIX}s{PREFIX}z{PREFIX}d"));
    deck.ends();
    let ui = view_of(&mut scene.attach());
    assert_eq!((ui.grid, ui.sidebar), (true, false));
}

/// Welcomes a client that comes, and tells it what a daemon with `panes` tells first.
fn welcomed(listener: &Listener, panes: Vec<PaneMeta>) -> Conn {
    let conn = listener.accept().unwrap();
    read_frame(&conn, PRE_WELCOME_MAX).unwrap();
    let welcome = HandshakeAnswer::Welcome {
        proto: PROTO_MAJOR,
        minor: PROTO_MINOR,
        daemon: "0".into(),
        pid: std::process::id(),
    };
    write_frame(&conn, &welcome).unwrap();
    let ui = UiState {
        focus: None,
        grid: false,
        sidebar: true,
    };
    let attached = DaemonMsg::Attached {
        ui,
        log: vec![],
        process_data: true,
        layouts_dir: None,
    };
    let limits = DaemonMsg::Limits(LimitsView { agents: vec![] });
    for msg in [attached, DaemonMsg::Panes(panes), limits] {
        write_frame(&conn, &msg).unwrap();
    }
    conn
}

/// A daemon that welcomes one client, tells it what a real one tells first and then `news`, and says nothing
/// more. Hands on what the client sends.
fn scripted_daemon(scene: &Scene, news: Vec<DaemonMsg>) -> Receiver<ClientMsg> {
    let listener = Listener::bind(scene.socket()).unwrap();
    let (tell, sent) = channel();
    std::thread::spawn(move || {
        let conn = welcomed(&listener, vec![]);
        for msg in &news {
            write_frame(&conn, msg).unwrap();
        }
        while let Ok(body) = read_frame(&conn, FRAME_MAX) {
            let _ = tell.send(decode(&body).unwrap());
        }
    });
    sent
}

#[test]
fn a_bell_rings_unless_it_is_not_to() {
    for quiet in [false, true] {
        let scene = Scene::new("sig-bell");
        let alert = LogEntryView {
            at: DateTime::UNIX_EPOCH,
            pane: None,
            level: WireLevel::Info,
            title: "needs".into(),
            body: "you".into(),
        };
        scripted_daemon(&scene, vec![DaemonMsg::Bell, DaemonMsg::Alert(alert)]);
        let flags: &[&str] = if quiet { &["--no-bell"] } else { &[] };
        let mut deck = OnTerminal::start(scene.deck_with_a_bell(flags));
        wait_for("the alert", || deck.shows("needs"));
        if !quiet {
            wait_for("the bell", || deck.shows("\x07"));
        }
        deck.types(&format!("{PREFIX}q"));
        assert_eq!(deck.ends(), 0);
        assert_eq!(deck.shows("\x07"), !quiet);
    }
}

#[test]
fn a_programs_clipboard_reaches_the_terminal_only_when_told_to() {
    // "hi", encoded anew.
    const SET: &str = "\x1b]52;c;aGk=\x07";
    for flags in [&[][..], &["--osc52", "on"], &["--osc52", "ask"]] {
        let scene = Scene::new("sig-clipboard");
        let copy = DaemonMsg::Clipboard {
            pane: 1,
            text: "hi".into(),
        };
        let listener = Listener::bind(scene.socket()).unwrap();
        std::thread::spawn(move || {
            let pane = PaneMeta {
                id: 1,
                kind: WireKind::Shell,
                cwd: "/tmp".into(),
                name: None,
                title: String::new(),
                pid: None,
                exited: false,
                exit_code: None,
                rows: 24,
                cols: 80,
                history: 0,
                last_session: None,
                spawned_at: DateTime::UNIX_EPOCH,
                workspace: None,
                busy: None,
            };
            let conn = welcomed(&listener, vec![pane]);
            write_frame(&conn, &copy).unwrap();
            // A flash after it says that it has been taken.
            let alert = LogEntryView {
                at: DateTime::UNIX_EPOCH,
                pane: None,
                level: WireLevel::Info,
                title: "after".into(),
                body: "it".into(),
            };
            write_frame(&conn, &DaemonMsg::Alert(alert)).unwrap();
            while read_frame(&conn, FRAME_MAX).is_ok() {}
        });
        let mut deck = OnTerminal::start(scene.deck(flags));
        match flags.last() {
            Some(&"ask") => {
                wait_for("the question", || deck.shows("wants to set the clipboard"));
                assert!(!deck.shows(SET), "not before the answer");
                // Alt+Y.
                deck.types("\x1by");
                wait_for("the text", || deck.shows(SET));
            }
            Some(_) => wait_for("the text", || deck.shows(SET)),
            None => wait_for("the alert", || deck.shows("after")),
        }
        deck.types(&format!("{PREFIX}q"));
        assert_eq!(deck.ends(), 0);
        assert_eq!(deck.shows(SET), !flags.is_empty(), "{flags:?}");
    }
}

#[test]
fn leaving_with_summary_says_what_each_session_cost() {
    let scene = Scene::new("sig-summary");
    let at = DateTime::UNIX_EPOCH;
    let cost = LedgerView {
        kind: WireKind::Claude,
        project: "api".into(),
        name: None,
        model: None,
        cost: Some(12.5),
        tokens: 1000,
        first_seen: at,
        last_seen: at,
    };
    let stats = StatsView {
        at,
        sessions: vec![],
        links: vec![],
        ledger: vec![("key".into(), cost)],
        levels: vec![],
    };
    scripted_daemon(&scene, vec![DaemonMsg::Stats(stats)]);
    let mut deck = scene.on_a_terminal(scene.deck(&["--summary"]));
    // The costs are there once the dialog has them.
    deck.types(&format!("{PREFIX}$"));
    wait_for("the costs", || deck.shows("12.50"));
    deck.types(&format!(" {PREFIX}d"));
    assert_eq!(deck.ends(), 0);
    let after = after_the_screen(&deck);
    assert!(after.contains("cost by session"), "{after:?}");
    assert!(after.contains("api") && after.contains("12.50"), "{after:?}");
}

#[test]
fn leaving_with_d_says_what_goes_on() {
    let scene = Scene::new("sig-leave");
    let mut deck = deck_with_a_shell(&scene, "stays");
    deck.types(&format!("{PREFIX}d"));
    assert_eq!(deck.ends(), 0);
    let out = deck.printed();
    assert_restored(&out, "d");
    let after = after_the_screen(&deck);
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
    // The bar of the focused entry has the accent, which is none in the mono theme.
    let accent = b"\x1b[38;5;173";
    assert!(!has(&second.printed(), accent), "the mono theme is this client's");
    // The first one draws on in colour, with the new pane's entry under its own.
    wait_for("the second pane", || {
        first.screen().iter().filter(|row| row.contains("shell │")).count() == 2
    });
    assert!(has(&first.printed(), accent), "256 colours, out of its TERM");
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
    wait_for("the empty deck", || {
        deck.on_screen("Several") && deck.on_screen("Alt+Q")
    });
    assert!(
        !deck.shows("the daemon died"),
        "it was told to end, and its panes with it"
    );
    // The daemon goes again, and this time so does the deck: its last word is why.
    assert_eq!(scene.run(&["kill-server", "--yes"]).code, Some(0));
    wait_for("the second loss", || deck.on_screen("r reconnect"));
    deck.types("q");
    assert_eq!(deck.ends(), 0);
    let after = after_the_screen(&deck);
    assert!(
        after.contains("stalldeck: ") && after.contains("told to end"),
        "{after:?}"
    );
}

const BACK: &str = "stalldeck --last --resume";

/// A deck with one shell whose daemon is killed.
fn deck_of_a_dead_daemon(scene: &Scene) -> OnTerminal {
    let deck = deck_with_a_shell(scene, "lives");
    let last = scene.path("config").join("stalldeck/layouts/last.json");
    wait_for("the last layout", || last.is_file());
    let daemon = scene.attach().pid;
    send_signal("KILL", daemon);
    wait_for("the footer", || deck.on_screen("r reconnect"));
    deck
}

/// The way back that the deck names, and that it leads there.
fn the_panes_come_back(scene: &Scene) {
    let deck = scene.on_a_terminal(scene.deck(&["--last", "--resume"]));
    wait_for("the pane", || deck.on_screen("· shell ·"));
    let panes = scene.attach().until("the panes", |msg| match msg {
        DaemonMsg::Panes(panes) => Some(panes.len()),
        _ => None,
    });
    assert_eq!(panes, 1);
}

#[test]
fn leaving_after_the_daemon_died_says_how_to_have_the_panes_back() {
    let scene = Scene::new("sig-died");
    let mut deck = deck_of_a_dead_daemon(&scene);
    deck.types("q");
    assert_eq!(deck.ends(), 0);
    let after = after_the_screen(&deck);
    let said = format!("closed the connection; the programs in its panes were hung up: {BACK} opens them again");
    assert!(after.contains(&said), "{after:?}");
    the_panes_come_back(&scene);
}

/// The new daemon has none of them, and `r` on its empty deck opens them again.
#[test]
fn a_new_daemon_after_one_that_died_says_how_to_have_the_panes_back() {
    let scene = Scene::new("sig-died-again");
    let mut deck = deck_of_a_dead_daemon(&scene);
    deck.types("r");
    let hint = "r reopens its panes";
    wait_for("the hint", || deck.on_screen(&format!("the daemon died: {hint}")));
    wait_for("the offer", || deck.on_screen("reopen the pane of last time"));
    deck.types(&format!("{PREFIX}!"));
    wait_for("the log", || deck.on_screen(&format!("the daemon died  {hint}")));
    deck.types("qr");
    wait_for("the pane", || deck.on_screen("· shell ·"));
    let panes = scene.attach().until("the panes", |msg| match msg {
        DaemonMsg::Panes(panes) => Some(panes.len()),
        _ => None,
    });
    assert_eq!(panes, 1);
}

/// Its panes are where they were.
#[test]
fn a_deck_that_a_living_daemon_drops_does_not_take_the_panes_for_gone() {
    let scene = Scene::new("sig-dropped");
    let listener = Listener::bind(scene.socket()).unwrap();
    let (drop_it, told) = channel::<()>();
    let daemon = std::thread::spawn(move || {
        let conn = welcomed(&listener, vec![a_pane()]);
        let _ = told.recv();
        drop(conn);
        listener
    });
    let mut deck = scene.on_a_terminal(scene.deck(&[]));
    drop(drop_it);
    let _listens = daemon.join().unwrap();
    wait_for("the footer", || deck.on_screen("r reconnect"));
    deck.types("q");
    assert_eq!(deck.ends(), 0);
    let after = after_the_screen(&deck);
    assert!(
        after.contains("closed the connection; it still runs: stalldeck attaches again"),
        "{after:?}"
    );
}

fn a_pane() -> PaneMeta {
    PaneMeta {
        id: 1,
        kind: WireKind::Shell,
        cwd: "/".into(),
        name: None,
        title: String::new(),
        pid: None,
        exited: false,
        exit_code: None,
        rows: 24,
        cols: 80,
        history: 0,
        last_session: None,
        spawned_at: DateTime::UNIX_EPOCH,
        workspace: None,
        busy: None,
    }
}

/// Leaving does not wait for the daemon, which may not have read what was typed just before.
#[test]
fn what_is_typed_right_before_leaving_reaches_a_daemon_that_is_behind() {
    let scene = Scene::new("sig-behind");
    let mut deck = deck_with_a_shell(&scene, "here");
    let daemon = scene.attach().pid;
    let typed = scene.path("typed");
    let stopped = Stopped::new(daemon);
    // Long, so that the daemon is still at it when it has something to say to the deck. Each key is a message
    // of its own, and a socket holds a few hundred: the file is named from the folder the shell is in, so that
    // how many there are does not depend on where that folder is.
    let comment = "-".repeat(200);
    deck.types(&format!("echo last > typed #{comment}\r{PREFIX}z{PREFIX}d"));
    assert_eq!(deck.ends(), 0);
    drop(stopped);
    wait_for("the command", || {
        std::fs::read_to_string(&typed).is_ok_and(|s| s == "last\n")
    });
    wait_for("the last view", || view_of(&mut scene.attach()).grid);
}

/// It is given a moment, and then what the socket has no room for is lost.
#[test]
fn leaving_says_that_the_daemon_did_not_take_all_that_was_typed() {
    let scene = Scene::new("sig-untaken");
    let mut deck = deck_with_a_shell(&scene, "here");
    let daemon = scene.attach().pid;
    let _stopped = Stopped::new(daemon);
    // More than a socket holds, in one message.
    let text = "-".repeat(1 << 20);
    deck.types(&format!("\x1b[200~{text}\x1b[201~{PREFIX}d"));
    assert_eq!(deck.ends(), 0);
    let after = after_the_screen(&deck);
    let said = "detached · 1 agent running · the daemon did not take all it was sent: what you typed last may be lost";
    assert!(after.contains(said), "{after:?}");
}

/// At once, although the new pane is not there yet, and it says so.
#[test]
fn leaving_says_that_what_was_typed_for_a_new_pane_is_dropped() {
    let scene = Scene::new("sig-unsent");
    let mut deck = deck_with_a_shell(&scene, "here");
    let daemon = scene.attach().pid;
    let _stopped = Stopped::new(daemon);
    deck.types(&format!("{PREFIX}ns\recho lost\r{PREFIX}d"));
    assert_eq!(deck.ends(), 0);
    let after = after_the_screen(&deck);
    assert!(
        after.contains("detached · 1 agent running · what you typed"),
        "{after:?}"
    );
}

/// Also while a daemon that stands still owes the deck a pane.
#[test]
fn the_deck_can_be_left_while_it_waits_for_a_pane() {
    let scene = Scene::new("sig-still");
    let mut deck = deck_with_a_shell(&scene, "here");
    let daemon = scene.attach().pid;
    let _stopped = Stopped::new(daemon);
    deck.types(&format!("{PREFIX}ns\r"));
    // The keys are to come when the deck waits for the pane, which nothing shows.
    std::thread::sleep(Duration::from_millis(500));
    deck.types(&format!("{PREFIX}q"));
    assert_eq!(deck.ends(), 0);
}

/// Also when which keys leave is understood only once the pane is there: the first prefix after `?` closes
/// the help, so it and the next one are not the prefix typed twice.
#[test]
fn leaving_that_is_understood_only_later_is_done() {
    let scene = Scene::new("sig-later");
    let mut deck = deck_with_a_shell(&scene, "here");
    let daemon = scene.attach().pid;
    let stopped = Stopped::new(daemon);
    deck.types(&format!("{PREFIX}ns\r{PREFIX}?{PREFIX}{PREFIX}q"));
    // The keys are to reach the deck before the answer does, which nothing shows.
    std::thread::sleep(Duration::from_millis(500));
    drop(stopped);
    assert_eq!(deck.ends(), 0);
}

/// Until there is a screen to put back, a signal ends the deck at once, also while it waits for a pane.
#[test]
fn a_signal_ends_a_deck_that_waits_for_its_first_pane() {
    let scene = Scene::new("sig-start");
    let asked = scripted_daemon(&scene, vec![]);
    let mut deck = OnTerminal::start(scene.deck(&["shell"]));
    assert!(matches!(asked.recv_timeout(SOON), Ok(ClientMsg::Req { .. })));
    let from = Instant::now();
    send_signal("TERM", deck.pid());
    assert_ne!(deck.ends(), 0);
    // It would wait for an answer for ten.
    assert!(from.elapsed() < Duration::from_secs(4), "{:?}", from.elapsed());
    assert!(!has(&deck.printed(), ALTERNATE_SCREEN));
}

/// Nor is a layout taken to be there when the daemon says nothing of it.
#[test]
fn a_daemon_that_loads_no_layout_is_an_error() {
    let scene = Scene::new("sig-mute-layout");
    let _asked = scripted_daemon(&scene, vec![]);
    let mut deck = OnTerminal::start(scene.deck(&["-l", "work"]));
    assert_eq!(deck.ends(), 1);
    assert!(deck.shows("does not answer") && !has(&deck.printed(), ALTERNATE_SCREEN));
}
