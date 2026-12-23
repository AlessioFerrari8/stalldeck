//! What a client that does not read costs the daemon. Alone in its binary, since it takes its time to
//! print and looks at how large the daemon has become.

mod common;

use common::{SOON, Scene, TERM, current_rss, script, text};
use stalldeck::client::{Effect, Remote};
use stalldeck::proto::{
    ClientMsg, DaemonMsg, FRAME_MAX, HandshakeAnswer, Hello, PROTO_MAJOR, PROTO_MINOR, PaneId, UiState, decode,
    read_frame, write_frame,
};
use stalldeck::transport::Conn;
use std::sync::mpsc::channel;
use std::time::Duration;

/// A client that reads only when it is asked to. The real one has a thread that reads ahead, and the daemon
/// would make another picture for each one that takes.
struct Silent {
    conn: Conn,
    remote: Remote,
}

impl Silent {
    fn attach(scene: &Scene) -> Silent {
        let conn = Conn::connect(scene.socket()).unwrap();
        let hello = Hello {
            proto: PROTO_MAJOR,
            minor: PROTO_MINOR,
            client: "0".into(),
            term: TERM,
        };
        write_frame(&conn, &hello).unwrap();
        let answer = decode(&read_frame(&conn, FRAME_MAX).unwrap()).unwrap();
        assert!(matches!(answer, HandshakeAnswer::Welcome { .. }), "{answer:?}");
        Silent {
            conn,
            remote: Remote::new(),
        }
    }

    /// Reads until `pane` has `rows` rows, one of which is `row`. How many pictures came until then.
    fn read_until(mut self, pane: PaneId, rows: u16, row: &'static str) -> (Silent, usize) {
        let (tell, told) = channel();
        // On a thread, since a read has no time limit.
        std::thread::spawn(move || {
            let mut frames = 0;
            let shows = |had: Vec<String>| had.len() == usize::from(rows) && had.iter().any(|r| r == row);
            while !text(&self.remote, pane).is_some_and(shows) {
                let msg = decode(&read_frame(&self.conn, FRAME_MAX).unwrap()).unwrap();
                frames += usize::from(matches!(msg, DaemonMsg::Frame(_)));
                let effect = self.remote.apply(msg);
                assert!(!matches!(effect, Some(Effect::Resync(_))), "out of step");
            }
            let _ = tell.send((self, frames));
        });
        told.recv_timeout(SOON).unwrap_or_else(|e| panic!("{row:?}: {e}"))
    }
}

#[test]
fn a_slow_client_skips_frames() {
    /// A picture has 250 kB here, more than a socket holds. So there is the one the daemon's write is stuck
    /// in, and those it makes while the client catches up: 2 or 3 were seen. In the two seconds it could
    /// make 11 and more. A daemon that kept them for the client would send them all.
    const FRAMES_MAX: usize = 8;
    const GROWTH_MAX: u64 = 2_000_000;
    const ROWS: u16 = 100;
    let scene = Scene::new("slow");
    let stop = scene.path("stop");
    // Another colour in each cell makes the pictures large. The first lines fill the history, which grows
    // as well. Then it prints for as long as the client is silent. It also stops when the folder of `stop` is
    // gone, and at 30 000 lines, about a minute's worth, since a killed test leaves the folder.
    let dir = scene.path("");
    let rows = format!(
        r#"x=; n=0; while [ $n -lt 90 ]; do x="$x\033[31ma\033[32mb"; n=$((n+1)); done; x=$(printf "$x\033[0m")
        i=0; while [ $i -lt 300 ]; do printf '%s\n' "$i $x"; i=$((i+1)); done; echo ready; read go
        while [ -d '{}' ] && [ ! -e '{}' ] && [ $i -lt 30000 ]; do
            printf '%s\n' "$i $x"; i=$((i+1)); [ $((i % 5)) -ne 0 ] || sleep 0.01
        done; echo the last line; exec sleep 60"#,
        dir.display(),
        stop.display()
    );
    let Some((_, args)) = script(&rows, None) else {
        return;
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let daemon = scene.start(&["--history", "100"]);
    let pane = scene.attach().open(&args);
    let client = Silent::attach(&scene);
    let ui = UiState {
        focus: Some(pane),
        grid: false,
        sidebar: true,
    };
    let panes = vec![(pane, ROWS, 200)];
    write_frame(&client.conn, &ClientMsg::View { panes, ui }).unwrap();
    let (client, _) = client.read_until(pane, ROWS, "ready");

    let before = current_rss(daemon.pid());
    let go = ClientMsg::Paste {
        pane,
        text: "\r".into(),
    };
    write_frame(&client.conn, &go).unwrap();
    std::thread::sleep(Duration::from_secs(2));
    let after = current_rss(daemon.pid());
    std::fs::write(&stop, "").unwrap();
    let (_client, frames) = client.read_until(pane, ROWS, "the last line");
    println!("rss {before:?} {after:?}, {frames} frames");
    assert!(frames <= FRAMES_MAX, "{frames} frames waited for the client");
    if let (Some(before), Some(after)) = (before, after) {
        let grown = after.saturating_sub(before);
        assert!(grown < GROWTH_MAX, "it has grown by {grown} bytes");
    }
}
