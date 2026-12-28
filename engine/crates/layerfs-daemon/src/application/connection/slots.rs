//! Bounded control-connection admission with one flat limit.

/// One admitted control slot index.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SlotTicket {
    pub index: usize,
}

/// Current and maximum open control connections.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SlotCounts {
    pub open: usize,
    pub limit: usize,
}

/// Bounded occupancy table for control connections.
pub struct Slots {
    occupied: Vec<bool>,
    open: usize,
}

impl Slots {
    pub fn new(limit: usize) -> Self {
        Self {
            occupied: vec![false; limit],
            open: 0,
        }
    }

    /// Claims one vacant slot, or `None` when all `limit` connections are open.
    pub fn admit(&mut self) -> Option<SlotTicket> {
        let index = self.occupied.iter().position(|used| !*used)?;
        self.occupied[index] = true;
        self.open += 1;
        Some(SlotTicket { index })
    }

    /// Releases `ticket`'s slot. A stale or duplicate finish changes nothing.
    pub fn finish(&mut self, ticket: SlotTicket) -> bool {
        let Some(used) = self.occupied.get_mut(ticket.index) else {
            return false;
        };
        if !*used {
            return false;
        }
        *used = false;
        self.open -= 1;
        true
    }

    /// Open connections and the configured limit.
    pub fn counts(&self) -> SlotCounts {
        SlotCounts {
            open: self.open,
            limit: self.occupied.len(),
        }
    }
}
