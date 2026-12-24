//! One client, as the threads that serve it and whoever has something to tell it share it.

use super::lock;
use super::outbox::{Outbox, Pushed};
use super::reaper::Watch;
use super::report::{Report, Why};
use super::view::ClientView;
use crate::proto::{DaemonMsg, FRAME_MAX, ReplyBody, encoded_len};
use crate::pty::Watcher;
use crate::transport::Conn;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

pub struct Client {
    /// The number of its connection, which no other one gets.
    pub id: u64,
    pub conn: Conn,
    /// By itself in an `Arc` since the panes it shows tell it when they have changed.
    pub outbox: Arc<Outbox>,
    view: Mutex<ClientView>,
    /// Whether it has said which panes it shows.
    showed: AtomicBool,
    watch: Watch,
    reports: Sender<Report>,
}

impl Client {
    pub fn new(id: u64, conn: Conn, watch: Watch, reports: Sender<Report>) -> Client {
        Client {
            id,
            conn,
            outbox: Arc::default(),
            view: Mutex::default(),
            showed: AtomicBool::new(false),
            watch,
            reports,
        }
    }

    /// Whether this is the first it says of what it shows, which it attaches showing. To be asked once
    /// for each such message.
    pub fn attaches_showing(&self) -> bool {
        !self.showed.swap(true, Ordering::Relaxed)
    }

    /// It has said who it is, and from now on may take its time.
    pub fn said_hello(&self) {
        self.watch.said_hello();
    }

    /// Queues `msg` for it, without waiting. Returns whether the client is still there: one that
    /// has too much waiting is dropped here.
    pub fn send(&self, msg: Arc<DaemonMsg>) -> bool {
        match self.outbox.push(msg) {
            Pushed::Queued => true,
            Pushed::Full => {
                self.report_dropped(Why::TooSlow);
                // Its sender may be stuck in a write, and the caller may hold the Hub's lock.
                self.watch.drop_client();
                false
            }
            Pushed::Closed => false,
        }
    }

    /// Answers the request `id`. An answer no frame can hold is replaced by an error, so that the
    /// client does not wait for it for ever.
    pub fn reply(&self, id: u32, result: Result<ReplyBody, String>) {
        let mut msg = DaemonMsg::Reply { id, result };
        if !encoded_len(&msg).is_ok_and(|len| len <= FRAME_MAX) {
            self.report_skipped(&msg);
            let result = Err("the answer is too large to be sent".into());
            msg = DaemonMsg::Reply { id, result };
        }
        self.send(Arc::new(msg));
    }

    /// Whether it was dropped or has been seen off. What had arrived of it before that can still be
    /// read, and is not to be carried out.
    pub fn is_gone(&self) -> bool {
        self.outbox.is_closed()
    }

    /// Whether a write found that it has left. What it sent before it left still counts.
    pub fn has_left(&self) -> bool {
        self.outbox.is_abandoned()
    }

    /// Ends the connection for both its threads, whichever calls this.
    pub fn close(&self) {
        self.outbox.close();
        self.conn.interrupt();
    }

    /// What it has of the panes and how far up it has scrolled them, for both its threads. The sender
    /// holds it while it copies a screen out and compares it: never wait for it with the Hub locked.
    pub fn view(&self) -> MutexGuard<'_, ClientView> {
        lock(&self.view)
    }

    /// Has the sender look at the panes: what the client wants to see of them has changed.
    pub fn look_again(&self) {
        self.outbox.look_again();
    }

    /// For the panes it shows, to tell its sender when they have changed.
    pub fn watcher(&self) -> Weak<dyn Watcher> {
        Arc::<Outbox>::downgrade(&self.outbox)
    }

    #[cfg(test)]
    pub fn turns(&self) -> u64 {
        self.outbox.turns.load(Ordering::Relaxed)
    }

    pub fn report_dropped(&self, why: Why) {
        let client = self.id;
        let _ = self.reports.send(Report::ClientDropped { client, why });
    }

    /// `msg` fits no frame, and it goes without.
    pub fn report_skipped(&self, msg: &DaemonMsg) {
        let client = self.id;
        let message = name(msg);
        let _ = self.reports.send(Report::MessageSkipped { client, message });
    }
}

/// What a message is called in a report.
fn name(msg: &DaemonMsg) -> &'static str {
    match msg {
        DaemonMsg::Panes(_) => "Panes",
        DaemonMsg::Frame(_) => "Frame",
        DaemonMsg::Options(_) => "Options",
        DaemonMsg::Attached { .. } => "Attached",
        DaemonMsg::Stats(_) => "Stats",
        DaemonMsg::Alert(_) => "Alert",
        DaemonMsg::Bell => "Bell",
        DaemonMsg::Limits(_) => "Limits",
        DaemonMsg::Clipboard { .. } => "Clipboard",
        DaemonMsg::Reply { .. } => "Reply",
        DaemonMsg::Bye { .. } => "Bye",
        DaemonMsg::Reports(_) => "Reports",
        DaemonMsg::Found { .. } => "Found",
        DaemonMsg::Copied { .. } => "Copied",
        DaemonMsg::Unmarked { .. } => "Unmarked",
        DaemonMsg::Commands(_) => "Commands",
    }
}
