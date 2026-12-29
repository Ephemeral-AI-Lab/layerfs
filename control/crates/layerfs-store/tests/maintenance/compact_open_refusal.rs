//! The open refusal `store.compact` reports before its run (#1707).
//!
//! A Store another writer holds is `Busy`. A Store of an older schema
//! version is refused `Unsupported`, the code an open and `store upgrade`
//! answer for one, so a caller that waits and repeats on `Busy` no longer
//! spins forever on a Store this build cannot open. Product source holds no
//! tests (the product-boundary guard), so `compact::open_refusal` is
//! `#[doc(hidden)] pub` for this target alone.
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use layerfs_storage::{port::PersistenceError, StoragePolicy};
use layerfs_store::admin::maintenance::compact::open_refusal;

const BINDING: &[u8] = b"layerfs-1707-test-binding";

/// A Store of an older schema version is `Unsupported`, never `Busy`, so a
/// script that retries on `Busy` does not spin on a Store this build cannot
/// open; its text names the version and the upgrade. The status is the
/// engine's own, read from a real open of a Store whose `user_version` says
/// an older schema, so the test holds for every build's wording.
#[test]
fn an_older_schema_store_is_unsupported_not_busy() {
    let Some(status) = older_schema_refusal() else {
        eprintln!("NOT RUN: this filesystem cannot hold a directly opened Store");
        return;
    };
    let refusal = open_refusal(PersistenceError::Refused { status });
    assert_eq!(refusal.code, "Unsupported", "{refusal:?}");
    assert!(
        refusal.message.contains("layerfs store upgrade"),
        "{}",
        refusal.message
    );
}

/// A Store another writer holds stays `Busy`: the fix touches only the
/// older-schema refusal, not the live-writer one.
#[test]
fn a_held_store_is_busy() {
    let refusal = open_refusal(PersistenceError::Busy);
    assert_eq!(refusal.code, "Busy", "{refusal:?}");
}

/// A `Refused` that is not an older schema version (a capacity, a multi-host
/// guard, an unsupported engine setting) keeps its `Busy` code, so the change
/// does not widen `Unsupported` past the versions an open refuses as old.
#[test]
fn another_refusal_stays_busy() {
    for status in [
        "Capacity",
        "multi-host Store",
        "unsupported: transaction-pooled PostgreSQL connection",
    ] {
        let refusal = open_refusal(PersistenceError::Refused {
            status: status.to_owned(),
        });
        assert_eq!(refusal.code, "Busy", "{status}: {refusal:?}");
    }
}

/// The `Refused` status an open of a freshly created Store gets once its
/// `user_version` (at offset 60 of the closed file) says schema version 3,
/// which leaves the file as it was; `None` where this filesystem cannot hold
/// a directly opened Store.
fn older_schema_refusal() -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("layerfs-1707-old-format-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.join("store.sqlite");
    let handles = SqliteHandles::create(
        PersistenceConfig::sqlite(path.clone())
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: [71; 32],
            incarnation: 7,
        },
    )
    .ok()?;
    drop(handles);
    let mut bytes = std::fs::read(&path).ok()?;
    bytes[60..64].copy_from_slice(&56u32.to_be_bytes());
    std::fs::write(&path, &bytes).ok()?;
    let refused = SqliteHandles::open_writable(
        PersistenceConfig::sqlite(path.clone())
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        BINDING,
        [71; 32],
    )
    .err();
    let _ = std::fs::remove_dir_all(&dir);
    match refused {
        Some(PersistenceError::Refused { status }) => Some(status),
        other => panic!("an older-schema Store is refused, not {other:?}"),
    }
}
