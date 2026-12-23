//! What a daemon with nothing to do costs. Alone in its binary, since other tests beside it would take
//! the time it is measured by.

mod common;

use common::{Client, Scene, cpu_time};
use stalldeck::proto::DaemonMsg;
use std::time::{Duration, Instant};

/// How long each measurement takes.
const TIME: Duration = Duration::from_secs(3);

/// The shares of one processor that process `pid` used during `idle`, in percent. `None` where they cannot
/// be measured. One that is not below `max` is measured again, twice at most: on a machine that is busy
/// with something else the same work takes more time, and never less. So the last one is what counts.
fn load(pid: u32, max: f64, mut idle: impl FnMut()) -> Option<Vec<f64>> {
    let mut measured = Vec::new();
    while measured.len() < 3 && measured.last().is_none_or(|&last| last >= max) {
        let (from, before) = (Instant::now(), cpu_time(pid)?);
        idle();
        let used = cpu_time(pid)?.saturating_sub(before);
        measured.push(100.0 * used.as_secs_f64() / from.elapsed().as_secs_f64());
    }
    Some(measured)
}

/// Reads what comes, for so long.
fn read_for(client: &mut Client, time: Duration) {
    let end = Instant::now() + time;
    while Instant::now() < end {
        let _ = client.recv_within(end.saturating_duration_since(Instant::now()));
    }
}

/// Checks that a daemon with `flags` that has an idle shell uses less than `max` percent of one processor,
/// without a client and with one that shows the shell. Returns whether that could be measured.
fn stays_below(max: f64, flags: &[&str]) -> bool {
    let scene = Scene::new("idle");
    let mut daemon = scene.start(flags);
    let mut client = scene.attach();
    // The first poll has more to do than the others.
    client.until("the first poll", |msg| matches!(msg, DaemonMsg::Stats(_)).then_some(()));
    let pane = client.open(&[]);
    let show = |client: &mut Client| {
        client.show(pane);
        client.picture_until(pane, "the prompt", |rows| !rows[0].is_empty());
    };
    show(&mut client);
    drop(client);
    let Some(alone) = load(daemon.pid(), max, || std::thread::sleep(TIME)) else {
        return false;
    };
    let mut client = scene.attach();
    show(&mut client);
    let watched = load(daemon.pid(), max, || read_for(&mut client, TIME)).expect("as before");
    assert!(daemon.is_alive());
    let measured = format!("{flags:?}: % of one processor without a client {alone:.2?}, with one {watched:.2?}");
    println!("{measured}");
    for loads in [alone, watched] {
        assert!(
            loads.last().is_some_and(|&last| last < max),
            "not below {max}: {measured}"
        );
    }
    true
}

#[test]
fn idle_daemon_uses_no_cpu() {
    // The 5 % is a promise about the program people run, a release build. An unoptimised one, whose polls
    // cost twice as much or more, may use 10 %.
    let with_polls = if cfg!(debug_assertions) { 10.0 } else { 5.0 };
    // One that does not poll has nothing to do at all, however many processes the machine has. What the
    // polls cost is mostly the time it takes to look at all of those.
    if !(stays_below(1.0, &["--interval", "3600000"]) && stays_below(with_polls, &[])) {
        println!("skipped: this system does not tell what time a process has used");
    }
}
