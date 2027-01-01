//! layerfs-project#544: an import whose publication carries more files than one
//! read answers, all stored first by another writer.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::{
    chains::{url, Store},
    import_rival_script::{
        an_import_loses_a_large_publication, an_import_loses_to_files_on_bases,
        an_import_refuses_another_role, import_beside,
    },
    race_script::leaf_of,
};
use layerfs_storage::policy::StoragePolicy;

#[test]
fn on_postgresql_an_import_that_loses_a_large_publication_goes_on() {
    let Some(url) = url() else { return };
    let store = Store::with_policy(&url, "import_rival", StoragePolicy::default());
    let other = store.open();
    an_import_loses_a_large_publication(store.handles.storage.clone(), other.storage.clone());
}

#[test]
fn on_postgresql_an_import_refuses_an_object_stored_under_another_role() {
    let Some(url) = url() else { return };
    let store = Store::with_policy(&url, "import_role", StoragePolicy::default());
    let other = store.open();
    an_import_refuses_another_role(store.handles.storage.clone(), other.storage.clone(), 256);
}

/// Calls of a kind that each cost a round trip, once for each part of what was
/// lost and not once for each file.
fn few(calls: &std::collections::BTreeMap<&str, usize>, kind: &str, most: usize) {
    let asked = |(name, count): (&&str, &usize)| name.starts_with(kind).then_some(*count);
    let count: usize = calls.iter().filter_map(asked).sum();
    assert!(count <= most, "{count} {kind}: {calls:?}");
}

#[test]
fn on_postgresql_files_lost_to_longer_chains_are_read_together() {
    let Some(url) = url() else { return };
    // 16 bases are the most a file may stand on by default.
    for (files, bases) in [(1_100, 2), (300, 16)] {
        let store = Store::with_policy(&url, "import_deep", StoragePolicy::default());
        let other = store.open();
        let mine = store.handles.storage.clone();
        let (most, calls) =
            an_import_loses_to_files_on_bases(mine, other.storage.clone(), files, bases);
        assert!(most > 256, "fixture: {most}");
        few(&calls, "locate", 200);
        few(&calls, "read", 200);
    }
}

#[test]
fn on_postgresql_the_values_of_lost_leaves_are_looked_up_together() {
    let Some(url) = url() else { return };
    let store = Store::with_policy(&url, "import_leaves", StoragePolicy::default());
    let other = store.open();
    let leaves: Vec<_> = (0..5_000)
        .map(|leaf| leaf_of(leaf, 3, |row| format!("{leaf} {row}")))
        .collect();
    let (most, calls) = import_beside(
        store.handles.storage.clone(),
        other.storage.clone(),
        &leaves,
        leaves.clone(),
        1,
    );
    assert!(most > 1_000, "fixture: {most}");
    few(&calls, "inode_values", 200);
}
