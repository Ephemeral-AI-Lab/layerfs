//! A terminal unmount's hold on a Workspace's queued maintenance (#679), a
//! Commit's hold on it from its capture to the release of its last captured
//! reader (#469 Step 9), and a merged Commit's hold on its mutations.
//!
//! A Commit's hold keeps every step off the rows its capture and its
//! readers read, whatever else the Workspace does meanwhile: a forced
//! unmount that revokes or detaches it does not end the hold, which goes
//! only with the Commit's custody of its captured owners. Dropping it hands
//! nothing over that the Commit's releases left for after its answer.
//!
//! The reclamation a Commit leaves queued drops rows of the Workspace's own
//! overlay file, which terminal close deletes as a whole. While a hold is
//! taken, neither the reclaim thread nor a mutation runs a further step: the
//! unmount pays only for its own work. Dropping the last hold runs nothing on
//! its thread; it hands the queue back to the reclaim thread, so a Workspace
//! that stays bound (a refused unmount) still reclaims while idle.
use super::super::state::{Shared, DEFERRED};
use crate::{OwnerClient, OwnerError};
use layerfs_overlay::OverlayError;
use layerfs_vfs::Route;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

/// Held while it lives. It keeps no connection alive: a Workspace retired
/// meanwhile is released as it would be without it.
#[derive(Debug)]
#[must_use = "the hold ends when it is dropped"]
pub struct MaintenanceHold {
    shared: Weak<Shared>,
    /// A terminal hold's end hands the whole queue over; a Commit's leaves
    /// what its deferred releases readied for `reclaim`.
    hands_over: bool,
}
impl OwnerClient {
    /// Holds the queued maintenance of the Workspace at `route` until the
    /// returned hold is dropped. Holds count, so concurrent ones nest.
    pub fn hold_maintenance(&self, route: Route) -> Result<MaintenanceHold, OwnerError> {
        self.hold(route, true)
    }
    /// A Commit's hold, taken once its capture is admitted.
    pub(crate) fn hold_capture(&self, route: Route) -> Result<MaintenanceHold, OwnerError> {
        self.hold(route, false)
    }
    fn hold(&self, route: Route, hands_over: bool) -> Result<MaintenanceHold, OwnerError> {
        if let Some(pool) = self.roster() {
            return pool.client(route.namespace())?.hold(route, hands_over);
        }
        let shared = self.connection()?;
        if shared.route.get() != Some(&route) {
            return Err(OwnerError::Overlay(OverlayError::Stale));
        }
        // No lock: the reclaim thread retakes the Workspace lock step after
        // step, and the hold must land while it runs.
        shared.held.fetch_add(1, Ordering::AcqRel);
        Ok(MaintenanceHold {
            shared: Arc::downgrade(shared),
            hands_over,
        })
    }
}
/// Held while it lives: the Workspace's mutations wait (the frontier wait
/// of `owner.rs`, lock released) until it is dropped. A merged Commit takes
/// it before it checks the active rows and keeps it through its publication
/// and install, so no row it checked changes before the new base is in
/// place (`store/live.rs`). It holds no lock and runs no job; other jobs,
/// the install among them, run as usual. Like [`MaintenanceHold`] it keeps
/// no connection alive.
#[must_use = "mutations resume when it is dropped"]
pub struct MutationHold {
    shared: Weak<Shared>,
}
impl OwnerClient {
    /// Holds the mutations of the Workspace at `route` until the returned
    /// hold is dropped. A mutation already running finishes first: the hold
    /// is taken under the Workspace lock. Holds count, so they nest.
    pub fn hold_mutations(&self, route: Route) -> Result<MutationHold, OwnerError> {
        if let Some(pool) = self.roster() {
            return pool.client(route.namespace())?.hold_mutations(route);
        }
        let shared = self.connection()?;
        if shared.route.get() != Some(&route) {
            return Err(OwnerError::Overlay(OverlayError::Stale));
        }
        let mut state =
            shared.foreground(|| shared.state.lock().unwrap_or_else(|e| e.into_inner()));
        state.mutation_holds += 1;
        drop(state);
        shared.hand_back(false);
        Ok(MutationHold {
            shared: Arc::downgrade(shared),
        })
    }
}
impl Drop for MutationHold {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.upgrade() {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.mutation_holds -= 1;
            shared.leave(state);
        }
    }
}
impl Drop for MaintenanceHold {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.upgrade() {
            // The last hold ends: the marks above the count stay.
            if shared.held.fetch_sub(1, Ordering::AcqRel) & (DEFERRED - 1) == 1 {
                if self.hands_over {
                    shared.hand_over();
                } else {
                    shared.hand_back(true);
                }
            }
        }
    }
}
