//! What waits to be written to one client, and what its sender waits for.

use super::lock;
use crate::proto::{DaemonMsg, PaneId, encoded_len};
use crate::pty::Watcher;
use std::collections::{HashSet, VecDeque};
use std::mem::discriminant;
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Instant;

/// The most messages that line up for a client.
pub const MESSAGES_MAX: usize = 1000;
/// The most bytes they may take once encoded. A count alone would let a client that asks and never
/// reads pin a thousand large answers (spec §4.4).
pub const BYTES_MAX: usize = 8 << 20;

/// How a message waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Waits {
    /// It is a whole state, so a newer one takes its place. At most one of each kind waits, however
    /// slow the client is, and it does not count.
    Replaceable,
    /// It is news that nothing later repeats, so it lines up, and counts towards the limits.
    InLine,
    /// It lines up and is sent once per connection, which is its limit.
    Once,
}

fn waits(msg: &DaemonMsg) -> Waits {
    match msg {
        DaemonMsg::Panes(_)
        | DaemonMsg::Stats(_)
        | DaemonMsg::Limits(_)
        | DaemonMsg::Reports(_)
        | DaemonMsg::Commands(_)
        | DaemonMsg::Bell => Waits::Replaceable,
        DaemonMsg::Options(_) | DaemonMsg::Attached { .. } => Waits::Once,
        DaemonMsg::Reply { .. }
        | DaemonMsg::Alert(_)
        | DaemonMsg::Bye { .. }
        | DaemonMsg::Frame(_)
        | DaemonMsg::Clipboard { .. }
        | DaemonMsg::Found { .. }
        | DaemonMsg::Copied { .. }
        | DaemonMsg::Unmarked { .. } => Waits::InLine,
    }
}

/// The messages in the order they go out, each with what it counts in bytes.
#[derive(Debug, Default)]
struct Queue {
    waiting: VecDeque<(Arc<DaemonMsg>, usize)>,
    in_line: usize,
    bytes: usize,
}

impl Queue {
    /// Whether the client is still within the limits.
    fn push(&mut self, msg: Arc<DaemonMsg>) -> bool {
        match waits(&msg) {
            Waits::Replaceable => {
                let same_kind = |(old, _): &&mut (Arc<DaemonMsg>, usize)| discriminant(&**old) == discriminant(&*msg);
                // At the older one's place, so that what came after it still does.
                match self.waiting.iter_mut().find(same_kind) {
                    Some((old, _)) => *old = msg,
                    None => self.waiting.push_back((msg, 0)),
                }
            }
            Waits::Once => self.waiting.push_back((msg, 0)),
            Waits::InLine => {
                // One with no encoding takes no room: the sender leaves it out.
                let len = encoded_len(&*msg).unwrap_or(0);
                self.waiting.push_back((msg, len));
                self.in_line += 1;
                self.bytes += len;
            }
        }
        self.in_line <= MESSAGES_MAX && self.bytes <= BYTES_MAX
    }

    fn pop(&mut self) -> Option<Arc<DaemonMsg>> {
        let (msg, len) = self.waiting.pop_front()?;
        if waits(&msg) == Waits::InLine {
            self.in_line -= 1;
            self.bytes -= len;
        }
        Some(msg)
    }
}

/// What came of a [`Outbox::push`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pushed {
    Queued,
    /// It was one too many: the outbox is closed, and what waited is gone.
    Full,
    /// The outbox takes nothing any more: it was closed or abandoned, or has its `Bye`.
    Closed,
}

/// Whether more can be pushed, and whether what waits still goes out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Open,
    /// `Bye` is in: it is the last message, and what waits before it still goes out.
    Last,
    /// The other side has stopped reading, so nothing goes out any more. It is not closed: what that
    /// side had sent before is still to be carried out.
    Abandoned,
    Closed,
}

/// What a sender is to do next.
#[derive(Debug, Clone, PartialEq)]
pub enum Next {
    Write(Arc<DaemonMsg>),
    /// No message waits, and there may be something new on the panes the client shows.
    Look,
    /// There will be no more.
    End,
}

/// Panes that a look found it too early for, and when the first of them can be looked at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PutOff {
    pub panes: HashSet<PaneId>,
    pub until: Option<Instant>,
}

impl PutOff {
    /// Adds `pane`, which can be looked at from `at` on.
    pub fn add(&mut self, pane: PaneId, at: Instant) {
        self.panes.insert(pane);
        self.until = Some(self.until.map_or(at, |until| until.min(at)));
    }
}

#[derive(Debug, Default)]
struct Inner {
    state: State,
    queue: Queue,
    /// The panes that have changed since the sender last looked at them.
    moved: HashSet<PaneId>,
    /// Whether anything else calls for a look: what the client wants to see of the panes, or a message,
    /// which can be about them.
    look: bool,
    /// What the sender waits for a time to look at. Until then it is not woken for these.
    put_off: PutOff,
}

/// The queue between whoever has something to tell a client and the thread that writes to it, the
/// sender. Pictures of the panes do not line up here: each is made when the sender has come to it,
/// so that a client that reads slowly gets the latest one and not all of them. What is here of them
/// is that there may be new ones, which the outbox is told as the [`Watcher`] of these panes.
#[derive(Debug, Default)]
pub struct Outbox {
    inner: Mutex<Inner>,
    changed: Condvar,
    /// How often the sender has asked what to do next, or was woken to find out.
    #[cfg(test)]
    pub turns: AtomicU64,
}

impl Outbox {
    /// Queues `msg`. Never waits for the client. Nothing follows a `Bye`.
    pub fn push(&self, msg: Arc<DaemonMsg>) -> Pushed {
        let mut inner = lock(&self.inner);
        if inner.state != State::Open {
            return Pushed::Closed;
        }
        if matches!(*msg, DaemonMsg::Bye { .. }) {
            inner.state = State::Last;
        }
        let fits = inner.queue.push(msg);
        if !fits {
            inner.close();
        }
        drop(inner);
        self.changed.notify_one();
        if fits { Pushed::Queued } else { Pushed::Full }
    }

    /// Waits for the next thing to do: a message to write before anything else, then a look at the
    /// panes.
    ///
    /// `put_off` is what the last look came too early for. Until its time has come a change of these
    /// panes is not waited for: one that prints without pause would wake the sender for each piece of its
    /// output, to find out again that it is too early. Another pane does not wait for them.
    pub fn next(&self, put_off: PutOff) -> Next {
        let mut inner = lock(&self.inner);
        inner.put_off = put_off;
        loop {
            #[cfg(test)]
            self.turns.fetch_add(1, Ordering::Relaxed);
            if let Some(msg) = inner.queue.pop() {
                // It can be about the panes: that one is closed, for example.
                inner.look = true;
                return Next::Write(msg);
            }
            if inner.state != State::Open {
                return Next::End;
            }
            let until = inner.put_off.until;
            let left = until.map(|at| at.saturating_duration_since(Instant::now()));
            if inner.look || left.is_some_and(|left| left.is_zero()) || !inner.moved.is_subset(&inner.put_off.panes) {
                // Taken down before the look, so that what happens during it brings the next one.
                inner.look = false;
                inner.moved.clear();
                return Next::Look;
            }
            inner = match left {
                None => self.changed.wait(inner).unwrap_or_else(PoisonError::into_inner),
                Some(left) => {
                    let waited = self.changed.wait_timeout(inner, left);
                    waited.unwrap_or_else(PoisonError::into_inner).0
                }
            };
        }
    }

    /// Whether the sender has something to do that goes before the panes: a message, or to end.
    pub fn is_urgent(&self) -> bool {
        let inner = lock(&self.inner);
        inner.state != State::Open || !inner.queue.waiting.is_empty()
    }

    /// Has the sender look at the panes, whatever has happened on them.
    pub fn look_again(&self) {
        let news = !std::mem::replace(&mut lock(&self.inner).look, true);
        if news {
            self.changed.notify_one();
        }
    }

    /// Ends it at once, with what still waits in it.
    pub fn close(&self) {
        lock(&self.inner).close();
        self.changed.notify_one();
    }

    /// Lets go of what waits and takes nothing more, but does not close: for an other side that has
    /// stopped reading. Returns false when it is past that, since it was closed or has its `Bye`.
    pub fn abandon(&self) -> bool {
        let mut inner = lock(&self.inner);
        let open = inner.state == State::Open;
        if open {
            inner.state = State::Abandoned;
            inner.queue = Queue::default();
        }
        open
    }

    /// Whether it was closed, which neither a `Bye` alone nor [`Outbox::abandon`] does.
    pub fn is_closed(&self) -> bool {
        lock(&self.inner).state == State::Closed
    }

    /// Whether it was abandoned and has not been closed since.
    pub fn is_abandoned(&self) -> bool {
        lock(&self.inner).state == State::Abandoned
    }
}

impl Inner {
    fn close(&mut self) {
        self.state = State::Closed;
        self.queue = Queue::default();
    }
}

impl Watcher for Outbox {
    fn changed(&self, pane: PaneId) {
        let mut inner = lock(&self.inner);
        // It has been woken already if this pane had changed before.
        let wake = inner.moved.insert(pane) && !inner.put_off.panes.contains(&pane);
        drop(inner);
        if wake {
            self.changed.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hub::testing::wait_until;
    use crate::platform::testing::in_thread;
    use crate::proto::{LimitsView, LogEntryView, WireLevel};
    use chrono::{DateTime, Utc};
    use std::sync::mpsc::Receiver;
    use std::thread;
    use std::time::Duration;

    fn alert(body: &str) -> Arc<DaemonMsg> {
        Arc::new(DaemonMsg::Alert(LogEntryView {
            at: DateTime::<Utc>::UNIX_EPOCH,
            pane: None,
            level: WireLevel::Info,
            title: String::new(),
            body: body.into(),
        }))
    }

    fn reply(id: u32, error: String) -> Arc<DaemonMsg> {
        Arc::new(DaemonMsg::Reply { id, result: Err(error) })
    }

    /// Two states of one kind that can be told apart.
    fn panes(ids: &[u64]) -> Arc<DaemonMsg> {
        let pane = crate::proto::tests::pane;
        Arc::new(DaemonMsg::Panes(
            ids.iter().map(|&id| crate::proto::PaneMeta { id, ..pane() }).collect(),
        ))
    }

    fn limits() -> Arc<DaemonMsg> {
        Arc::new(DaemonMsg::Limits(LimitsView { agents: vec![] }))
    }

    fn drain(queue: &mut Queue) -> Vec<Arc<DaemonMsg>> {
        std::iter::from_fn(|| queue.pop()).collect()
    }

    #[test]
    fn a_newer_state_takes_the_place_of_an_unsent_one() {
        let mut queue = Queue::default();
        let bell = Arc::new(DaemonMsg::Bell);
        for msg in [alert("first"), panes(&[1]), limits(), bell.clone(), alert("second")] {
            assert!(queue.push(msg));
        }
        for msg in [bell.clone(), panes(&[1, 2]), alert("third"), panes(&[2])] {
            assert!(queue.push(msg));
        }
        // Where the older one was: before the alert that came after it.
        let left = [
            alert("first"),
            panes(&[2]),
            limits(),
            bell,
            alert("second"),
            alert("third"),
        ];
        assert_eq!(drain(&mut queue), left);
        // Once it is out, the next one waits at the end again.
        assert!(queue.push(alert("fourth")) && queue.push(panes(&[3])));
        assert_eq!(drain(&mut queue), [alert("fourth"), panes(&[3])]);
    }

    #[test]
    fn a_thousand_messages_wait_and_no_more() {
        let mut queue = Queue::default();
        for _ in 0..MESSAGES_MAX {
            assert!(queue.push(alert("x")));
        }
        // What replaces itself does not count, nor does what is sent once.
        assert!(queue.push(panes(&[1])) && queue.push(limits()));
        assert!(queue.pop().is_some());
        assert!(queue.push(alert("x")), "one went out");
        assert!(!queue.push(alert("x")));
    }

    #[test]
    fn eight_mebibytes_wait_and_no_more() {
        let mut queue = Queue::default();
        // Less than the limit, whatever the message adds around its text.
        let seventh = BYTES_MAX / 8;
        for id in 0..7 {
            assert!(queue.push(reply(id, "x".repeat(seventh))));
        }
        assert!(queue.pop().is_some());
        assert!(queue.push(reply(7, "x".repeat(seventh))), "one went out");
        assert!(!queue.push(reply(8, "x".repeat(seventh))));
    }

    #[test]
    fn a_full_outbox_is_closed_and_holds_nothing() {
        let outbox = Outbox::default();
        for _ in 0..MESSAGES_MAX {
            assert_eq!(outbox.push(alert("x")), Pushed::Queued);
        }
        assert_eq!(outbox.push(alert("x")), Pushed::Full);
        assert_eq!(outbox.push(alert("x")), Pushed::Closed, "it is told once");
        assert!(outbox.is_closed());
        assert_eq!(outbox.next(PutOff::default()), Next::End);
    }

    #[test]
    fn nothing_follows_a_bye() {
        let outbox = Outbox::default();
        let bye = Arc::new(DaemonMsg::Bye { reason: "done".into() });
        assert_eq!(outbox.push(alert("before")), Pushed::Queued);
        assert_eq!(outbox.push(bye.clone()), Pushed::Queued);
        assert_eq!(outbox.push(alert("after")), Pushed::Closed);
        outbox.changed(1);
        assert!(!outbox.is_closed(), "what waits still goes out");
        assert_eq!(outbox.next(PutOff::default()), Next::Write(alert("before")));
        assert!(outbox.is_urgent());
        assert_eq!(outbox.next(PutOff::default()), Next::Write(bye));
        assert!(outbox.is_urgent(), "to end is as well");
        assert_eq!(
            outbox.next(PutOff::default()),
            Next::End,
            "and it does not wait for more"
        );
    }

    #[test]
    fn messages_go_before_a_look_and_one_look_follows_them() {
        let outbox = Arc::new(Outbox::default());
        let next = || next_of(&outbox, PutOff::default());
        assert!(!outbox.is_urgent());
        outbox.changed(1);
        for msg in [alert("one"), alert("two")] {
            assert_eq!(outbox.push(msg), Pushed::Queued);
        }
        outbox.changed(1);
        assert!(outbox.is_urgent());
        assert_eq!(next(), Next::Write(alert("one")));
        assert_eq!(next(), Next::Write(alert("two")));
        assert_eq!(next(), Next::Look);
        // Also when nothing but messages came: one can be about a pane.
        assert_eq!(outbox.push(alert("three")), Pushed::Queued);
        assert_eq!(next(), Next::Write(alert("three")));
        assert_eq!(next(), Next::Look);
        let past = put_off(1, Instant::now());
        assert_eq!(
            next_of(&outbox, past),
            Next::Look,
            "its time has come, whatever happened"
        );
    }

    /// What a sender of `outbox` is to do next. Not waited for without a limit: what does not come is to
    /// fail and not to hang.
    fn next_of(outbox: &Arc<Outbox>, put_off: PutOff) -> Next {
        let sender = outbox.clone();
        in_thread(move || sender.next(put_off))
            .recv_timeout(SOON)
            .expect("something to do")
    }

    /// Has a sender of `outbox` wait for what is next, and returns once it does wait.
    fn waiting(outbox: &Arc<Outbox>, put_off: PutOff) -> Receiver<(Next, Instant)> {
        let turns = outbox.turns.load(Ordering::Relaxed);
        let sender = outbox.clone();
        let next = in_thread(move || (sender.next(put_off), Instant::now()));
        wait_until("the sender to wait", || {
            // It holds the lock from its first turn until it waits.
            outbox.turns.load(Ordering::Relaxed) > turns && outbox.inner.try_lock().is_ok()
        });
        next
    }

    const SOON: Duration = Duration::from_secs(10);

    fn put_off(pane: PaneId, until: Instant) -> PutOff {
        let mut put_off = PutOff::default();
        put_off.add(pane, until);
        put_off
    }

    /// The echo of what is typed in a pane does not wait for the next picture of one that floods beside it.
    #[test]
    fn a_pane_that_is_put_off_does_not_hold_up_another() {
        let outbox = Arc::new(Outbox::default());
        let far = put_off(1, Instant::now() + Duration::from_secs(3600));
        let next = waiting(&outbox, far.clone());
        outbox.changed(1);
        outbox.changed(2);
        assert_eq!(next.recv_timeout(SOON).unwrap().0, Next::Look);
        // Nor does it when it changed during the look that put the other one off.
        outbox.changed(2);
        outbox.changed(1);
        assert_eq!(next_of(&outbox, far.clone()), Next::Look);
        // What the client wants to see can have changed for any of them.
        let next = waiting(&outbox, far.clone());
        outbox.look_again();
        assert_eq!(next.recv_timeout(SOON).unwrap().0, Next::Look);
        // The first one still waits for its time.
        let next = waiting(&outbox, far);
        outbox.changed(1);
        assert!(next.recv_timeout(Duration::from_millis(20)).is_err());
        outbox.close();
        assert_eq!(next.recv_timeout(SOON).unwrap().0, Next::End);
    }

    #[test]
    fn a_sender_waits_for_whatever_comes_first() {
        let outbox = Arc::new(Outbox::default());
        let next = waiting(&outbox, PutOff::default());
        outbox.changed(1);
        assert_eq!(next.recv_timeout(SOON).unwrap().0, Next::Look);
        let next = waiting(&outbox, PutOff::default());
        outbox.push(alert("x"));
        assert_eq!(next.recv_timeout(SOON).unwrap().0, Next::Write(alert("x")));
        assert_eq!(next_of(&outbox, PutOff::default()), Next::Look);
        let next = waiting(&outbox, PutOff::default());
        outbox.close();
        assert_eq!(next.recv_timeout(SOON).unwrap().0, Next::End);
    }

    #[test]
    fn a_sender_that_is_held_back_is_not_woken_by_the_panes() {
        let outbox = Arc::new(Outbox::default());
        let at = Instant::now() + Duration::from_millis(200);
        let next = waiting(&outbox, put_off(1, at));
        let turns = outbox.turns.load(Ordering::Relaxed);
        for _ in 0..100 {
            outbox.changed(1);
            thread::sleep(Duration::from_micros(100));
        }
        assert_eq!(outbox.turns.load(Ordering::Relaxed), turns);
        let (look, came) = next.recv_timeout(SOON).unwrap();
        assert!(look == Next::Look && came >= at);
        // What happened meanwhile is seen by that look.
        let next = waiting(&outbox, PutOff::default());
        assert!(next.recv_timeout(Duration::from_millis(20)).is_err());
        outbox.changed(1);
        assert_eq!(
            next.recv_timeout(SOON).unwrap().0,
            Next::Look,
            "it is not deaf from now on"
        );

        // A message or the end does wake it.
        let far = put_off(1, Instant::now() + Duration::from_secs(3600));
        let next = waiting(&outbox, far.clone());
        outbox.push(alert("x"));
        assert_eq!(next.recv_timeout(SOON).unwrap().0, Next::Write(alert("x")));
        assert_eq!(next_of(&outbox, far.clone()), Next::Look, "it can be about the panes");
        let next = waiting(&outbox, far.clone());
        outbox.close();
        assert_eq!(next.recv_timeout(SOON).unwrap().0, Next::End);
    }

    fn bye() -> Arc<DaemonMsg> {
        Arc::new(DaemonMsg::Bye { reason: "done".into() })
    }

    #[test]
    fn a_client_that_reads_no_more_is_not_dropped_for_what_it_is_told() {
        let outbox = Arc::new(Outbox::default());
        assert_eq!(outbox.push(alert("waiting")), Pushed::Queued);
        assert!(outbox.abandon());
        assert!(!outbox.is_closed(), "what it had sent still counts");
        assert!(outbox.is_abandoned());
        assert_eq!(
            next_of(&outbox, PutOff::default()),
            Next::End,
            "what waited is let go of"
        );
        for _ in 0..=MESSAGES_MAX {
            assert_eq!(outbox.push(alert("x")), Pushed::Closed);
        }
        assert!(!outbox.is_closed(), "it is not one too many that nobody reads");
        outbox.close();
        assert!(outbox.is_closed() && !outbox.is_abandoned());
    }

    #[test]
    fn one_that_is_dropped_or_told_of_the_end_is_not_taken_for_one_that_left() {
        let told = Outbox::default();
        assert_eq!(told.push(bye()), Pushed::Queued);
        assert!(!told.abandon());
        let dropped = Outbox::default();
        dropped.close();
        assert!(!dropped.abandon());
        assert!(dropped.is_closed());
    }
}
