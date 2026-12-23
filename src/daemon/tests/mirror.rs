//! What a client makes of the frames it is sent, by the rules of the spec (§4.4 "Frames").

use crate::frame::{Frame, Row};
use crate::proto::{FrameMsg, PaneId};
use std::collections::HashMap;

/// The panes as one client has them. A frame that it could not use fails the test it comes in.
#[derive(Default)]
pub struct Mirror {
    panes: HashMap<PaneId, Picture>,
}

/// What a client has of one pane.
#[derive(Clone, Debug)]
pub struct Picture {
    pub frame: Frame,
    pub history: u32,
    pub offset: u32,
    /// Whether another client gave the pane this size.
    pub others_size: bool,
    /// The last frame's.
    pub seq: u64,
    pub full: bool,
    /// How many rows the last frame had.
    pub sent: usize,
}

impl Mirror {
    pub fn get(&self, pane: PaneId) -> Option<&Picture> {
        self.panes.get(&pane)
    }

    /// Puts `msg` over the picture there is, after checking that it can be.
    pub fn apply(&mut self, msg: &FrameMsg) {
        let had = self.panes.remove(&msg.pane);
        let what = format!("pane {} frame {}", msg.pane, msg.seq);
        assert_eq!(msg.seq, had.as_ref().map_or(1, |p| p.seq + 1), "{what}: one is missing");
        assert!(msg.offset <= msg.history, "{what}: {} of {}", msg.offset, msg.history);
        if let Some((y, x)) = msg.cursor {
            assert!(
                y < msg.rows && x < msg.cols && msg.offset == 0,
                "{what}: cursor {y}, {x}"
            );
        }
        let places: Vec<u16> = msg.lines.iter().map(|(y, _)| *y).collect();
        assert!(places.is_sorted_by(|a, b| a < b), "{what}: {places:?}");
        for (y, row) in &msg.lines {
            let width: u32 = row.runs.iter().map(|r| u32::from(r.width)).sum();
            assert!(*y < msg.rows && width == u32::from(msg.cols), "{what}: row {y}");
        }
        let mut lines = if msg.full {
            assert_eq!(places.len(), usize::from(msg.rows), "{what}: full with rows missing");
            vec![Row::default(); usize::from(msg.rows)]
        } else {
            let had = had.unwrap_or_else(|| panic!("{what}: a part of nothing"));
            let size = (had.frame.rows, had.frame.cols);
            assert_eq!(size, (msg.rows, msg.cols), "{what}: a part of another size");
            had.frame.lines
        };
        for (y, row) in &msg.lines {
            lines[usize::from(*y)] = row.clone();
        }
        let picture = Picture {
            frame: Frame {
                rows: msg.rows,
                cols: msg.cols,
                lines,
                cursor: msg.cursor,
            },
            history: msg.history,
            offset: msg.offset,
            others_size: msg.others_size,
            seq: msg.seq,
            full: msg.full,
            sent: msg.lines.len(),
        };
        self.panes.insert(msg.pane, picture);
    }
}

impl Picture {
    pub fn size(&self) -> (u16, u16) {
        (self.frame.rows, self.frame.cols)
    }

    /// The text of each row, without what is blank at its end.
    pub fn rows(&self) -> Vec<String> {
        let text = |row: &Row| row.runs.iter().map(|r| r.text.as_str()).collect::<String>();
        self.frame
            .lines
            .iter()
            .map(|r| text(r).trim_end().to_string())
            .collect()
    }

    pub fn has(&self, row: &str) -> bool {
        self.rows().iter().any(|r| r == row)
    }

    pub fn top(&self) -> String {
        self.rows().swap_remove(0)
    }

    /// The last row that is not blank.
    pub fn last(&self) -> String {
        let rows = self.rows();
        rows.into_iter().rfind(|r| !r.is_empty()).unwrap_or_default()
    }
}
