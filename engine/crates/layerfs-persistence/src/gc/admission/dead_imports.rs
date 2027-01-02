//! The labels that imports which are over left in a SQLite Store: a compaction
//! clears them under the lane, before its own admission.
use super::intents::{
    parse_runtime, process_gone, query, release_in, OwnerView, ALL_STORE, EMPTY_OP,
};
use crate::history::{params, provider::HistoryProvider};
use layerfs_history::error::HistoryResult;
use layerfs_history::records::{GcIntent, GcIntentKind};

impl OwnerView {
    /// Whether the owner of a label in a Store that only this kernel can hold
    /// open is proven gone by its process alone, whatever boot it recorded: a
    /// boot id that could not be read, or a macOS fallback, says nothing. Its
    /// PID namespace must be this one, which Linux always names.
    fn process_dead(&self, intent: &GcIntent) -> bool {
        let owner = intent.owner_runtime.as_deref().and_then(parse_runtime);
        owner.is_some_and(|(pid, start, namespace)| {
            namespace == self.namespace
                && (namespace.is_some() || cfg!(target_os = "macos"))
                && process_gone(pid, start)
        })
    }
}

/// Deletes the label of every import that is over. An `uncertain` one is,
/// whoever owns it: an import marks its label only once it has ended and could
/// not release it. Should another program mark that of a running one, an
/// import of this version publishes nothing any more: its publication asks for
/// a `live` label. No command clears such a label of an import that made no
/// Branch, so it would block a SQLite Store's compaction for good. A `live` one
/// is over when its process is proven gone. Another boot is no proof: containers
/// can have boot ids of their own on one kernel, so that label is left to the
/// registration, which clears it when the Store is rebuilt. The caller holds the
/// lane.
pub(crate) fn release_dead_imports(provider: &HistoryProvider) -> HistoryResult<()> {
    let owners = OwnerView::now();
    let mut dead = provider.read(|tx| query(tx, ALL_STORE, params![EMPTY_OP.to_vec()]))?;
    dead.retain(|intent| {
        intent.kind == GcIntentKind::Init && (intent.uncertain || owners.process_dead(intent))
    });
    if dead.is_empty() {
        return Ok(());
    }
    provider.write(|tx| dead.iter().try_for_each(|i| release_in(tx, &i.op_id)))
}

/// Whether a label is left of an import that the registration would not prove
/// dead either. Another boot is proof here, though not for the label above: an
/// older import that still runs in a container with a boot id of its own fails
/// without its rows, publishes nothing and can be run again, as it did when a
/// compaction by its own version took them. The caller holds the lane.
pub(crate) fn import_may_live(provider: &HistoryProvider) -> HistoryResult<bool> {
    let owners = OwnerView::now();
    let labels = provider.read(|tx| query(tx, ALL_STORE, params![EMPTY_OP.to_vec()]))?;
    Ok(labels
        .iter()
        .any(|intent| intent.kind == GcIntentKind::Init && !owners.dead(intent, false)))
}
