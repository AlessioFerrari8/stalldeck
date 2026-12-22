//! What a client that does not read costs the daemon. Alone in its binary, since it takes its time to
//! print and looks at how large the daemon has become.

mod common;

use common::{Scene, current_rss, script};
use stalldeck::proto::ClientMsg;
use std::time::Duration;

#[test]
fn a_slow_client_skips_frames() {
    /// A picture has 250 kB here, more than a socket holds. So there is the one the client had begun to
    /// read, the one the daemon's write is stuck in, and those it makes while the client catches up: 3
    /// to 5 were seen. In the two seconds it could make 11 and more. A daemon that kept them for the
    /// client would send them all.
    const FRAMES_MAX: usize = 8;
    const GROWTH_MAX: u64 = 2_000_000;
    const ROWS: u16 = 100;
    let scene = Scene::new("slow");
    let stop = scene.path("stop");
    // Another colour in each cell makes the pictures large. The first lines fill the history, which grows
    // as well. Then it prints for as long as the client is silent.
    let rows = format!(
        r#"x=; n=0; while [ $n -lt 90 ]; do x="$x\033[31ma\033[32mb"; n=$((n+1)); done; x=$(printf "$x\033[0m")
        i=0; while [ $i -lt 300 ]; do printf '%s\n' "$i $x"; i=$((i+1)); done; echo ready; read go
        while [ ! -e '{}' ]; do
            printf '%s\n' "$i $x"; i=$((i+1)); [ $((i % 5)) -ne 0 ] || sleep 0.01
        done; echo the last line; exec sleep 60"#,
        stop.display()
    );
    let Some((_, args)) = script(&rows, None) else {
        return;
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let daemon = scene.start(&["--history", "100"]);
    let mut client = scene.attach();
    let pane = client.open(&args);
    client.show_as(pane, ROWS, 200);
    client.picture_until(pane, "the first lines", |rows| {
        rows.len() == usize::from(ROWS) && rows.iter().any(|r| r == "ready")
    });

    let before = current_rss(daemon.pid());
    client.send(&ClientMsg::Paste {
        pane,
        text: "\r".into(),
    });
    std::thread::sleep(Duration::from_secs(2));
    let after = current_rss(daemon.pid());
    std::fs::write(&stop, "").unwrap();
    let mut frames = 0;
    client.picture_until(pane, "the last line", |rows| {
        frames += 1;
        rows.iter().any(|r| r == "the last line")
    });
    // The first one it looked at was there before.
    frames -= 1;
    println!("rss {before:?} {after:?}, {frames} frames");
    assert!(frames <= FRAMES_MAX, "{frames} frames waited for the client");
    if let (Some(before), Some(after)) = (before, after) {
        let grown = after.saturating_sub(before);
        assert!(grown < GROWTH_MAX, "it has grown by {grown} bytes");
    }
}
