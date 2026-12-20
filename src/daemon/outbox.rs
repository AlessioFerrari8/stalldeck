//! What waits to be written to one client.

use super::lock;
use crate::proto::{DaemonMsg, encoded_len};
use std::collections::VecDeque;
use std::mem::discriminant;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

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
        DaemonMsg::Panes(_) | DaemonMsg::Stats(_) | DaemonMsg::Limits(_) | DaemonMsg::Bell => Waits::Replaceable,
        DaemonMsg::Options(_) | DaemonMsg::Attached { .. } => Waits::Once,
        DaemonMsg::Reply { .. }
        | DaemonMsg::Alert(_)
        | DaemonMsg::Bye { .. }
        | DaemonMsg::Frame(_)
        | DaemonMsg::Clipboard { .. } => Waits::InLine,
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
    /// The outbox takes nothing any more: it was closed, or has its `Bye`.
    Closed,
}

/// Whether more can be pushed, and whether what waits still goes out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Open,
    /// `Bye` is in: it is the last message, and what waits before it still goes out.
    Last,
    Closed,
}

/// The queue between whoever has something to tell a client and the thread that writes to it.
#[derive(Debug, Default)]
pub struct Outbox {
    inner: Mutex<(State, Queue)>,
    changed: Condvar,
}

impl Outbox {
    /// Queues `msg`. Never waits for the client. Nothing follows a `Bye`.
    pub fn push(&self, msg: Arc<DaemonMsg>) -> Pushed {
        let mut inner = lock(&self.inner);
        let (state, queue) = &mut *inner;
        if *state != State::Open {
            return Pushed::Closed;
        }
        if matches!(*msg, DaemonMsg::Bye { .. }) {
            *state = State::Last;
        }
        let fits = queue.push(msg);
        if !fits {
            *inner = (State::Closed, Queue::default());
        }
        drop(inner);
        self.changed.notify_one();
        if fits { Pushed::Queued } else { Pushed::Full }
    }

    /// Waits for the next message. `None` when there will be no more.
    pub fn next(&self) -> Option<Arc<DaemonMsg>> {
        let mut inner = lock(&self.inner);
        loop {
            if let Some(msg) = inner.1.pop() {
                return Some(msg);
            }
            if inner.0 != State::Open {
                return None;
            }
            inner = self.changed.wait(inner).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// Ends it at once, with what still waits in it.
    pub fn close(&self) {
        *lock(&self.inner) = (State::Closed, Queue::default());
        self.changed.notify_one();
    }

    /// Whether it was closed, which a `Bye` alone does not do.
    pub fn is_closed(&self) -> bool {
        lock(&self.inner).0 == State::Closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{LimitsView, LogEntryView, WireLevel};
    use chrono::{DateTime, Utc};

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
        assert_eq!(outbox.next(), None);
    }

    #[test]
    fn nothing_follows_a_bye() {
        let outbox = Outbox::default();
        let bye = Arc::new(DaemonMsg::Bye { reason: "done".into() });
        assert_eq!(outbox.push(alert("before")), Pushed::Queued);
        assert_eq!(outbox.push(bye.clone()), Pushed::Queued);
        assert_eq!(outbox.push(alert("after")), Pushed::Closed);
        assert!(!outbox.is_closed(), "what waits still goes out");
        assert_eq!(outbox.next(), Some(alert("before")));
        assert_eq!(outbox.next(), Some(bye));
        assert_eq!(outbox.next(), None, "and it does not wait for more");
    }
}
