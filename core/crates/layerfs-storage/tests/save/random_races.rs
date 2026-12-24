//! Random races in memory (`support/race_script.rs`): objects of every delta
//! role, other writers' chains at random depths and near the byte budgets, and
//! inode ordinals of several ranges (#1439). Every object reads back,
//! or the Save was refused and succeeds when made again.
//! The same on SQLite and PostgreSQL:
//! `layerfs-persistence/tests/postgresql/random_races.rs`.
use crate::race_script::{race, races, Ended, Peers, Setup};
use layerfs_storage::Storage;
use std::sync::Arc;

/// Each breaks a Save without the wait for its own bases (#1439), by a chain
/// too deep or with too many bytes, or by a leaf's ordinals.
const SEEDS: [u64; 8] = [0, 9, 39, 51, 102, 122, 141, 147];

fn in_memory(seed: u64, prepare: impl Fn(&Storage, bool), may_refuse: bool) -> Ended {
    let store = Arc::new(crate::metadata::MemoryMetadata::default());
    let setup = Setup {
        mine: store.clone(),
        other: store,
        peers: Peers::StandIn,
        full: 32,
        after: None,
    };
    race(seed, setup, prepare, may_refuse)
}

#[test]
fn random_races_leave_every_object_readable() {
    races("memory", &SEEDS, |seed| in_memory(seed, |_, _| (), false));
}

/// Selection's checks off in the first try, and in most races some choices
/// older than the landing before their check. A second try has them: without
/// them a Save builds on its own unsent objects, and is refused, alone too.
#[test]
fn random_races_with_the_last_check_alone_leave_every_object_readable() {
    races("memory, last check alone", &SEEDS, |seed| {
        let prepare = |storage: &Storage, first: bool| {
            storage.set_save_settles(!first);
            storage.set_lands_late(u32::from(first) * (seed % 5) as u32);
        };
        in_memory(seed, prepare, true)
    });
}
