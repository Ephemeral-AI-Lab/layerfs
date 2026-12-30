//! The Store side of project.delete: the marker and the retry it makes safe.
//!
//! The marker is the commit point and is written before the caller removes its
//! home entry, so a lost reply is retried by the stack id the caller recorded
//! in its durable intent. A retry reads the marker first: a retired stack
//! reuses the stored deleted_ms, a live stack with no marker redoes the marker
//! with the same deleted_ms and keeps the entry, and an absent stack lets the
//! caller finish removing its entry. This module never resolves a name: the
//! caller has the stack id, and a hidden project has no name to resolve.
use crate::lookup;
use crate::store::Store;
use layerfs_history::records::{GcDeletion, GcIntent};
use layerfs_history::LayerStackId;
use layerfs_protocol::sdk::SdkRefusal;
use std::sync::Arc;

/// What the Store side of project.delete found or did.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Deletion {
    /// The marker was already recorded; its deleted_ms is reused.
    Retired {
        /// The deleted_ms the marker holds.
        deleted_ms: i64,
    },
    /// A live stack was marked with the caller's deleted_ms.
    Marked {
        /// The deleted_ms written.
        deleted_ms: i64,
    },
    /// Neither a live stack nor a marker: the caller removes its stale entry.
    Absent,
}

impl Deletion {
    /// The deleted_ms a project.delete result reports: the marker's when the
    /// stack was already retired, else the requested one.
    pub fn deleted_ms(self, requested: i64) -> i64 {
        match self {
            Self::Retired { deleted_ms } | Self::Marked { deleted_ms } => deleted_ms,
            Self::Absent => requested,
        }
    }
}

/// Records the project.delete marker for stack, in one Store transaction, or
/// classifies why it cannot: retired (the marker is there), live (mark it now),
/// or absent (nothing is there to mark). A repeat is Retired, never a second
/// marker: the caller reuses the marker's deleted_ms.
pub fn delete_stack(
    store: &Arc<Store>,
    stack: LayerStackId,
    deleted_ms: i64,
) -> Result<Deletion, SdkRefusal> {
    let intent = crate::history::gc_admission::project_removal_from_id(stack);
    mark(store, stack, deleted_ms, &intent, false)
}

/// [`delete_stack`] with the operation identity `intent` names. The marker's
/// own admission scan excludes that identity, so a row the caller registered
/// (`registered`) is reused and released once instead of being seen as
/// another removal, and the marker is held by it: a label no longer live
/// refuses before anything is written. An identity registered nowhere, or a
/// provider without admission, writes the marker as before.
pub fn delete_stack_with(
    store: &Arc<Store>,
    stack: LayerStackId,
    deleted_ms: i64,
    intent: &GcIntent,
    registered: bool,
) -> Result<Deletion, SdkRefusal> {
    // Only a registration the caller saw commit names a durable operation.
    mark(store, stack, deleted_ms, intent, registered)
}

fn mark(
    store: &Arc<Store>,
    stack: LayerStackId,
    deleted_ms: i64,
    intent: &GcIntent,
    durable: bool,
) -> Result<Deletion, SdkRefusal> {
    let history = store.history();
    // A registered caller writes its marker held by its own label.
    let marked = if durable {
        history.gc_delete_stack_held(stack, deleted_ms, intent)
    } else {
        history.gc_delete_stack(stack, deleted_ms, intent)
    };
    match marked.map_err(|error| {
        let entity = intent
            .project
            .clone()
            .unwrap_or_else(|| lookup::hex(stack.as_slice()));
        lookup::history_in(
            error,
            intent.scope_kind,
            &entity,
            intent.phase.as_deref(),
            durable.then_some(&intent.op_id),
        )
    })? {
        GcDeletion::Retired { deleted_ms } => Ok(Deletion::Retired { deleted_ms }),
        GcDeletion::Marked { deleted_ms } => Ok(Deletion::Marked { deleted_ms }),
        GcDeletion::Absent => Ok(Deletion::Absent),
    }
}
