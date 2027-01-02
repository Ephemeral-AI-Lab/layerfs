//! A Store keeps the SQLite page mode it was made with.
use crate::support;
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    PersistenceConfig, SqliteAcquisitionSchema, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::StoragePolicy;
use support::Temp;

#[test]
fn a_store_without_auto_vacuum_opens_and_stays_without() {
    let temp = Temp::new("old-page-mode");
    let path = temp.join("store.sqlite");
    let config = || {
        PersistenceConfig::sqlite(&path)
            .with_sqlite_profile(SqlitePersistenceProfile::Normal)
            .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables)
    };
    let history = HistoryCatalogConfig {
        binding_key: b"old-page-mode".to_vec(),
        incarnation: 1,
        cursor_key: [82; 32],
    };
    let made = SqliteHandles::create(config(), StoragePolicy::frozen_default(), &history).unwrap();
    assert_eq!(made.profile().auto_vacuum, 2);
    drop(made);
    // An older Store: the same schema and authority, the older header mode.
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch("PRAGMA auto_vacuum=NONE; VACUUM")
        .unwrap();
    drop(raw);
    let opened =
        SqliteHandles::open_writable(config(), &history.binding_key, history.cursor_key).unwrap();
    assert_eq!(opened.profile().auto_vacuum, 0);
    drop(opened);
    let raw = rusqlite::Connection::open(&path).unwrap();
    let mode: i64 = raw
        .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, 0);
}
