//! Bounded control-connection admission with one ordinary limit and a separate one-shot recovery slot.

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
    reserved: bool,
}

impl Slots {
    pub fn new(limit: usize) -> Self {
        Self {
            occupied: vec![false; limit],
            open: 0,
            reserved: false,
        }
    }

    /// Claims one vacant slot, or `None` when all `limit` connections are open.
    pub fn admit(&mut self) -> Option<SlotTicket> {
        let index = self.occupied.iter().position(|used| !*used)?;
        self.occupied[index] = true;
        self.open += 1;
        Some(SlotTicket { index })
    }

    /// Claim the single extra socket. It serves installation before readiness.
    pub fn reserve(&mut self) -> Option<SlotTicket> {
        if self.reserved {
            return None;
        }
        self.reserved = true;
        Some(SlotTicket {
            index: self.occupied.len(),
        })
    }

    /// Releases `ticket`'s slot. A duplicate finish before reuse changes nothing.
    pub fn finish(&mut self, ticket: SlotTicket) -> bool {
        if ticket.index == self.occupied.len() {
            return std::mem::take(&mut self.reserved);
        }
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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlotClass {
    Pool,
    Reserved,
}

/// The recovery operation set the reserved slot serves once the daemon is
/// ControlReady (#547 slice 3): revocation, detach, release, status, the operator read
/// model, plus the writeback drain an unmount
/// may need. Everything else is refused `Capacity`
/// and the connection is closed.
pub fn recovery_request(request: &layerfs_protocol::daemon::Request) -> bool {
    use layerfs_protocol::daemon::Request;
    match request {
        Request::Status(_)
        | Request::ResumeRelease(_)
        | Request::RevokeForUnmount(_)
        | Request::DetachRevoked(_, _)
        | Request::Drain(_) => true,
        Request::Sdk(call) => call.method == layerfs_protocol::daemon::OPERATION,
        _ => false,
    }
}
