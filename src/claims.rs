//! Whose size a pane has when several clients show it (spec §4.4 "Several clients").
//!
//! It is the client that last typed in it or attached showing it. Drawing a pane, or coming to
//! show it, takes the size from nobody, so that two clients at different sizes do not pull it back and forth.

/// The rows and columns a client shows a pane at.
type Size = (u16, u16);

/// The clients that show a pane or have had its size, each named by the number of its connection.
#[derive(Debug, Default)]
pub struct Claims {
    /// The one that claimed the pane last is at the end; those that never claimed it are at the front.
    seats: Vec<Seat>,
    owner: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct Seat {
    client: u64,
    claimed: bool,
    /// `None` while the client does not show the pane.
    shows: Option<Size>,
}

impl Claims {
    /// `client` shows the pane at `size`. It claims the pane when it is `attaching`, or when nobody
    /// has it. Returns `size` when the pane is to take it: that is, when it is the client's to set.
    pub fn show(&mut self, client: u64, size: Size, attaching: bool) -> Option<Size> {
        self.seat(client).shows = Some(size);
        if attaching || self.owner.is_none() {
            self.claim(client);
        }
        (self.owner == Some(client)).then_some(size)
    }

    /// `client` does not show the pane for now. What it claimed stays its own; one that never claimed it
    /// leaves no trace here, and comes to it anew.
    pub fn hide(&mut self, client: u64) {
        if let Some(seat) = self.seats.iter_mut().find(|s| s.client == client) {
            seat.shows = None;
        }
        self.seats.retain(|s| s.claimed || s.shows.is_some());
    }

    /// The size `client` shows the pane at, if it does.
    pub fn shown(&self, client: u64) -> Option<Size> {
        self.seats.iter().find(|s| s.client == client)?.shows
    }

    /// `client` has typed in the pane, or asked for it. Returns the size it shows it at, which the
    /// pane is to take; `None` when it does not show it yet.
    pub fn claim(&mut self, client: u64) -> Option<Size> {
        let mut seat = *self.seat(client);
        seat.claimed = true;
        self.seats.retain(|s| s.client != client);
        self.seats.push(seat);
        self.owner = Some(client);
        seat.shows
    }

    /// `client` is gone. When the size was its own it passes to the one, of those that show the pane,
    /// that claimed it last, or else came to show it last. Returns that one and its size; `None` when
    /// there is nothing to change.
    pub fn leave(&mut self, client: u64) -> Option<(u64, Size)> {
        self.seats.retain(|s| s.client != client);
        if self.owner != Some(client) {
            return None;
        }
        let heir = self.seats.iter().rev().find_map(|s| Some((s.client, s.shows?)));
        self.owner = heir.map(|(client, _)| client);
        heir
    }

    /// Whether the pane's size is that of another client than `client`.
    pub fn is_others(&self, client: u64) -> bool {
        self.owner.is_some_and(|owner| owner != client)
    }

    fn seat(&mut self, client: u64) -> &mut Seat {
        let at = self.seats.iter().position(|s| s.client == client).unwrap_or_else(|| {
            let at = self.seats.iter().take_while(|s| !s.claimed).count();
            let seat = Seat {
                client,
                claimed: false,
                shows: None,
            };
            self.seats.insert(at, seat);
            at
        });
        &mut self.seats[at]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SMALL: Size = (10, 40);
    const WIDE: Size = (40, 120);

    #[test]
    fn a_pane_nobody_has_is_the_first_that_shows_it() {
        let mut claims = Claims::default();
        assert!(!claims.is_others(1));
        assert_eq!(claims.show(1, SMALL, false), Some(SMALL));
        assert_eq!(claims.show(2, WIDE, false), None);
        assert!(!claims.is_others(1) && claims.is_others(2));
        assert_eq!(claims.show(1, WIDE, false), Some(WIDE));
    }

    #[test]
    fn an_owner_that_stops_showing_the_pane_keeps_its_size() {
        let mut claims = Claims::default();
        claims.show(1, SMALL, true);
        claims.hide(1);
        assert_eq!(claims.show(2, WIDE, false), None);
        assert_eq!(claims.show(1, WIDE, false), Some(WIDE));
    }

    #[test]
    fn a_claim_by_one_that_does_not_show_the_pane_takes_it_all_the_same() {
        let mut claims = Claims::default();
        claims.show(1, SMALL, true);
        assert_eq!(claims.claim(2), None);
        assert!(claims.is_others(1) && !claims.is_others(2));
        assert_eq!(claims.show(1, WIDE, false), None);
    }

    #[test]
    fn one_that_never_claimed_a_pane_comes_to_it_anew_each_time_it_shows_it() {
        let mut claims = Claims::default();
        claims.show(1, SMALL, true);
        claims.show(2, (2, 2), false);
        claims.show(3, (3, 3), false);
        claims.hide(2);
        claims.show(2, (2, 2), false);
        assert_eq!(claims.leave(1), Some((2, (2, 2))), "it came to show it last");
    }

    #[test]
    fn a_claim_before_the_pane_is_shown_counts() {
        let mut claims = Claims::default();
        assert_eq!(claims.claim(1), None);
        assert_eq!(claims.show(2, SMALL, false), None);
        assert_eq!(claims.show(1, WIDE, false), Some(WIDE));
    }

    #[test]
    fn what_is_left_goes_to_the_latest_claim_among_those_that_show_it() {
        let mut claims = Claims::default();
        claims.show(1, (1, 1), true);
        claims.show(2, (2, 2), true);
        claims.show(3, (3, 3), true);
        // Two that came to it later and never claimed it: behind all that did.
        claims.show(4, (4, 4), false);
        claims.show(5, (5, 5), false);
        claims.claim(1);
        claims.hide(3);
        assert_eq!(claims.leave(2), None, "it was not the one that had it");
        assert_eq!(
            claims.leave(1),
            Some((5, (5, 5))),
            "of those left, none that claimed shows it"
        );
        assert_eq!(claims.leave(5), Some((4, (4, 4))));
        claims.show(3, (3, 3), false);
        assert_eq!(claims.leave(4), Some((3, (3, 3))));
        assert_eq!(claims.leave(3), None);
        assert!(!claims.is_others(9), "nobody has it now");
    }

    #[test]
    fn a_claim_goes_before_one_that_only_shows_it() {
        let mut claims = Claims::default();
        claims.show(1, SMALL, true);
        claims.show(2, WIDE, true);
        claims.show(3, (3, 3), false);
        assert_eq!(claims.leave(2), Some((1, SMALL)));
    }
}
