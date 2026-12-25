//! The counts of one writer (`layerfs-storage/tests/support/chain_counts.rs`,
//! #1477) on real SQLite and PostgreSQL. On PostgreSQL also with ancestor lists
//! that are gone, or say that a delta is whole.
use crate::chain_count_script::{
    climb, each, emptied, evicted, made_again, none, random, randoms, Alone, DEEP, KINDS, TABLED,
};
use crate::chains::{url, Store};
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
/// `run` gets what makes the lists of some rows wrong.
fn on_postgresql(tag: &str, run: impl FnOnce(Alone, &dyn Fn(u64)) -> Vec<String>) -> Vec<String> {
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
    run(Alone::new(store.handles.storage.clone(), false), &disturb)
}

/// Those of `kinds` that can be at the cap.
fn deep(kinds: std::ops::Range<usize>) -> std::ops::Range<usize> {
    kinds.start..kinds.end.min(DEEP)
}
macro_rules! by_kind { ($($name:ident: $kinds:expr;)*) => { $(mod $name {
    use super::*;
    #[test]
    fn sqlite_a_chain_past_its_cap_is_counted_as_stored() {
        none(each($kinds, |kind, captured| on_sqlite(|alone| climb(alone, kind, captured))));
    }
    #[test]
    fn sqlite_a_save_made_again_counts_as_stored() {
        let again = |kind, captured| on_sqlite(|alone| made_again(alone, kind, captured));
        none(each(deep($kinds), again));
    }
    #[test]
    fn postgresql_a_chain_past_its_cap_is_counted_as_stored() {
        none(each($kinds, |kind, captured| {
            let tag = format!("climb_{kind}_{captured}");
            on_postgresql(&tag, |alone, _| climb(alone, kind, captured))
        }));
    }
    #[test]
    fn postgresql_a_save_made_again_counts_as_stored() {
        none(each(deep($kinds), |kind, captured| {
            let tag = format!("again_{kind}_{captured}");
            on_postgresql(&tag, |alone, _| made_again(alone, kind, captured))
        }));
    }
})* } }
by_kind! { files: 0..2; chunks: 2..4; directories: 4..7; extents: 7..9; inodes: 9..KINDS; }

/// The kinds whose chains the memo test makes: one of each length of page.
const HELD: [usize; 4] = [4, 8, 9, 10];

/// Every place of a walk, in two halves for each role: these are the longest.
macro_rules! emptied_at { ($($name:ident: $role:expr, $places:expr;)*) => { $(mod $name {
    use super::*;
    #[test]
    fn sqlite_a_table_emptied_within_a_walk() {
        none(on_sqlite(|alone| emptied(alone, TABLED[$role], $places)));
    }
    #[test]
    fn postgresql_a_table_emptied_within_a_walk() {
        let run = |alone, _: &dyn Fn(u64)| emptied(alone, TABLED[$role], $places);
        none(on_postgresql(concat!("emptied_", stringify!($name)), run));
    }
})* } }
emptied_at! {
    files_1: 0, 0..9;
    files_2: 0, 9..18;
    chunks_1: 1, 0..9;
    chunks_2: 1, 9..18;
    leaves_1: 2, 0..9;
    leaves_2: 2, 9..18;
}
#[test]
fn sqlite_a_memo_smaller_than_the_chains_counts_as_stored() {
    let run = |kind| on_sqlite(|alone| evicted(alone, kind));
    none(HELD.into_iter().flat_map(run).collect());
}
#[test]
fn postgresql_a_memo_smaller_than_the_chains_counts_as_stored() {
    let run = |kind| on_postgresql(&format!("evicted_{kind}"), |alone, _| evicted(alone, kind));
    none(HELD.into_iter().flat_map(run).collect());
}
#[test]
fn sqlite_random_histories_count_as_stored() {
    let run = |seed| on_sqlite(|alone| random(alone, seed, None));
    randoms("sqlite", 0..12, run);
}
#[test]
fn postgresql_random_histories_count_as_stored() {
    randoms("postgresql", 0..12, |seed| {
        let run = |alone: Alone, disturb: &dyn Fn(u64)| random(alone, seed, Some(disturb));
        on_postgresql(&format!("random_{seed}"), run)
    });
}
