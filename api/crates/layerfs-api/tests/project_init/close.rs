//! SDK Init closes the Store and returns exact original outcomes.
use layerfs_content::{
    file::FileView,
    filesystem::{tree::entries::TreeTable, FilesystemRootId, SymlinkTarget},
    AuthenticatedObjects,
};
use layerfs_history::{BranchId, HistoryCatalog, HistoryCatalogConfig, HistoryName, LayerStackId};
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use layerfs_project::store::{InitError, InitRequest, ProjectApi};
use layerfs_protocol::provision::manifest::{ProviderKind, StoreProfile};
use layerfs_storage::StoragePolicy;
use layerfs_telemetry::timer::Timing;
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

fn request(directory: &Path) -> InitRequest {
    InitRequest {
        source: directory.join("source"),
        store: PersistenceConfig::sqlite(directory.join("sealed.sqlite"))
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        locator: "/store/store.sqlite".into(),
        policy: StoragePolicy::frozen_default(),
        catalog: HistoryCatalogConfig {
            binding_key: b"sdk-init-proof".to_vec(),
            cursor_key: [29; 32],
            incarnation: 1,
        },
        stack: LayerStackId::from_authority([21; 16]),
        stack_name: HistoryName::new("project").unwrap(),
        branch: BranchId::from_authority([22; 16]),
        branch_name: HistoryName::new("main").unwrap(),
        scope_seed: [23; 32],
        deadline: Instant::now() + Duration::from_secs(5),
    }
}

#[test]
fn init_seals_complete_root_and_first_branch_without_retained_handles() {
    let directory = std::env::temp_dir().join(format!("layerfs-sdk-init-{}", std::process::id()));
    fs::create_dir(&directory).unwrap();
    fs::create_dir(directory.join("source")).unwrap();
    fs::create_dir(directory.join("source/.git")).unwrap();
    let bytes = vec![0xa7; 70_000];
    fs::write(directory.join("source/file"), &bytes).unwrap();
    fs::hard_link(
        directory.join("source/file"),
        directory.join("source/alias"),
    )
    .unwrap();
    fs::write(directory.join("source/.git/index"), b"complete index").unwrap();
    std::os::unix::fs::symlink("../file", directory.join("source/.git/link")).unwrap();
    let config = request(&directory).store;
    let project = Timing::disabled("sdk.init", |timer| {
        ProjectApi::new().init(request(&directory), timer)
    })
    .0
    .unwrap();
    assert_eq!(project.initialized.entries, 6);
    assert_eq!(project.manifest.provider, ProviderKind::Sqlite);
    assert_eq!(project.manifest.profile, StoreProfile::Normal);
    assert_eq!(project.manifest.locator, "/store/store.sqlite");
    assert_eq!(
        project.manifest.bytes,
        fs::metadata(&project.store.path).unwrap().len()
    );
    assert_eq!(project.manifest.host_sqlite, project.store.sqlite_version);
    assert_eq!(project.manifest.daemon_sqlite, None);
    project.manifest.check().unwrap();
    assert_eq!(project.branch.effective_root, project.initialized.root);
    assert_eq!(project.manifest.root, project.initialized.root.to_bytes());
    for suffix in ["-wal", "-shm", "-journal"] {
        assert!(!directory.join(format!("sealed.sqlite{suffix}")).exists());
    }
    // The SDK owns no handle. A separate oracle opens once, writer first for
    // Apple SQLite's sidecar-free WAL contract; no provider fallback occurs.
    let handles = SqliteHandles::open_writable(
        config,
        &project.manifest.binding,
        project.manifest.cursor_key,
    )
    .unwrap();
    assert_eq!(handles.profile().journal_mode, "wal");
    assert_eq!(handles.profile().synchronous, 1);
    assert_eq!(
        handles
            .history
            .branch_snapshot(project.branch.branch.id)
            .unwrap(),
        Some(project.branch.clone())
    );
    // Init recorded what it imported, once; `file` and `alias` are one identity.
    let totals = handles.history.statistics().unwrap();
    let init = totals.init.expect("Init totals");
    assert_eq!((init.entries, init.files, init.bytes), (6, 2, 70_014));
    assert!(init.stored > 0 && init.stored <= totals.stored);
    assert!(init.canonical > 0 && init.canonical <= totals.canonical);
    assert!(handles.history.record_init(&init).is_err());
    let storage = layerfs_storage::Storage::new(handles.storage.clone()).unwrap();
    {
        let reader = storage.reader().unwrap();
        let tree = TreeTable::open(&reader, FilesystemRootId(project.initialized.root)).unwrap();
        let resolve = |path: &str| {
            let serial = tree.at(&reader, path).unwrap().expect(path);
            (serial, tree.value(&reader, serial).unwrap().expect(path))
        };
        assert_eq!(resolve("file"), resolve("alias"));
        for (name, expected) in [
            ("file", bytes.as_slice()),
            ("alias", bytes.as_slice()),
            (".git/index", b"complete index"),
        ] {
            let (_, item) = resolve(name);
            Timing::disabled("oracle", |timer| {
                let view = FileView::open(&reader, item.content_root, timer.child("open")).unwrap();
                let mut actual = Vec::new();
                view.read_range(&reader, 0..view.logical_len(), &mut actual, timer)
                    .unwrap();
                assert_eq!(actual, expected);
                Ok::<(), layerfs_content::ContentError>(())
            })
            .0
            .unwrap();
        }
        let link = resolve(".git/link").1.content_root;
        let link = reader.read_canonical(link).unwrap();
        assert_eq!(SymlinkTarget::decode(&link).unwrap().as_bytes(), b"../file");
        println!("SDK_INIT entries=6 full_file_oracle_bytes=140014 host_sqlite={} store_bytes={} profile=Normal",project.manifest.host_sqlite,project.manifest.bytes);
    }
    drop(storage);
    handles.seal().unwrap();
    fs::remove_dir_all(directory).unwrap();
}

#[test]
fn refusal_preserves_existing_output_and_original_request() {
    let directory =
        std::env::temp_dir().join(format!("layerfs-sdk-refusal-{}", std::process::id()));
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("sealed.sqlite"), b"original").unwrap();
    let failure = Timing::disabled("sdk.init", |timer| {
        ProjectApi::new().init(request(&directory), timer)
    })
    .0
    .unwrap_err();
    assert!(matches!(failure.error, InitError::Persistence(_)));
    assert!(failure.initialized.is_none() && failure.branch.is_none());
    assert_eq!(fs::read(&failure.request.store.path).unwrap(), b"original");
    let mut invalid = request(&directory);
    invalid.locator = "relative".into();
    let failure = Timing::disabled("sdk.init", |timer| ProjectApi::new().init(invalid, timer))
        .0
        .unwrap_err();
    assert!(matches!(
        failure.error,
        InitError::Manifest("Store locator")
    ));
    assert_eq!(
        fs::read(directory.join("sealed.sqlite")).unwrap(),
        b"original"
    );
    fs::remove_dir_all(directory).unwrap();
}
