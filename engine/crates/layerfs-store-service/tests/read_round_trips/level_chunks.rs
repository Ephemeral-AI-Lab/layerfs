//! #1303: `project.stats` below a folder whose subfolders bring the count
//! to its budget, so that one name is left to list while 9,960 empty
//! folders are queued, which the level walk takes 256 a chunk. The answer
//! is complete and the call's SQL work stays within [`BOUND`] on both
//! backends. The chunking itself is not seen here: empty folders share one
//! root page, which the call reads once however it chunks them (measured
//! with one folder a chunk near the limit and waves of 4,096 names: 38
//! SQLite statements, 31 PostgreSQL round trips).
use crate::rt;

use layerfs_protocol::sdk::SdkValue;
use rt::{path_arg as path, Store};

/// Folders below `/x`, and empty folders in each: 40 + 40 × 249 = 10,000
/// entries, the work budget, so one name is left when the empty folders
/// are queued.
const FOLDERS: usize = 40;
const EMPTY: usize = 249;
/// Statements (SQLite) and round trips (PostgreSQL) the call may take,
/// cold: measured 52 and 45 with waves of 1,024 names (72 and 65 with 512).
const BOUND: u64 = 100;

fn check(mut store: Store) {
    let source = store.dir.join("source");
    for folder in 0..FOLDERS {
        for empty in 0..EMPTY {
            std::fs::create_dir_all(source.join(format!("x/c{folder:02}/e{empty:03}"))).unwrap();
        }
    }
    store.init(&source, &mut |_, _| {});
    let opened = store.open("chunks");
    let before = opened.work();
    let stats = opened.call("project.stats", vec![path("/x")]).unwrap();
    let work = rt::total(&rt::since(&opened.work(), &before));
    opened.stop();
    println!("LEVEL_CHUNKS {}", rt::work_json(&work));
    assert_eq!(
        stats.get("complete"),
        Some(&SdkValue::Bool(true)),
        "{stats:?}"
    );
    assert_eq!(
        stats.get_int("directories"),
        Some((FOLDERS * (EMPTY + 1)) as i64),
        "{stats:?}"
    );
    assert_eq!(stats.get_int("files"), Some(0), "{stats:?}");
    assert!(
        work.statements <= BOUND && work.round_trips <= BOUND,
        "{}",
        rt::work_json(&work)
    );
}

#[test]
fn sqlite_near_the_budget_counts_complete_within_bound() {
    check(Store::sqlite("level-chunks-sqlite"));
}

#[test]
fn postgresql_near_the_budget_counts_complete_within_bound() {
    let _turn = rt::postgresql_turn();
    if let Some(store) = Store::postgresql("level_chunks") {
        check(store);
    }
}
