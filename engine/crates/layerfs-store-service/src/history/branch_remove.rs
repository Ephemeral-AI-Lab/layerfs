//! `branch.remove`: admission and the marker share one transaction.
//! No retire row survives a lost reply. A concurrent remove that reaches
//! the lane after the marker sees a missing Branch.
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
    store
        .history()
        .gc_remove_branch(branch.id, removed_ms, &intent)
        .map_err(|error| args::history_in(error, GcScopeKind::Branch, name, None, None))?;
    Ok(SdkValue::map([
        ("kind", SdkValue::text("Removed")),
        ("project", SdkValue::text(stack.name.as_str())),
        ("branch", SdkValue::text(branch.name.as_str())),
        ("removed_ms", SdkValue::Int(removed_ms)),
    ]))
}

use layerfs_os::clock::wrapping_ms as now_ms;
