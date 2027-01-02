//! #1303: `project.stats` below a folder whose subfolders bring the count
//! to its budget, so that one name is left to list while 9,960 empty
//! folders are queued, which the level walk takes 256 a chunk. The answer
//! is complete and the call's SQL work stays within [`BOUND`] on both
//! backends. Its empty folders share one root page, so a bound is all it
//! checks of the chunking: one folder a chunk throughout exceeds it (a root
//! demand a chunk: 151 SQLite statements, 144 PostgreSQL round trips,
//! #1322), but one folder a chunk near the limit with waves of 4,096 names
//! stays within it (38 statements, 31 round trips).
//!
//! #1322: [`wide_chunks`] pins the chunking exactly, on a level of 300
//! folders, each with a root page of its own, whose chunks list more names
//! than one inode wave binds: its cold count on both backends.
use crate::rt;

use layerfs_protocol::sdk::SdkValue;
use rt::{path_arg as path, Backend, Store};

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

/// Folders below the root, each holding [`NAMES`] files named after it,
/// so that each folder has a root page of its own. The walk lists the
/// root's first window (256 names, one inode wave); then a chunk of 256
/// folders, the root's second window and 255 folders (44 + 255 × 8 = 2,084
/// names, three waves of at most 1,024); then the last 45 folders (360
/// names, one wave): three root demands of 1, 256 and 45 pages.
const WIDE_FOLDERS: usize = 300;
const NAMES: usize = 8;
/// The cold count's statements (SQLite) and round trips (PostgreSQL),
/// file times fixed. Measured (#1322) with one folder a chunk: 380 and 371;
/// with waves of 512 serials: 39 and 30 (a wave over 1,024 fails the
/// level walk's compile-time check against the storage reader's limit).
/// The initial Layer needs no Branch name. Reusing it for visibility,
/// size and at saves three reads (9 statements or 3 round trips).
const SQLITE_STATEMENTS: u64 = 28;
const POSTGRESQL_ROUND_TRIPS: u64 = 25;

fn wide_chunks(mut store: Store) {
    let source = store.dir.join("source");
    for folder in 0..WIDE_FOLDERS {
        let folder = format!("c{folder:03}");
        std::fs::create_dir_all(source.join(&folder)).unwrap();
        for name in 0..NAMES {
            std::fs::write(source.join(format!("{folder}/{folder}-{name}")), b"x").unwrap();
        }
    }
    store.init(&source, &mut |_, _| {});
    let opened = store.open("wide");
    let before = opened.work();
    let stats = opened.call("project.stats", vec![path("/")]).unwrap();
    let work = rt::total(&rt::since(&opened.work(), &before));
    opened.stop();
    println!(
        "LEVEL_CHUNKS_WIDE {} {}",
        store.backend.name(),
        rt::work_json(&work)
    );
    assert_eq!(
        stats.get("complete"),
        Some(&SdkValue::Bool(true)),
        "{stats:?}"
    );
    assert_eq!(
        stats.get_int("directories"),
        Some(WIDE_FOLDERS as i64),
        "{stats:?}"
    );
    assert_eq!(
        stats.get_int("files"),
        Some((WIDE_FOLDERS * NAMES) as i64),
        "{stats:?}"
    );
    let (measured, pinned) = match store.backend {
        Backend::Sqlite => (work.statements, SQLITE_STATEMENTS),
        Backend::Postgresql => (work.round_trips, POSTGRESQL_ROUND_TRIPS),
    };
    assert_eq!(
        measured,
        pinned,
        "{}: {}",
        store.backend.name(),
        rt::work_json(&work)
    );
}

#[test]
fn sqlite_wide_chunks_count_exactly() {
    wide_chunks(Store::sqlite("level-chunks-wide-sqlite"));
}

#[test]
fn postgresql_wide_chunks_count_exactly() {
    let _turn = rt::postgresql_turn();
    if let Some(store) = Store::postgresql("level_chunks_wide") {
        wide_chunks(store);
    }
}
