//! What one client sees of each pane, and what has to be sent to it (spec §4.4 "Frames").
//!
//! The daemon keeps no copy of the screens it sent: for each client and pane it keeps a hash of
//! every row the client has, and how far up the client has scrolled. Nothing here starts a
//! thread, takes a lock or reads the clock. The thread that writes to a client goes, for each
//! pane the client shows, through three steps:
//! 1. [`ClientView::due`] says whether and when the pane is worth a look, without its emulator;
//! 2. [`ClientView::look`] copies the picture out of the emulator, the only step that needs it;
//! 3. [`Look::diff`] compares the picture with what the client has, once the emulator is let go.

use crate::emu::Emulator;
use crate::frame::{Frame, Row};
use crate::marks::Marks;
use crate::proto::{DaemonMsg, FrameMsg, MarkOp, PaneId, UNMARKED_MINOR};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};

/// The least time between two looks at a pane for one client, which caps its frames at 60 a
/// second. Rounded up, or a 61st would fit. Looks that find nothing to send count too: a program
/// that prints the same line without end would otherwise cost one for every chunk of its output.
pub const LOOK_GAP: Duration = Duration::from_nanos(1_000_000_000_u64.div_ceil(60));
/// The least time between two tries at a whole picture whose last one was too large for the wire.
/// The client waits for the answer to its Resync and cannot know that it was dropped, so the next
/// try is the daemon's to make, at a look that something else brings about. Not at every one, since a
/// pane too large to send is expensive to copy, but soon enough that a picture that shrinks is seen
/// within a second.
pub const FULL_RETRY_GAP: Duration = Duration::from_secs(1);

/// What can be told of a pane without its emulator, which may be busy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Glance {
    /// The pane's revision (`Pane::rev`), read before the look it is given to: what changes the
    /// screen meanwhile then raises it past this one, and is found by the next look.
    pub rev: u64,
    /// The rows and columns the pane was last given. A resize raises the revision too, but only
    /// once the emulator has the new size.
    pub size: (u16, u16),
    /// Whether another client gave it that size; see [`FrameMsg::others_size`].
    pub others_size: bool,
}

/// One client's views of the panes, each with what the client has of it.
#[derive(Default)]
pub struct ClientView {
    panes: HashMap<PaneId, PaneView>,
    /// The minor of the protocol the client speaks.
    minor: u16,
}

#[derive(Default)]
struct PaneView {
    /// Rows scrolled back from the live screen (0 = live), counted from the screen of the last
    /// look. Steps taken since then may have put it past the oldest row; the next look cuts it.
    offset: u32,
    /// What `offset` is counted from when that is not the screen of the last look: the emulator's
    /// [`Emulator::pushed`] when a selection with the mouse let the view go.
    counted: Option<u64>,
    /// The `seq` of the last frame sent.
    seq: u64,
    last: Option<LastLook>,
    /// A whole picture was too large for the wire: no earlier than this is another one tried.
    retry_full: Option<Instant>,
    /// What the client has marked in the pane. While there is something, it says where the view is.
    marks: Option<Marks>,
    /// The marks have changed since the last look.
    marked: bool,
    /// Marks that held the view went with their screen, and the client has not been told.
    lost: bool,
}

impl PaneView {
    /// Drops marks whose screen is gone. A view that they held goes back to the live screen.
    fn drop_stale(&mut self, emu: &Emulator) {
        if let Some(marks) = self.marks.take_if(|marks| marks.stale(emu))
            && marks.held()
        {
            (self.offset, self.counted) = (0, None);
            self.lost = true;
        }
    }
}

/// The last look at a pane. The client has exactly this picture: either it was sent, or it was
/// the same as the one before.
struct LastLook {
    at: Instant,
    rev: u64,
    /// The emulator's [`Emulator::pushed`].
    pushed: u64,
    /// One for each row; see [`row_hash`]. Empty when the client asked for the whole picture.
    rows: Vec<u64>,
    rest: Rest,
}

/// What a frame says besides its rows.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Rest {
    size: (u16, u16),
    cursor: Option<(u16, u16)>,
    history: u32,
    offset: u32,
    others_size: bool,
}

impl ClientView {
    /// Takes note of the minor of the protocol the client speaks, which it has said in its `Hello`.
    pub fn speaks(&mut self, minor: u16) {
        self.minor = minor;
    }

    /// The message that tells the client of marks in `pane` that are gone, when it is due one. To be asked after
    /// each [`ClientView::mark`] and [`ClientView::look`], which drop them.
    pub fn unmarked(&mut self, pane: PaneId) -> Option<DaemonMsg> {
        let lost = std::mem::take(&mut self.panes.get_mut(&pane)?.lost);
        (lost && self.minor >= UNMARKED_MINOR).then_some(DaemonMsg::Unmarked { pane })
    }

    /// Moves the client's view of a pane by a step of [`crate::proto::ClientMsg::Scroll`]. The
    /// step is about the picture the client has, so the next look adds to it what the program
    /// has printed since.
    ///
    /// Each step is cut by itself: one down, after others that went past the oldest row, counts
    /// from that row.
    pub fn scroll(&mut self, pane: PaneId, by: i32) {
        let view = self.panes.entry(pane).or_default();
        if let Some(marks) = view.marks.as_mut().filter(|marks| marks.held()) {
            marks.scroll(by);
            view.marked = true;
            return;
        }
        let from = match &view.last {
            Some(last) if by < 0 => view.offset.min(last.rest.history),
            _ => view.offset,
        };
        // No further than `i32::MAX`, so that `i32::MIN` is the live screen from anywhere.
        view.offset = from.saturating_add_signed(by).min(i32::MAX as u32);
    }

    /// Takes the client's view of a pane back to the live screen, as input to the pane does.
    pub fn to_live(&mut self, pane: PaneId) {
        if let Some(view) = self.panes.get_mut(&pane) {
            (view.offset, view.counted) = (0, None);
            view.marked |= view.marks.take().is_some();
        }
    }

    /// Does what the client asks of its marks in a pane (see [`crate::marks`]), and returns what is to be
    /// told of it. `pane` is the pane's number, for that answer.
    pub fn mark(&mut self, pane: PaneId, op: MarkOp, emu: &Emulator) -> Option<DaemonMsg> {
        if op == MarkOp::Clear {
            if let Some(view) = self.panes.get_mut(&pane)
                && let Some(marks) = view.marks.take()
            {
                if marks.held() {
                    view.offset = 0;
                }
                view.marked = true;
            }
            return None;
        }
        let view = self.panes.entry(pane).or_default();
        view.drop_stale(emu);
        // New marks begin where the client's picture is. Ones that do not hold the view are over: what
        // is asked now is about what the client sees now.
        // Whether that is the live screen is also what the client has seen, however much was printed since.
        let (top, live) = match &view.last {
            Some(last) => (last.pushed as i64 - i64::from(last.rest.offset), last.rest.offset == 0),
            None => (emu.pushed() as i64 - i64::from(view.offset), view.offset == 0),
        };
        view.marks.take_if(|marks| !marks.held());
        // What goes on with marks that are gone, done on new ones, would copy what was not chosen.
        let begins = matches!(op, MarkOp::Find { .. } | MarkOp::Cursor | MarkOp::Press { .. });
        if view.marks.is_none() && !begins {
            return (op == MarkOp::Copy).then(|| DaemonMsg::Copied {
                pane,
                text: String::new(),
                cut: false,
            });
        }
        let marks = view.marks.get_or_insert_with(|| Marks::new(emu, top, live));
        view.marked = true;
        match op {
            MarkOp::Find { pattern, older } => {
                let (at, of) = marks.find(emu, &pattern, older);
                return Some(DaemonMsg::Found { pane, at, of });
            }
            MarkOp::Cursor => marks.cursor(emu),
            MarkOp::Move(motion) => marks.motion(emu, motion),
            MarkOp::Select { lines } => marks.select(emu, lines),
            MarkOp::Unselect => marks.unselect(),
            MarkOp::Press { row, col, unit } => marks.press(emu, row, col, unit),
            MarkOp::Drag { row, col } => marks.drag(emu, row, col),
            MarkOp::Copy => {
                let (text, cut) = marks.copy(emu);
                if let Some(offset) = marks.release(emu) {
                    view.offset = u32::try_from(offset).unwrap_or(u32::MAX);
                    view.counted = Some(emu.pushed());
                }
                return Some(DaemonMsg::Copied { pane, text, cut });
            }
            MarkOp::Clear => {}
        }
        None
    }

    /// Makes the pane's next frame a whole one: the client has asked for one, or a frame made here
    /// did not reach it. What the client asks for is not held back by [`FULL_RETRY_GAP`].
    pub fn resync(&mut self, pane: PaneId) {
        if let Some(view) = self.panes.get_mut(&pane) {
            if let Some(last) = view.last.as_mut() {
                last.rows.clear();
            }
            view.retry_full = None;
        }
    }

    /// A whole picture for this pane was too large to write, and never reached the client. The
    /// client is still waiting for it and cannot ask again by itself, so the hashes are cleared:
    /// the pane stays due, and a later look tries another, no sooner than [`FULL_RETRY_GAP`] from now.
    pub fn full_too_large(&mut self, pane: PaneId, now: Instant) {
        if let Some(view) = self.panes.get_mut(&pane) {
            if let Some(last) = view.last.as_mut() {
                last.rows.clear();
            }
            view.retry_full = Some(now + FULL_RETRY_GAP);
        }
    }

    /// Drops what is kept of a pane that was closed. A `scroll` or a `look` would start it again:
    /// the caller asks for neither when the pane is not there any more.
    pub fn forget(&mut self, pane: PaneId) {
        self.panes.remove(&pane);
    }

    /// The panes something is kept of, shown at the moment or not.
    pub fn known(&self) -> Vec<PaneId> {
        self.panes.keys().copied().collect()
    }

    /// When to look at a pane: `now`, later when the cap holds it back, or `None` while nothing
    /// has moved since the last look.
    pub fn due(&self, pane: PaneId, glance: Glance, now: Instant) -> Option<Instant> {
        let Some((view, last)) = self.panes.get(&pane).and_then(|v| Some((v, v.last.as_ref()?))) else {
            return Some(now);
        };
        // The size compared is the emulator's, so a pane whose emulator is still to be resized
        // stays due until it is.
        let moved = last.rows.is_empty()
            || view.marked
            || (last.rev, last.rest.size, last.rest.others_size) != (glance.rev, glance.size, glance.others_size)
            || last.rest.offset != view.offset;
        let earliest = match view.retry_full {
            Some(at) if last.rows.is_empty() => now.max(last.at + LOOK_GAP).max(at),
            _ => now.max(last.at + LOOK_GAP),
        };
        moved.then_some(earliest)
    }

    /// Copies out of the emulator the picture this client is to see. Cheap to hold a lock for:
    /// the comparison is left to [`Look::diff`], without which the look has no effect.
    ///
    /// A view scrolled back moves up by the rows pushed into the history since the last look, so
    /// it stays on the same text, and is cut to the history there is.
    pub fn look(&mut self, pane: PaneId, glance: Glance, emu: &Emulator) -> Look<'_> {
        let view = self.panes.entry(pane).or_default();
        let pushed = emu.pushed();
        let history = u32::try_from(emu.history()).unwrap_or(u32::MAX);
        view.drop_stale(emu);
        let holding = view.marks.as_mut().filter(|marks| marks.held());
        let offset = match (holding, &view.last) {
            (Some(marks), _) => u32::try_from(marks.offset(emu)).unwrap_or(u32::MAX),
            (None, Some(last)) if view.offset > 0 => {
                let from = view.counted.unwrap_or(last.pushed);
                let since = u32::try_from(pushed.saturating_sub(from)).unwrap_or(u32::MAX);
                view.offset.saturating_add(since)
            }
            (None, _) => view.offset,
        }
        .min(history);
        let mut frame = emu.frame(offset as usize);
        if let Some(marks) = &view.marks {
            marks.paint(emu, pushed as i64 - i64::from(offset), &mut frame);
        }
        Look {
            pane,
            rev: glance.rev,
            pushed,
            rest: Rest {
                size: (frame.rows, frame.cols),
                cursor: frame.cursor,
                history,
                offset,
                others_size: glance.others_size,
            },
            frame,
            view,
        }
    }
}

/// A picture of a pane on its way to one client. It borrows the client's view, so that no step
/// can move the view between the picture and the comparison.
#[must_use = "a look has no effect without `diff`"]
pub struct Look<'a> {
    pane: PaneId,
    view: &'a mut PaneView,
    rev: u64,
    pushed: u64,
    frame: Frame,
    rest: Rest,
}

impl Look<'_> {
    /// The frame that brings the client from the picture it has to this one, or `None` when they
    /// are the same. From here on the client is taken to have it: a frame that is not written
    /// calls for a [`ClientView::resync`].
    ///
    /// Also `None`, and as if there had been no look, within [`LOOK_GAP`] of the last one:
    /// [`ClientView::due`] says when to come back. Rows printed meanwhile are not counted yet,
    /// since a step that arrives is about the picture the client has.
    pub fn diff(self, now: Instant) -> Option<FrameMsg> {
        let Look {
            pane,
            view,
            rev,
            pushed,
            frame,
            rest,
        } = self;
        if view.last.as_ref().is_some_and(|last| now < last.at + LOOK_GAP) {
            return None;
        }
        let rows: Vec<u64> = frame.lines.iter().map(row_hash).collect();
        // A picture of another size is no help: its rows are other rows.
        let had = view
            .last
            .take()
            .filter(|last| !last.rows.is_empty() && last.rest.size == rest.size);
        let lines: Vec<(u16, Row)> = (0..)
            .zip(frame.lines)
            .filter(|(y, _)| {
                let y = usize::from(*y);
                had.as_ref().is_none_or(|had| had.rows[y] != rows[y])
            })
            .collect();
        let same = lines.is_empty() && had.as_ref().is_some_and(|had| had.rest == rest);
        view.offset = rest.offset;
        view.counted = None;
        view.retry_full = None;
        view.marked = false;
        view.last = Some(LastLook {
            at: now,
            rev,
            pushed,
            rows,
            rest,
        });
        if same {
            return None;
        }
        view.seq += 1;
        Some(FrameMsg {
            pane,
            seq: view.seq,
            rows: rest.size.0,
            cols: rest.size.1,
            others_size: rest.others_size,
            full: had.is_none(),
            lines,
            cursor: rest.cursor,
            history: rest.history,
            offset: rest.offset,
        })
    }
}

/// Stands for a row the client has. Two rows with the same hash would leave the old one on the
/// client's screen until that row changes again or the frame is sent whole. With 64 bits that is
/// one change in 2^64: at 60 frames a second of 100 rows, once in about 100 million years. A
/// program that went looking for two such rows would only spoil its own picture.
fn row_hash(row: &Row) -> u64 {
    let mut hasher = DefaultHasher::new();
    row.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Motion, PROTO_MINOR, PickUnit};
    use crate::screen::Screen;

    const PANE: PaneId = 7;

    /// A client's view with a clock of its own.
    struct Client {
        view: ClientView,
        now: Instant,
    }

    impl Client {
        fn new() -> Client {
            Client {
                view: ClientView::default(),
                now: Instant::now(),
            }
        }

        /// What is sent of the pane as `emu` has it, at the earliest moment the cap allows.
        fn diff(&mut self, emu: &Emulator) -> Option<FrameMsg> {
            self.now += LOOK_GAP;
            self.diff_now(emu)
        }

        /// As `diff`, with no time gone by since the last one.
        fn diff_now(&mut self, emu: &Emulator) -> Option<FrameMsg> {
            self.view.look(PANE, glance(0, emu), emu).diff(self.now)
        }

        fn due(&self, glance: Glance) -> Option<Instant> {
            self.view.due(PANE, glance, self.now)
        }
    }

    fn glance(rev: u64, emu: &Emulator) -> Glance {
        let frame = emu.frame(0);
        Glance {
            rev,
            size: (frame.rows, frame.cols),
            others_size: false,
        }
    }

    /// A screen of 4 rows with the lines `1` to `last` printed and the cursor below them, so
    /// that its top row is `last - 2` and its history has `last - 3` rows.
    fn numbered(last: u32, history: usize) -> Emulator {
        let mut emu = Emulator::new(4, 20, history);
        print(&mut emu, 1..=last);
        emu
    }

    fn print(emu: &mut Emulator, lines: impl Iterator<Item = u32>) {
        for i in lines {
            emu.feed(format!("line {i}\r\n").as_bytes());
        }
    }

    fn text(row: &Row) -> String {
        let text: String = row.runs.iter().map(|r| r.text.as_str()).collect();
        text.trim_end().to_string()
    }

    /// The rows sent, as their place and text.
    fn rows(msg: &FrameMsg) -> Vec<(u16, String)> {
        msg.lines.iter().map(|(y, row)| (*y, text(row))).collect()
    }

    /// The text of the top row, which must have been sent.
    fn top(msg: &FrameMsg) -> String {
        let (y, row) = &msg.lines[0];
        assert_eq!(*y, 0, "{msg:?}");
        text(row)
    }

    #[test]
    fn first_send_is_full() {
        let emu = numbered(5, 100);
        let msg = Client::new().diff(&emu).unwrap();
        assert!(msg.full);
        let want = ["line 3", "line 4", "line 5", ""];
        assert_eq!(rows(&msg), (0..).zip(want.map(String::from)).collect::<Vec<_>>());
        assert_eq!((msg.pane, msg.rows, msg.cols), (PANE, 4, 20));
        assert_eq!((msg.cursor, msg.history, msg.offset), (Some((3, 0)), 2, 0));
        assert!(!msg.others_size);
    }

    #[test]
    fn unchanged_rows_are_not_sent() {
        let mut emu = numbered(5, 100);
        let mut client = Client::new();
        client.diff(&emu).unwrap();
        assert_eq!(client.diff(&emu), None);
        // The same text written over itself, and the cursor back where it was.
        emu.feed(b"\x1b7\x1b[1;1Hline 3\x1b8");
        assert_eq!(client.diff(&emu), None);
    }

    #[test]
    fn one_changed_row_sends_one_row() {
        let mut emu = numbered(5, 100);
        let mut client = Client::new();
        client.diff(&emu).unwrap();
        emu.feed(b"\x1b7\x1b[2;1HLINE\x1b8");
        let msg = client.diff(&emu).unwrap();
        assert!(!msg.full);
        assert_eq!(rows(&msg), [(1, "LINE 4".to_string())]);
        // A change of colour is a change too, also when the text is cut into the same runs.
        for colour in [31, 32] {
            emu.feed(format!("\x1b7\x1b[1;1H\x1b[{colour}mline 3\x1b[0m\x1b8").as_bytes());
            assert_eq!(rows(&client.diff(&emu).unwrap()), [(0, "line 3".to_string())]);
        }
        assert_eq!(client.diff(&emu), None);
    }

    #[test]
    fn a_cursor_move_alone_is_sent() {
        let mut emu = numbered(5, 100);
        let mut client = Client::new();
        client.diff(&emu).unwrap();
        emu.feed(b"\x1b[2;5H");
        let msg = client.diff(&emu).unwrap();
        assert_eq!((msg.full, rows(&msg), msg.cursor), (false, vec![], Some((1, 4))));
        emu.feed(b"\x1b[?25l");
        let msg = client.diff(&emu).unwrap();
        assert_eq!((rows(&msg), msg.cursor), (vec![], None));
        assert_eq!(client.diff(&emu), None);
    }

    #[test]
    fn the_history_size_alone_is_sent() {
        let mut emu = numbered(5, 100);
        let mut client = Client::new();
        assert_eq!(client.diff(&emu).unwrap().history, 2);
        // The program clears the history and leaves the screen as it is.
        emu.feed(b"\x1b[3J");
        let msg = client.diff(&emu).unwrap();
        assert_eq!((msg.full, rows(&msg), msg.history), (false, vec![], 0));
    }

    #[test]
    fn a_change_of_whose_size_it_is_alone_is_sent() {
        let emu = numbered(5, 100);
        let mut client = Client::new();
        client.diff(&emu).unwrap();
        let others = Glance {
            others_size: true,
            ..glance(0, &emu)
        };
        client.now += LOOK_GAP;
        assert_eq!(client.due(others), Some(client.now));
        let msg = client.view.look(PANE, others, &emu).diff(client.now).unwrap();
        assert_eq!((msg.full, rows(&msg), msg.others_size), (false, vec![], true));
        assert_eq!(client.due(others), None);
    }

    #[test]
    fn resync_sends_everything() {
        let mut emu = numbered(20, 100);
        let mut client = Client::new();
        client.view.scroll(PANE, 5);
        let before = client.diff(&emu).unwrap();
        // What was printed since the last look still counts for a scrolled view.
        print(&mut emu, 21..=23);
        client.view.resync(PANE);
        let msg = client.diff(&emu).unwrap();
        assert!(msg.full);
        assert_eq!((&msg.lines, msg.offset), (&before.lines, 8));
        assert_eq!(msg.seq, before.seq + 1);
        assert_eq!(client.diff(&emu), None);
    }

    #[test]
    fn a_whole_picture_too_large_is_tried_again_later_until_it_fits() {
        let emu = numbered(5, 100);
        let mut client = Client::new();
        client.diff(&emu).unwrap();
        client.view.full_too_large(PANE, client.now);
        let g = glance(0, &emu);
        // Nothing is sent of the pane until the next try, and no earlier than the gap.
        assert_eq!(client.due(g), Some(client.now + FULL_RETRY_GAP));
        client.now += FULL_RETRY_GAP;
        let frame = client.diff_now(&emu).unwrap();
        assert!(frame.full, "the client has no picture to build on");
        assert_eq!(frame.lines.len(), 4);
        // Too large again: the wait starts over, and an ask from the client skips it.
        client.view.full_too_large(PANE, client.now);
        assert_eq!(client.due(g), Some(client.now + FULL_RETRY_GAP));
        client.view.resync(PANE);
        assert_eq!(client.due(g), Some(client.now + LOOK_GAP));
    }

    #[test]
    fn size_change_forces_full() {
        // Two rows that stay blank, and a cursor that stays at the top left.
        let mut emu = Emulator::new(2, 20, 100);
        let mut client = Client::new();
        client.diff(&emu).unwrap();
        emu.resize(2, 10);
        let msg = client.diff(&emu).unwrap();
        assert_eq!((msg.full, msg.lines.len(), msg.rows, msg.cols), (true, 2, 2, 10));
        emu.resize(3, 10);
        let msg = client.diff(&emu).unwrap();
        assert_eq!((msg.full, msg.lines.len(), msg.rows, msg.cols), (true, 3, 3, 10));
        assert_eq!(client.diff(&emu), None);
    }

    #[test]
    fn offset_is_per_client() {
        let emu = numbered(20, 100);
        let (mut live, mut scrolled) = (Client::new(), Client::new());
        scrolled.view.scroll(PANE, 5);
        let (live, scrolled) = (live.diff(&emu).unwrap(), scrolled.diff(&emu).unwrap());
        assert_eq!((live.offset, top(&live).as_str()), (0, "line 18"));
        assert_eq!((scrolled.offset, top(&scrolled).as_str()), (5, "line 13"));
        assert_eq!(scrolled.cursor, None);
    }

    #[test]
    fn each_pane_has_its_own_state() {
        let emu = numbered(20, 100);
        let mut view = ClientView::default();
        let now = Instant::now();
        let mut first = |pane| view.look(pane, glance(0, &emu), &emu).diff(now).unwrap();
        assert_eq!((first(1).seq, first(2).seq), (1, 1));
        view.scroll(1, 5);
        let mut next = |pane| view.look(pane, glance(0, &emu), &emu).diff(now + LOOK_GAP);
        assert_eq!(next(1).map(|m| (m.seq, m.offset, m.full)), Some((2, 5, false)));
        assert_eq!(next(2), None);
    }

    #[test]
    fn a_scrolled_view_follows_pushed_rows() {
        let mut emu = numbered(20, 100);
        let (mut live, mut scrolled) = (Client::new(), Client::new());
        live.diff(&emu).unwrap();
        scrolled.view.scroll(PANE, 5);
        assert_eq!(top(&scrolled.diff(&emu).unwrap()), "line 13");
        print(&mut emu, 21..=23);
        // The same text, so no row is sent: only the place, for the note on the border.
        let msg = scrolled.diff(&emu).unwrap();
        assert_eq!((msg.full, rows(&msg), msg.offset), (false, vec![], 8));
        assert_eq!(scrolled.diff(&emu), None);
        let msg = live.diff(&emu).unwrap();
        assert_eq!((msg.offset, top(&msg).as_str()), (0, "line 21"));
    }

    #[test]
    fn the_offset_is_clamped_when_history_is_full() {
        let mut emu = numbered(13, 10);
        assert_eq!(emu.history(), 10);
        let mut client = Client::new();
        client.view.scroll(PANE, 8);
        assert_eq!(client.diff(&emu).unwrap().offset, 8);
        print(&mut emu, 14..=18);
        let msg = client.diff(&emu).unwrap();
        // The text it was on is gone: it stays on the oldest there is.
        assert_eq!((msg.offset, msg.history, top(&msg).as_str()), (10, 10, "line 6"));
        // Not at 13 behind the scenes: one step down moves it by one.
        client.view.scroll(PANE, -1);
        assert_eq!(client.diff(&emu).unwrap().offset, 9);
    }

    #[test]
    fn rows_that_look_the_same_still_move_the_count() {
        // With room in the history its size grows, and is sent; a full one leaves nothing to send.
        for (history, sent) in [(1000, true), (10, false)] {
            let mut emu = Emulator::new(4, 20, history);
            emu.feed(&b"same\r\n".repeat(20));
            let mut client = Client::new();
            client.diff(&emu).unwrap();
            emu.feed(&b"same\r\n".repeat(50));
            let msg = client.diff(&emu);
            assert_eq!(msg.map(|m| rows(&m)), sent.then(Vec::new));
            client.view.scroll(PANE, 3);
            assert_eq!(client.diff(&emu).unwrap().offset, 3, "history of {history}");
        }
    }

    #[test]
    fn a_moved_offset_is_sent_when_the_rows_look_the_same() {
        let mut emu = Emulator::new(4, 20, 100);
        emu.feed(&b"same\r\n".repeat(50));
        // No cursor, which would tell the live screen from a scrolled one, nor a blank last row.
        emu.feed(b"same\x1b[?25l");
        let mut client = Client::new();
        client.diff(&emu).unwrap();
        client.view.scroll(PANE, 5);
        let msg = client.diff(&emu).unwrap();
        assert_eq!((rows(&msg), msg.offset), (vec![], 5));
    }

    #[test]
    fn a_step_is_cut_to_the_history() {
        let emu = numbered(20, 100);
        let mut client = Client::new();
        client.diff(&emu).unwrap();
        client.view.scroll(PANE, i32::MAX);
        let msg = client.diff(&emu).unwrap();
        assert_eq!((msg.offset, msg.history, top(&msg).as_str()), (17, 17, "line 1"));
        for up in [1, i32::MAX] {
            client.view.scroll(PANE, up);
            assert_eq!(client.diff(&emu), None, "a step of {up} at the oldest row");
        }
        client.view.scroll(PANE, i32::MIN);
        let msg = client.diff(&emu).unwrap();
        assert_eq!((msg.offset, top(&msg).as_str()), (0, "line 18"));
        client.view.scroll(PANE, -1);
        assert_eq!(client.diff(&emu), None);
    }

    #[test]
    fn steps_between_two_looks_are_cut_one_by_one() {
        let emu = numbered(20, 100);
        let mut client = Client::new();
        // Before the first look the history is not known yet.
        for by in [i32::MAX, i32::MAX, i32::MIN, 2] {
            client.view.scroll(PANE, by);
        }
        assert_eq!(client.diff(&emu).unwrap().offset, 2);
        for by in [i32::MAX, 3, -1] {
            client.view.scroll(PANE, by);
        }
        assert_eq!(client.diff(&emu).unwrap().offset, 16);
        for by in [-100, 4] {
            client.view.scroll(PANE, by);
        }
        assert_eq!(client.diff(&emu).unwrap().offset, 4);
    }

    #[test]
    fn a_step_up_while_output_comes_finds_the_text_above() {
        let mut emu = numbered(20, 100);
        let mut client = Client::new();
        assert_eq!(top(&client.diff(&emu).unwrap()), "line 18");
        print(&mut emu, 21..=24);
        client.view.scroll(PANE, 1);
        let msg = client.diff(&emu).unwrap();
        assert_eq!((msg.offset, top(&msg).as_str()), (5, "line 17"));

        // A change held back was not seen by the client: the step is still about the last frame.
        client.view.to_live(PANE);
        assert_eq!(top(&client.diff(&emu).unwrap()), "line 22");
        print(&mut emu, 25..=28);
        assert_eq!(client.diff_now(&emu), None);
        client.view.scroll(PANE, 1);
        assert_eq!(top(&client.diff(&emu).unwrap()), "line 21");
    }

    #[test]
    fn input_takes_the_view_back_to_the_live_screen() {
        let mut emu = numbered(20, 100);
        let mut client = Client::new();
        client.view.scroll(PANE, 5);
        client.diff(&emu).unwrap();
        print(&mut emu, 21..=23);
        client.view.to_live(PANE);
        let msg = client.diff(&emu).unwrap();
        assert_eq!((msg.offset, top(&msg).as_str()), (0, "line 21"));
        assert!(msg.cursor.is_some());
    }

    #[test]
    fn a_resize_keeps_the_offset_and_cuts_it_to_the_history() {
        // Lines of 15 columns, which take two rows once the screen is 10 wide.
        let mut emu = Emulator::new(4, 20, 100);
        emu.feed(&b"123456789012345\r\n".repeat(20));
        let pushed = emu.pushed();
        let mut client = Client::new();
        client.view.scroll(PANE, 12);
        assert_eq!(client.diff(&emu).unwrap().history, 17);
        // The rows the new width makes are not output: the offset stays the number it was.
        emu.resize(4, 10);
        assert_eq!(emu.pushed(), pushed);
        let msg = client.diff(&emu).unwrap();
        assert_eq!((msg.full, msg.offset, msg.history), (true, 12, 37));
        // A taller screen takes its rows out of the history.
        emu.resize(12, 20);
        let msg = client.diff(&emu).unwrap();
        assert_eq!((msg.full, msg.offset, msg.history), (true, 9, 9));
    }

    #[test]
    fn the_alternate_screen_ends_a_scrolled_view() {
        let mut emu = numbered(20, 100);
        let mut client = Client::new();
        client.view.scroll(PANE, 5);
        client.diff(&emu).unwrap();
        emu.feed(b"\x1b[?1049h\x1b[Hfull screen");
        let msg = client.diff(&emu).unwrap();
        assert_eq!((msg.offset, top(&msg).as_str()), (0, "full screen"));
        emu.feed(b"\x1b[?1049l");
        assert_eq!(client.diff(&emu).unwrap().offset, 0);
    }

    #[test]
    fn seq_grows_by_one_with_each_frame() {
        let mut emu = numbered(5, 100);
        let mut client = Client::new();
        assert_eq!(client.diff(&emu).unwrap().seq, 1);
        assert_eq!(client.diff(&emu), None);
        emu.feed(b"a");
        assert_eq!(client.diff(&emu).unwrap().seq, 2);
        emu.feed(b"b");
        assert_eq!(client.diff_now(&emu), None);
        assert_eq!(client.diff(&emu).unwrap().seq, 3);
    }

    #[test]
    fn a_forgotten_pane_leaves_nothing() {
        let emu = numbered(20, 100);
        let mut client = Client::new();
        client.view.scroll(PANE, 5);
        client.diff(&emu).unwrap();
        client.view.forget(PANE);
        assert!(client.view.panes.is_empty());
        // What a client still sends about it makes no new state.
        client.view.to_live(PANE);
        client.view.resync(PANE);
        assert!(client.view.panes.is_empty());
    }

    #[test]
    fn frames_are_capped_at_60_a_second() {
        let mut emu = Emulator::new(4, 20, 100);
        let mut client = Client::new();
        let start = client.now;
        let second = Duration::from_secs(1);
        let mut frames = Vec::new();
        let mut rev = 0;
        // A sender that wakes at each change and whenever the view told it to come back.
        while client.now < start + second {
            let change = start + second / 100 * rev as u32;
            if client.now == change {
                rev += 1;
                emu.feed(format!("\r{rev}").as_bytes());
            }
            let glance = glance(rev, &emu);
            if client.due(glance) == Some(client.now) {
                frames.extend(client.view.look(PANE, glance, &emu).diff(client.now));
            }
            let due = client.due(glance);
            assert!(due.is_none_or(|due| due > client.now), "due again right after a look");
            let next_change = start + second / 100 * rev as u32;
            client.now = due.map_or(next_change, |due| due.min(next_change));
        }
        assert_eq!(rev, 100);
        assert!((50..=60).contains(&frames.len()), "{} frames", frames.len());
        // The last change is either sent or due.
        let glance = glance(rev, &emu);
        if let Some(due) = client.due(glance) {
            frames.extend(client.view.look(PANE, glance, &emu).diff(due));
        }
        assert_eq!(top(frames.last().unwrap()), "100");
    }

    #[test]
    fn a_held_back_change_says_when_it_is_due() {
        let mut emu = numbered(5, 100);
        let mut client = Client::new();
        let sent_at = client.now;
        assert!(client.diff_now(&emu).is_some());
        emu.feed(b"more");
        client.now += LOOK_GAP / 2;
        assert_eq!(client.diff_now(&emu), None);
        assert_eq!(client.due(glance(1, &emu)), Some(sent_at + LOOK_GAP));
        client.now = sent_at + LOOK_GAP;
        assert_eq!(client.due(glance(1, &emu)), Some(client.now));
        assert_eq!(rows(&client.diff_now(&emu).unwrap()), [(3, "more".to_string())]);
        // Long after the last look, what changes is due at once.
        client.now += LOOK_GAP * 100;
        assert_eq!(client.due(glance(2, &emu)), Some(client.now));
    }

    #[test]
    fn a_pane_is_due_only_when_something_moved() {
        let mut emu = numbered(20, 100);
        let mut client = Client::new();
        assert_eq!(client.due(glance(0, &emu)), Some(client.now), "never looked at");
        client.diff(&emu).unwrap();
        client.now += LOOK_GAP;
        assert_eq!(client.due(glance(0, &emu)), None);
        assert_eq!(client.due(glance(1, &emu)), Some(client.now), "output");
        client.view.scroll(PANE, 1);
        assert_eq!(client.due(glance(0, &emu)), Some(client.now), "a step");
        client.view.scroll(PANE, -1);
        assert_eq!(client.due(glance(0, &emu)), None, "a step up and one down");
        client.view.resync(PANE);
        assert_eq!(client.due(glance(0, &emu)), Some(client.now), "a resync");
        client.diff(&emu).unwrap();
        client.now += LOOK_GAP;

        // The pane has its new size before its emulator has: it stays due until both agree.
        let resized = Glance {
            size: (4, 10),
            ..glance(0, &emu)
        };
        assert_eq!(client.due(resized), Some(client.now), "a resize");
        assert_eq!(client.view.look(PANE, resized, &emu).diff(client.now), None);
        client.now += LOOK_GAP;
        assert_eq!(client.due(resized), Some(client.now), "a resize still under way");
        emu.resize(4, 10);
        assert!(client.diff_now(&emu).unwrap().full);
        assert_eq!(client.due(resized), None);
    }

    #[test]
    fn a_resize_there_and_back_sends_the_rows_it_cut() {
        let mut emu = Emulator::new(8, 40, 100);
        emu.feed(b"one\r\ntwo\r\nthree\r\nfour\r\nfive\r\nsix\x1b[1;1H");
        let mut client = Client::new();
        client.diff(&emu).unwrap();
        // Both between two looks: the size is the one the client has, the rows are not.
        emu.resize(3, 20);
        emu.resize(8, 40);
        client.now += LOOK_GAP;
        // Each raised the revision, as `Pane::resize` does.
        assert_eq!(client.due(glance(2, &emu)), Some(client.now));
        let msg = client.diff_now(&emu).unwrap();
        assert!(!msg.full);
        assert_eq!(rows(&msg), [3, 4, 5].map(|y| (y, String::new())));
    }

    #[test]
    fn the_emulator_is_free_while_the_rows_are_compared() {
        let screen = Screen::new(numbered(5, 100));
        let glance = screen.read(|emu| glance(0, emu)).unwrap();
        let mut client = Client::new();
        let view = &mut client.view;
        let look = screen.try_read(move |emu| view.look(PANE, glance, emu)).unwrap();
        screen.change(|emu| emu.feed(b"later"));
        let msg = look.diff(client.now).unwrap();
        assert_eq!(rows(&msg)[3], (3, String::new()));
    }

    /// A drag over the first row of what the client sees, and the copy of it.
    fn drag_and_copy(client: &mut Client, emu: &Emulator) {
        let unit = PickUnit::Cell;
        client.view.mark(PANE, MarkOp::Press { row: 0, col: 0, unit }, emu);
        client.view.mark(PANE, MarkOp::Drag { row: 0, col: 3 }, emu);
        let said = client.view.mark(PANE, MarkOp::Copy, emu);
        assert!(matches!(said, Some(DaemonMsg::Copied { .. })), "{said:?}");
    }

    #[test]
    fn a_copy_with_the_mouse_leaves_the_view_where_the_client_had_it() {
        let mut emu = numbered(30, 100);
        let mut client = Client::new();
        client.diff(&emu).unwrap();
        // Printed after the last frame and before the press arrives.
        print(&mut emu, 31..=31);
        drag_and_copy(&mut client, &emu);
        client.view.mark(PANE, MarkOp::Clear, &emu);
        print(&mut emu, 32..=36);
        assert_eq!(client.diff(&emu).unwrap().offset, 0, "it was on the live screen");

        // Scrolled back, it stays on the text that was selected, and no further up.
        client.view.scroll(PANE, 5);
        assert_eq!(client.diff(&emu).unwrap().offset, 5);
        print(&mut emu, 37..=38);
        drag_and_copy(&mut client, &emu);
        assert_eq!(client.diff(&emu).unwrap().offset, 7);
        client.view.mark(PANE, MarkOp::Clear, &emu);
        print(&mut emu, 39..=41);
        assert_eq!(client.diff(&emu).unwrap().offset, 10);
    }

    /// What a copy asked for now gives.
    fn copy_of(client: &mut Client, emu: &Emulator) -> String {
        match client.view.mark(PANE, MarkOp::Copy, emu) {
            Some(DaemonMsg::Copied { text, .. }) => text,
            other => panic!("{other:?}"),
        }
    }

    /// A client of protocol 2.`minor` with a selection of the two lines above the cursor.
    fn selecting(minor: u16, emu: &Emulator) -> Client {
        let mut client = Client::new();
        client.view.speaks(minor);
        client.diff(emu).unwrap();
        for op in [
            MarkOp::Move(Motion::Up),
            MarkOp::Select { lines: true },
            MarkOp::Move(Motion::Up),
        ] {
            client.view.mark(PANE, MarkOp::Cursor, emu);
            client.view.mark(PANE, op, emu);
        }
        assert_eq!(copy_of(&mut client, emu), "line 29\nline 30");
        client
    }

    #[test]
    fn marks_dropped_with_their_screen_are_told_once_and_not_gone_on_with() {
        let mut emu = numbered(30, 100);
        let mut client = selecting(PROTO_MINOR, &emu);
        assert_eq!(client.view.unmarked(PANE), None);
        emu.resize(4, 22);
        client.diff(&emu).unwrap();
        let gone = Some(DaemonMsg::Unmarked { pane: PANE });
        assert_eq!(client.view.unmarked(PANE), gone, "noticed at a look");
        assert_eq!(client.view.unmarked(PANE), None);
        // What was on its way goes on with nothing, and copies no other line.
        client.view.mark(PANE, MarkOp::Move(Motion::Up), &emu);
        client.view.mark(PANE, MarkOp::Select { lines: false }, &emu);
        assert_eq!(copy_of(&mut client, &emu), "");
        assert!(client.diff(&emu).is_none_or(|frame| frame.cursor.is_none()));
        // New ones are begun as ever.
        client.view.mark(PANE, MarkOp::Cursor, &emu);
        client.view.mark(PANE, MarkOp::Move(Motion::Up), &emu);
        assert_eq!(copy_of(&mut client, &emu), "line 30");

        // Noticed by what comes before any look, too.
        emu.resize(4, 20);
        assert_eq!(copy_of(&mut client, &emu), "");
        assert_eq!(client.view.unmarked(PANE), gone);
    }

    #[test]
    fn an_older_client_is_not_told_and_nobody_of_a_mark_that_holds_nothing() {
        let mut emu = numbered(30, 100);
        let mut older = selecting(UNMARKED_MINOR - 1, &emu);
        let mut mouse = Client::new();
        mouse.view.speaks(PROTO_MINOR);
        mouse.diff(&emu).unwrap();
        drag_and_copy(&mut mouse, &emu);
        emu.resize(4, 22);
        for client in [&mut older, &mut mouse] {
            client.diff(&emu).unwrap();
            assert_eq!(client.view.unmarked(PANE), None);
        }
    }
}
