//! The random races of `layerfs-storage/tests/save/random_races.rs` on real
//! SQLite and PostgreSQL (#1439). On PostgreSQL every third Store forgets the
//! ancestor lists the other writers recorded.
use crate::chains::{url, Store};
use crate::race_script::{race, races, Ended, Peers, Setup};
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    PersistenceConfig, SqliteAcquisitionSchema, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::{policy::StoragePolicy, Storage};
use std::sync::Mutex;

/// Each breaks a Save without the wait for its own bases on PostgreSQL (#1439):
/// by depth and ordinals, by bytes, by depth.
const SEEDS: [u64; 3] = [0, 5, 52];
/// The same on SQLite, the first two by depth: with nothing in flight few races
/// do. The last two failed a Save whose object was re-based to a root that
/// waited in its own open group, whole there and as a delta
/// (`layerfs-storage/tests/save/unsettled_roots.rs`).
const SQLITE_SEEDS: [u64; 5] = [58, 125, 0, 145, 13];

fn on_sqlite(seed: u64, prepare: impl Fn(&Storage, bool), may_refuse: bool, reads: bool) -> Ended {
    let dir = std::env::temp_dir().join(format!(
        "lfs414-race-{seed}-{may_refuse}-{reads}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let config = PersistenceConfig::sqlite(dir.join("store.sqlite"))
        .with_sqlite_profile(SqlitePersistenceProfile::Normal)
        .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
    let catalog = HistoryCatalogConfig {
        binding_key: b"race".to_vec(),
        cursor_key: [7; 32],
        incarnation: 1,
    };
    let handles = SqliteHandles::create(config, StoragePolicy::default(), &catalog).unwrap();
    let setup = Setup {
        mine: handles.storage.clone(),
        other: handles.storage.clone(),
        peers: Peers::None,
        full: 32,
        after: None,
        reads,
    };
    let ended = race(seed, setup, prepare, may_refuse);
    drop(handles);
    let _ = std::fs::remove_dir_all(&dir);
    ended
}

/// `test` names the Store's schema: the tests of this program run at once and
/// race the same seeds.
fn on_postgresql(
    test: &str,
    seed: u64,
    prepare: impl Fn(&Storage, bool),
    may_refuse: bool,
    reads: bool,
) -> Ended {
    let url = url().expect("asked before");
    let tag = format!("random_{test}_{seed}");
    let store = Store::with_policy(&url, &tag, StoragePolicy::default());
    let other = store.open();
    let admin = Mutex::new(store.admin());
    let after = move || {
        let forget = "UPDATE object_location SET ancestors = NULL";
        admin.lock().unwrap().batch_execute(forget).unwrap();
    };
    let setup = Setup {
        mine: store.handles.storage.clone(),
        other: other.storage.clone(),
        peers: Peers::Own,
        full: 128,
        after: (seed % 3 == 2).then(|| Box::new(after) as _),
        reads,
    };
    race(seed, setup, prepare, may_refuse)
}

#[test]
fn sqlite_random_races_leave_every_object_readable() {
    races("sqlite", &SQLITE_SEEDS, |seed| {
        on_sqlite(seed, |_, _| (), false, false)
    });
}

#[test]
fn postgresql_random_races_leave_every_object_readable() {
    if url().is_some() {
        races("postgresql", &SEEDS, |seed| {
            on_postgresql("plain", seed, |_, _| (), false, false)
        });
    }
}

/// With all checks on, and every wave landing between a choice and its check:
/// no Save is refused for it.
#[test]
fn postgresql_random_races_landing_late_leave_every_object_readable() {
    if url().is_some() {
        races("postgresql, landing late", &SEEDS, |seed| {
            let late = |storage: &Storage, _| storage.set_lands_late(1 + (seed % 3) as u32);
            on_postgresql("late", seed, late, false, false)
        });
    }
}

/// Selection's checks off in the first try, and in most races some choices
/// older than the landing before their check. A second try has them: without
/// them a Save builds on its own unsent objects, and is refused, alone too.
fn alone(seed: u64) -> impl Fn(&Storage, bool) {
    move |storage, first| {
        storage.set_save_settles(!first);
        storage.set_lands_late(u32::from(first) * (seed % 5) as u32);
    }
}

#[test]
fn sqlite_random_races_with_the_last_check_alone() {
    races("sqlite, last check alone", &SQLITE_SEEDS, |seed| {
        on_sqlite(seed, alone(seed), true, false)
    });
}

#[test]
fn postgresql_random_races_with_the_last_check_alone() {
    if url().is_some() {
        races("postgresql, last check alone", &SEEDS, |seed| {
            on_postgresql("alone", seed, alone(seed), true, false)
        });
    }
}

/// The Save also reads its own objects back while it goes on.
#[test]
fn sqlite_random_races_of_a_save_that_reads_its_own_objects() {
    races("sqlite, reading its own", &SQLITE_SEEDS, |seed| {
        on_sqlite(seed, |_, _| (), false, true)
    });
}

#[test]
fn postgresql_random_races_of_a_save_that_reads_its_own_objects() {
    if url().is_some() {
        races("postgresql, reading its own", &SEEDS, |seed| {
            on_postgresql("reads", seed, |_, _| (), false, true)
        });
    }
}
