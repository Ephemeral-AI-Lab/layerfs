//! Exactly one opt-in Store source for Windows integration tests.
//! A prepared fixture verifies the service, not platform provisioning.
use super::fixture;
use layerfs_history::{BranchId, HistoryCatalogConfig, LayerStackId};
use layerfs_persistence::{
    PersistenceConfig, PostgresSelection, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_protocol::provision::manifest::{ProviderKind, StoreManifest, StoreProfile};
use layerfs_protocol::DaemonStore;
use layerfs_storage::{Storage, StoragePolicy};
use std::{env, fs, path::PathBuf};

pub(super) fn seed(label: &str, name: &str) -> (DaemonStore, BranchId) {
    let id = format!("{label}_{}", std::process::id());
    match (
        env::var_os("LAYERFS_TEST_POSTGRES_URL"),
        env::var_os("LAYERFS_TEST_NTFS_ROOT"),
    ) {
        (Some(url), None) => {
            let url = url.to_str().expect("UTF-8 test URL");
            let branch = fixture::seed_named(&PostgresSelection::new(url, &id), name);
            (fixture::postgres(url, &id), branch)
        }
        (None, Some(root)) => {
            let root = PathBuf::from(root);
            assert!(root.is_absolute());
            let dir = root.join(id);
            fs::create_dir(&dir).unwrap();
            sqlite(
                dir.join("store.sqlite"),
                name,
                LayerStackId::from_authority([12; 16]),
            )
        }
        _ => panic!("choose one isolated Store fixture"),
    }
}

pub(super) fn sqlite(path: PathBuf, name: &str, stack: LayerStackId) -> (DaemonStore, BranchId) {
    let catalog = HistoryCatalogConfig {
        binding_key: fixture::BINDING.to_vec(),
        cursor_key: fixture::CURSOR,
        incarnation: 1,
    };
    let handles = SqliteHandles::create(
        PersistenceConfig::sqlite(&path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        StoragePolicy::frozen_default(),
        &catalog,
    )
    .unwrap();
    let facts = handles.profile();
    assert_eq!(facts.persistence, SqlitePersistenceProfile::Normal);
    assert_eq!(facts.synchronous, 1);
    assert_eq!(facts.journal_mode, "wal");
    let (branch, stack, root) = fixture::seed_stack(
        Storage::new(handles.storage.clone()).unwrap(),
        &handles.history,
        name,
        stack,
    );
    let sealed = handles.seal().unwrap();
    assert_eq!(sealed.path, path);
    assert_eq!(sealed.profile, SqlitePersistenceProfile::Normal);
    assert_eq!(sealed.bytes, fs::metadata(&path).unwrap().len());
    let locator = path.to_str().unwrap().to_owned();
    println!(
        "CHECK private NTFS Store sealed Normal WAL synchronous=1 bytes={}",
        sealed.bytes
    );
    let store = DaemonStore::Sqlite {
        install: Some(StoreManifest {
            provider: ProviderKind::Sqlite,
            locator: locator.clone(),
            profile: StoreProfile::Normal,
            binding: catalog.binding_key,
            cursor_key: catalog.cursor_key,
            stack: stack.to_bytes(),
            branch: branch.to_bytes(),
            root: root.to_bytes(),
            bytes: sealed.bytes,
            host_sqlite: sealed.sqlite_version.clone(),
            daemon_sqlite: Some(sealed.sqlite_version),
        }),
        locator,
    };
    (store, branch)
}
