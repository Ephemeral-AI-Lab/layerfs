//! `branch.remove`: soft-remove one Branch through its Store marker.
//!
//! The marker is written by the catalog in one transaction that also admits
//! the Branch scope: a live mount is `MountsActive`, a live operation is
//! `Busy`, and an uncertain owner is `Unresolved`.
//!
//! The call's own retire-phase intent is registered *before* that marker, in
//! its own write transaction: a row written inside the marker transaction
//! commits atomically with the marker and could never be seen by a concurrent
//! remove. It is released after the marker, so a concurrent remove meets it as
//! `Busy` with `phase: "retire"` (spec §4.4, §5.1).
use super::MAIN;
use crate::lookup::{self as args, refuse, Answer};
use crate::store::Store;
use layerfs_history::{GcScopeKind, LayerStackRecord};
use layerfs_protocol::sdk::SdkValue;
use std::sync::Arc;

/// `branch.remove(project, branch)`: `{kind: "Removed", project, branch, removed_ms}`.
pub fn remove(store: &Arc<Store>, stack: &LayerStackRecord, name: &str) -> Answer {
    if name == MAIN {
        return Err(refuse(
            "ReservedName",
            "\"main\" names the project's main line",
            SdkValue::Map(Vec::new()),
        ));
    }
    let branch = args::branch(store, stack, name)?;
    let removed_ms = now_ms();
    let intent = crate::history::gc_admission::branch_removal(stack, &branch);
    let catalog = store.history();
    let entity = branch.name.as_str();
    // A provider without admission still writes the marker: its register is
    // `Unsupported(NO_ADMISSION)`, and there is nothing to release afterwards.
    // Any other `Unsupported` (a pooled connection) refuses (#776 C1).
    let admitted = match catalog.gc_register(&intent) {
        Ok(()) => true,
        Err(error) if error.no_admission() => false,
        // The row's durability is unknown, so no durable op is named. One that
        // a lost reply left is given up.
        Err(error) => {
            if error.unknown() {
                let _ = catalog.gc_release_lost(&intent.op_id);
            }
            return Err(args::history_in(
                error,
                GcScopeKind::Branch,
                entity,
                None,
                None,
            ));
        }
    };
    // A durable op is known only after the registration committed; without
    // one the §10 A6 detail leaves both phase and op null.
    let (phase, durable) = if admitted {
        (Some("retire"), Some(&intent.op_id))
    } else {
        (None, None)
    };
    // A registered call writes its marker held by its own label. Release on
    // every exit path after a successful registration. Once the marker is
    // written, only an unknown release is still answered.
    let written = if admitted {
        catalog.gc_remove_branch_held(branch.id, removed_ms, &intent)
    } else {
        catalog.gc_remove_branch(branch.id, removed_ms, &intent)
    };
    let removed = written
        .map_err(|error| args::history_in(error, GcScopeKind::Branch, entity, phase, durable));
    let settled = if admitted {
        crate::history::gc_admission::release_landed(catalog, &intent.op_id)
            .map_err(|error| args::history_in(error, GcScopeKind::Branch, entity, phase, durable))
    } else {
        Ok(())
    };
    removed?;
    settled?;
    Ok(SdkValue::map([
        ("kind", SdkValue::text("Removed")),
        ("project", SdkValue::text(stack.name.as_str())),
        ("branch", SdkValue::text(branch.name.as_str())),
        ("removed_ms", SdkValue::Int(removed_ms)),
    ]))
}

use layerfs_os::clock::wrapping_ms as now_ms;
