//! The same retained and retired history goes through both real rebuilds.
//! Check cardinalities alongside the fixtures' identity and receipt assertions.
//! Removing each entry catches duplicate rules and missing tables. A new table
//! must have a rule even if no rows were written to it.
use std::collections::BTreeMap;

pub(crate) type Rows = BTreeMap<String, i64>;

pub(crate) fn check(mut before: Rows, mut after: Rows, backend: &[(&str, i64, i64)]) {
    let common = [
        // Keep store-wide metadata, updating totals and generation.
        ("store_policy", 1, 1),
        ("history_meta", 1, 1),
        ("scope_allocator", 0, 0),
        // Only marked objects, packs, signatures and digest roots survive.
        ("pack", 52, 23),
        ("object_location", 53, 23),
        ("content_signature", 0, 0),
        ("file_digest", 2, 1),
        // Keep reachable history and its lineage, markers and epochs.
        ("layer_stack", 2, 1),
        ("layer", 5, 3),
        ("commit", 5, 3),
        ("branch", 4, 2),
        ("layer_lineage", 5, 3),
        ("commit_lineage", 5, 3),
        ("absorbed", 3, 2),
        ("reach", 3, 2),
        ("branch_retired", 2, 1),
        ("layer_stack_retired", 1, 0),
        ("path_removed", 0, 0),
        ("project_epoch", 2, 1),
        // Clear hints and worklists. This fixture has no retained audit rows.
        ("binding_hint_block", 0, 0),
        ("kept_node", 9, 0),
        ("gc_dead", 0, 0),
        ("gc_op", 0, 0),
        ("gc_intent", 0, 0),
    ];
    for &(name, old, new) in common.iter().chain(backend) {
        assert_eq!(before.remove(name), Some(old), "{name} before rebuild");
        assert_eq!(after.remove(name), Some(new), "{name} after rebuild");
    }
    assert!(before.is_empty(), "unclassified source tables: {before:?}");
    assert!(after.is_empty(), "unclassified rebuilt tables: {after:?}");
}
