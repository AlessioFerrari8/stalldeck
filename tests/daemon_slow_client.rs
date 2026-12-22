//! What a client that does not read costs the daemon. Alone in its binary, since it takes its time to
//! print and looks at how large the daemon has become.

mod common;

use common::{Scene, current_rss, script};
use stalldeck::proto::ClientMsg;
use std::time::Duration;

#[test]
fn a_slow_client_skips_frames() {
    const GROWTH_MAX: u64 = 10_000_000;
    // Lines of many runs, so that a few pictures of them fill the socket. The first ones fill the
    // history, which grows as well.
    let line =
        r#"printf '\n'; for c in 1 2 3 4 5 6; do printf '\033[3%sm%s-----' $c $1; done; printf '\033[0m line %s' $1"#;
    let rows = format!(
        "row() {{ {line}; }}; i=0; while [ $i -lt 300 ]; do row $i; i=$((i+1)); done; read go; \
         i=0; while [ $i -le 10000 ]; do row $i; i=$((i+1)); done; exec sleep 60"
    );
    let Some((_, args)) = script(&rows, None) else {
        return;
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let scene = Scene::new("slow");
    let daemon = scene.start(&["--history", "100"]);
    let mut client = scene.attach();
    let pane = client.open(&args);
    client.show(pane);
    client.picture_until(pane, "the first lines", |rows| rows[23].ends_with(" line 299"));

    let before = current_rss(daemon.pid());
    client.send(&ClientMsg::Paste {
        pane,
        text: "\r".into(),
    });
    std::thread::sleep(Duration::from_secs(2));
    let after = current_rss(daemon.pid());
    let mut frames = 0;
    client.picture_until(pane, "the last line", |rows| {
        frames += 1;
        rows[23].ends_with(" line 10000")
    });
    println!("rss {before:?} {after:?}, {frames} frames");
    if let (Some(before), Some(after)) = (before, after) {
        let grown = after.saturating_sub(before);
        assert!(grown < GROWTH_MAX, "it has grown by {grown} bytes");
    }
}
