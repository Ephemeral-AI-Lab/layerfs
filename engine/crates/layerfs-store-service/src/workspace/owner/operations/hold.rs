//! A merged Commit's hold on its mutations.
use super::super::state::Shared;
use crate::{OwnerClient, OwnerError};
use layerfs_overlay::OverlayError;
use layerfs_vfs::Route;
use std::sync::{Arc, Weak};

/// Held while it lives: the Workspace's mutations wait (the frontier wait
/// of `owner.rs`, lock released) until it is dropped. A merged Commit takes
/// it before it checks the active rows and keeps it through its publication
/// and install, so no row it checked changes before the new base is in
/// place (`store/live.rs`). It holds no lock and runs no job; other jobs,
/// the install among them, run as usual. It keeps no connection alive: a
/// Workspace retired meanwhile is released as it would be without it.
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
        shared.hand_back();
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
