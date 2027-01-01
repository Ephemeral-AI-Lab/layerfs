//! The counts of one writer (`layerfs-storage/tests/support/chain_counts.rs`,
//! #1477) on real SQLite and PostgreSQL. On PostgreSQL also with ancestor lists
//! that are gone, or say that a delta is whole.
//!
//! A Save reads otherwise where the provider answers many chains at once
//! (`PackPersistence::batched_chain_reads`), and what it counted it may have
//! read there: PostgreSQL has the whole script. SQLite does not, as the Store in
//! memory of the core's `tests/save/chain_counts.rs`, which has all of it too,
//! so SQLite has the random histories alone.
use crate::chain_count_script::{
    climb, emptied, evicted, made_again, none, random, randoms, Alone, DEEP, KINDS, TABLED,
};
use crate::chains::{empty, url, Store};
use crate::take::Take;
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    PersistenceConfig, SqliteAcquisitionSchema, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::policy::StoragePolicy;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Mutex,
};

fn on_sqlite(run: impl FnOnce(Alone) -> Vec<String>) -> Vec<String> {
    static NTH: AtomicUsize = AtomicUsize::new(0);
    let nth = NTH.fetch_add(1, Ordering::SeqCst);
    let name = format!("lfs1477-{}-{nth}", std::process::id());
    let dir = std::env::temp_dir().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let config = PersistenceConfig::sqlite(dir.join("store.sqlite"))
        .with_sqlite_profile(SqlitePersistenceProfile::Normal)
        .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
    let catalog = HistoryCatalogConfig {
        binding_key: b"counts".to_vec(),
        cursor_key: [7; 32],
        incarnation: 1,
    };
    let handles = SqliteHandles::create(config, StoragePolicy::default(), &catalog).unwrap();
    let broken = run(Alone::new(handles.storage.clone(), false));
    drop(handles);
    let _ = std::fs::remove_dir_all(&dir);
    broken
}
/// Every one of `runs` on a Store of its own, by its tag: the same one, emptied
/// before each, on a session that knows nothing of the others. `run` gets what
/// makes the lists of some rows wrong.
fn on_postgresql<T: Copy>(
    tag: &str,
    runs: impl IntoIterator<Item = T>,
    run: impl Fn(Alone, T, &dyn Fn(u64)) -> Vec<String>,
) -> Vec<String> {
    let Some(url) = url() else {
        return Vec::new();
    };
    let store = Store::with_policy(&url, &format!("counts_{tag}"), StoragePolicy::default());
    let admin = Mutex::new(store.admin());
    let disturb = |dice: u64| {
        let list = ["NULL", "''::bytea"][(dice % 2) as usize];
        let some = dice / 2 % 3;
        let sql = format!(
            "UPDATE object_location SET ancestors = {list} WHERE get_byte(object_id, 0) % 3 = {some}"
        );
        admin.lock().unwrap().batch_execute(&sql).unwrap();
    };
    let one = |this: T| {
        empty(&mut admin.lock().unwrap());
        let session = store.open();
        run(Alone::new(session.storage.clone(), false), this, &disturb)
    };
    runs.into_iter().flat_map(one).collect()
}

/// Each of `kinds` by a plain Save and a captured one.
fn both(kinds: usize) -> impl Iterator<Item = (usize, bool)> {
    (0..kinds).flat_map(|kind| [(kind, false), (kind, true)])
}
#[test]
fn postgresql_a_chain_past_its_cap_is_counted_as_stored() {
    let run = |alone, (kind, captured), _: &dyn Fn(u64)| climb(alone, kind, captured);
    let runs = Take::Whole.of("climb", both(KINDS));
    none(on_postgresql("climb", runs, run));
}
#[test]
fn postgresql_a_save_made_again_counts_as_stored() {
    let run = |alone, (kind, captured), _: &dyn Fn(u64)| made_again(alone, kind, captured);
    let runs = Take::Whole.of("again", both(DEEP));
    none(on_postgresql("again", runs, run));
}
/// The places of a walk. Plain Saves and captured ones alternate, so that
/// chunks and leaves, whose walks have nine places, have each both ways when every
/// step runs.
fn emptied_everywhere(role: usize) {
    let run =
        |alone, role: usize, _: &dyn Fn(u64)| emptied(alone, TABLED[role], 0..18, Take::Listed);
    none(on_postgresql(&format!("emptied_{role}"), [role], run));
}
#[test]
fn postgresql_a_table_emptied_within_a_walk_of_files() {
    emptied_everywhere(0);
}
#[test]
fn postgresql_a_table_emptied_within_a_walk_of_chunks() {
    emptied_everywhere(1);
}
#[test]
fn postgresql_a_table_emptied_within_a_walk_of_leaves() {
    emptied_everywhere(2);
}
/// One kind of each length of page, and a leaf.
#[test]
fn postgresql_a_memo_smaller_than_the_chains_counts_as_stored() {
    let run = |alone, kind, _: &dyn Fn(u64)| evicted(alone, kind);
    let kinds = Take::Whole.of("evicted", [4, 8, 9, 10]);
    none(on_postgresql("evicted", kinds, run));
}
/// All the kinds, Saves refused and made again, and handles kept and new.
#[test]
fn sqlite_random_histories_count_as_stored() {
    let run = |seed| on_sqlite(|alone| random(alone, seed, None));
    randoms("sqlite", 0..12, Take::Whole, run);
}
#[test]
fn postgresql_random_histories_count_as_stored() {
    if url().is_none() {
        return;
    }
    let run = |alone, seed, disturb: &dyn Fn(u64)| random(alone, seed, Some(disturb));
    randoms("postgresql", 0..12, Take::Listed, |seed| {
        on_postgresql("random", [seed], run)
    });
}
