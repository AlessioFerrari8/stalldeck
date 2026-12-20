//! One client, as the threads that serve it and whoever has something to tell it share it.

use super::outbox::{Outbox, Pushed};
use super::reaper::Watch;
use super::report::{Report, Why};
use crate::proto::{DaemonMsg, FRAME_MAX, FrameError, ReplyBody, encoded_len, write_frame};
use crate::transport::Conn;
use std::sync::Arc;
use std::sync::mpsc::Sender;

pub struct Client {
    /// The number of its connection, which no other one gets.
    pub id: u64,
    pub conn: Conn,
    outbox: Outbox,
    watch: Watch,
    reports: Sender<Report>,
}

impl Client {
    pub fn new(id: u64, conn: Conn, watch: Watch, reports: Sender<Report>) -> Client {
        Client {
            id,
            conn,
            outbox: Outbox::default(),
            watch,
            reports,
        }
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

    /// Whether it was dropped or has left. What had arrived of it before that can still be read, and
    /// is not to be carried out.
    pub fn is_gone(&self) -> bool {
        self.outbox.is_closed()
    }

    /// Ends the connection for both its threads, whichever calls this.
    pub fn close(&self) {
        self.outbox.close();
        self.conn.interrupt();
    }

    /// Writes what is queued, until there will be no more or the connection fails. For the sender's
    /// thread: nobody else may write then.
    pub fn write_all(&self) {
        while let Some(msg) = self.outbox.next() {
            match write_frame(&self.conn, &*msg) {
                Ok(()) => {}
                // Nothing of it was written, so the next one can be.
                Err(FrameError::TooLarge | FrameError::Encode(_)) => self.report_skipped(&msg),
                Err(_) => return,
            }
        }
    }

    pub fn report_dropped(&self, why: Why) {
        let client = self.id;
        let _ = self.reports.send(Report::ClientDropped { client, why });
    }

    fn report_skipped(&self, msg: &DaemonMsg) {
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
    }
}
