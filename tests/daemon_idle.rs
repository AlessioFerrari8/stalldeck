//! What a daemon with nothing to do costs. Alone in its binary, since other tests beside it would take
//! the time it is measured by.

mod common;

use common::{Client, Scene, cpu_time};
use std::time::{Duration, Instant};

/// What an idle daemon may use of one processor, in percent.
const MAX: f64 = 5.0;

/// The share of one processor that process `pid` uses during `idle`, in percent. `None` where it cannot
/// be measured. One that is too high is measured again, twice at most: on a machine that is busy with
/// something else the same work takes more time, and never less.
fn load(pid: u32, mut idle: impl FnMut()) -> Option<f64> {
    let mut measure = || {
        let (from, before) = (Instant::now(), cpu_time(pid)?);
        idle();
        let used = cpu_time(pid)?.saturating_sub(before);
        Some(100.0 * used.as_secs_f64() / from.elapsed().as_secs_f64())
    };
    let mut lowest = measure()?;
    for _ in 0..2 {
        if lowest >= MAX {
            lowest = lowest.min(measure()?);
        }
    }
    Some(lowest)
}

/// Reads what comes, for so long.
fn read_for(client: &mut Client, time: Duration) {
    let end = Instant::now() + time;
    while Instant::now() < end {
        let _ = client.recv_within(end.saturating_duration_since(Instant::now()));
    }
}

#[test]
fn idle_daemon_uses_no_cpu() {
    let time = Duration::from_secs(3);
    let scene = Scene::new("idle");
    let mut daemon = scene.start(&[]);
    let Some(alone) = load(daemon.pid(), || std::thread::sleep(time)) else {
        println!("skipped: this system does not tell what time a process has used");
        return;
    };
    let mut client = scene.attach();
    let pane = client.open(&[]);
    client.show(pane);
    client.picture_until(pane, "the prompt", |rows| !rows[0].is_empty());
    let watched = load(daemon.pid(), || read_for(&mut client, time)).expect("as before");
    assert!(daemon.is_alive());
    let measured = format!("{alone:.2} % of one processor without a client, {watched:.2} % with one");
    println!("{measured}");
    assert!(alone < MAX && watched < MAX, "{measured}");
}
