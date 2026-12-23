//! How a deck comes to a daemon.

use super::{Link, Opened};
use crate::ctl::{ANSWER, END, wait_until_gone};
use crate::proto::TermCaps;
use crate::runtime::{Connected, Place, looked_in};
use crate::wake::Wake;
use anyhow::{Result, ensure};
use std::sync::Arc;
use std::time::Instant;

/// Attaches to the daemon at `place` that `connect` finds or starts. When that one is leaving, `connect`
/// is asked again as soon as it is gone, as if it had not been there (spec §4.4). Returns the link and
/// whether the daemon was started for it.
pub fn attach(
    place: &Place,
    term: TermCaps,
    dirty: &Arc<Wake>,
    mut connect: impl FnMut() -> Result<Connected>,
) -> Result<(Link, bool)> {
    let until = Instant::now() + END;
    loop {
        let Connected { conn, started } = connect()?;
        match Link::open(conn, place.socket(), term, ANSWER, dirty.clone())? {
            Opened::Attached(link) => return Ok((link, started)),
            Opened::Leaving(socket) => {
                let left = until.saturating_duration_since(Instant::now());
                ensure!(
                    !left.is_zero(),
                    "one daemon after the other is leaving ({})",
                    looked_in(place.socket())
                );
                wait_until_gone(place, socket, left)?;
            }
        }
    }
}
