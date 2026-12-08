//! A doctor leaves a Store nobody holds as it found it (owner decision I1,
//! 2026-12-07: doctors are read-only). A diagnostic open that finds no `-shm`
//! makes the `-wal`/`-shm` with its first read; it then closes as SQLite's
//! last connection under the writer lane, which removes them again. Linux's
//! bundled SQLite only: macOS's system one may keep a persistent WAL.
#![cfg(target_os = "linux")]
use crate::support;
use layerfs_history::HistoryCatalogConfig;
use layerfs_persistence::{
    diagnostic::{sqlite_structure, Options},
    PersistenceConfig, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_storage::StoragePolicy;
use std::path::Path;

fn authority() -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: b"doctor-sidecars".to_vec(),
        cursor_key: [73; 32],
        incarnation: 7,
    }
}

const OPTIONS: Options = Options {
    quick: false,
    deadline: None,
    cancelled: None,
};

/// Fails naming `what` if a `-wal` or `-shm` is beside the Store at `path`.
fn no_sidecar(path: &Path, what: &str) {
    for suffix in ["-wal", "-shm"] {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        assert!(!Path::new(&name).exists(), "{what} left {suffix}");
    }
}

#[test]
fn every_diagnostic_open_of_a_store_nobody_holds_leaves_no_sidecar() {
    let temp = support::Temp::new("doctor-sidecars");
    let path = temp.join("store.sqlite");
    let authority = authority();
    let config =
        PersistenceConfig::sqlite(&path).with_sqlite_profile(SqlitePersistenceProfile::Normal);
    drop(SqliteHandles::create(config, StoragePolicy::frozen_default(), &authority).unwrap());
    no_sidecar(&path, "store.create's close");
    let (binding, cursor) = (&authority.binding_key, authority.cursor_key);
    drop(SqliteHandles::open_diagnostic(&path, binding, cursor).unwrap());
    no_sidecar(&path, "open_diagnostic");
    let verifier = SqliteHandles::open_verification(&path, binding, cursor).unwrap();
    assert!(verifier.verify(None, OPTIONS, &mut |_| {}).unwrap());
    drop(verifier);
    no_sidecar(&path, "open_verification and verify");
    assert!(SqliteHandles::diagnostic_identity(&path, binding).unwrap());
    no_sidecar(&path, "diagnostic_identity");
    sqlite_structure(&path, OPTIONS, &mut |_| {}).unwrap();
    no_sidecar(&path, "sqlite_structure");
}
