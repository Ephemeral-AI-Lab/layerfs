//! Fresh local NTFS Store, source and reader. Never opens an existing home.
#![cfg(windows)]
use layerfs_content::{filesystem::root::FilesystemRootId, FilesystemRead, LogicalPath};
use layerfs_history::{BranchId, HistoryCatalog, HistoryCatalogConfig, HistoryName, LayerStackId};
use layerfs_persistence::{
    PersistenceConfig, SqliteHandles, SqlitePersistenceProfile, StoreSelection,
};
use layerfs_project::{
    store::{AddRequest, CreateRequest, InitError, ProjectApi},
    CommandUser, InitCounters, ProjectError,
};
use layerfs_storage::{Storage, StoragePolicy};
use layerfs_telemetry::timer::Timing;
use std::{
    fs,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

#[test]
#[ignore = "fresh private local NTFS test folder"]
fn empty_project_and_refusals() {
    let root = PathBuf::from(std::env::var_os("LAYERFS_TEST_NTFS_ROOT").unwrap());
    assert!(root.is_absolute());
    let dir = root.join("data");
    let src = root.join("empty");
    let other = root.join("nonempty");
    for p in [&dir, &src, &other] {
        fs::create_dir(p).unwrap();
    }
    fs::write(other.join(".ignored"), b"retain").unwrap();
    let path = dir.join("store.sqlite");
    let config =
        || PersistenceConfig::sqlite(&path).with_sqlite_profile(SqlitePersistenceProfile::Normal);
    let catalog = HistoryCatalogConfig {
        binding_key: b"windows-project".to_vec(),
        cursor_key: [33; 32],
        incarnation: 1,
    };
    let api = ProjectApi::new();
    let sealed = api
        .create_store(CreateRequest {
            store: StoreSelection::Sqlite(config()),
            policy: StoragePolicy::frozen_default(),
            catalog: catalog.clone(),
        })
        .unwrap();
    assert_eq!(sealed.path, path);
    assert_eq!(sealed.profile, SqlitePersistenceProfile::Normal);
    let counters = Arc::new(InitCounters::new());
    let add = |source: PathBuf, until: Instant| {
        let req = AddRequest {
            store: StoreSelection::Sqlite(config()),
            source,
            binding: catalog.binding_key.clone(),
            cursor_key: catalog.cursor_key,
            stack: LayerStackId::from_authority([21; 16]),
            stack_name: HistoryName::new("new").unwrap(),
            branch: BranchId::from_authority([35; 16]),
            branch_name: HistoryName::new("main").unwrap(),
            scope_seed: [53; 32],
            commands: CommandUser::default(),
            deadline: until,
        };
        Timing::disabled("project.init", |timer| {
            api.add_project(req, timer, Arc::clone(&counters))
        })
        .0
        .map_err(|e| e.error)
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    assert!(matches!(
        add(other.clone(), deadline),
        Err(InitError::Project(ProjectError::Unsupported))
    ));
    assert_eq!(fs::read(other.join(".ignored")).unwrap(), b"retain");
    println!("CHECK refused nonempty project without skipping hidden files");
    assert!(matches!(
        add(src.clone(), Instant::now()),
        Err(InitError::Project(ProjectError::Deadline))
    ));
    assert!(matches!(
        add(dir.join("..").join("empty"), deadline),
        Err(InitError::Project(ProjectError::Unsupported))
    ));
    let inside = dir.join("inside");
    fs::create_dir(&inside).unwrap();
    assert!(matches!(
        add(inside, deadline),
        Err(InitError::Project(ProjectError::BackingInsideSource))
    ));
    {
        use layerfs_storage::port::acquisition::{Acquisition, Begin};
        let held = SqliteHandles::open_writable(config(), &catalog.binding_key, catalog.cursor_key)
            .unwrap();
        let membership = held
            .acquisition
            .begin(&Begin {
                source_device: 41,
                source_inode: 42,
                stack: [45; 16],
                scope: layerfs_content::filesystem::scope_for_seed([22; 32]).object(),
            })
            .unwrap();
        assert!(matches!(add(src.clone(), deadline), Err(InitError::Busy)));
        held.acquisition.work(membership).unwrap();
        held.acquisition.release(membership).unwrap();
        println!("CHECK foreign acquisition refused and still owned");
    }
    let result = add(src.clone(), deadline).unwrap();
    assert_eq!(result.initialized.entries, 1);
    assert_eq!(result.initialized.root, result.branch.effective_root);
    assert_eq!(counters.read().entries, 1);
    assert_eq!(counters.read().files, 0);
    assert_eq!(fs::read_dir(&src).unwrap().count(), 0);
    assert!(matches!(add(src, deadline), Err(InitError::NameTaken(_))));
    let reader =
        SqliteHandles::open_read_only(config(), &catalog.binding_key, catalog.cursor_key).unwrap();
    let layerfs_history::NamedSnapshot::Found(view) = reader
        .history
        .branch_snapshot_named(
            &HistoryName::new("new").unwrap(),
            &HistoryName::new("main").unwrap(),
        )
        .unwrap()
    else {
        panic!("missing main after init")
    };
    assert_eq!(view.effective_root, result.initialized.root);
    let storage = Storage::new(reader.storage.clone()).unwrap();
    let provider = storage.reader().unwrap();
    let mut read = FilesystemRead::new(&provider, FilesystemRootId(view.effective_root)).unwrap();
    assert_eq!(
        read.resolve(&LogicalPath::root())
            .unwrap()
            .value
            .namespace_ref_count,
        0
    );
    let page = read.list(&LogicalPath::root(), None, 8, 8192).unwrap();
    assert!(page.entries.is_empty() && page.continuation.is_none());
    assert_eq!(
        read.read_portable(&LogicalPath::root()).unwrap().mode,
        0o755
    );
    lost_import_does_not_publish(config(), &catalog, result.initialized.root);
    // A Store without import tables is not silently upgraded.
    let legacy = root.join("without-tables");
    fs::create_dir(&legacy).unwrap();
    let bare = PersistenceConfig::sqlite(legacy.join("store.sqlite"))
        .with_sqlite_profile(SqlitePersistenceProfile::Normal);
    let no_tables =
        SqliteHandles::create(bare.clone(), StoragePolicy::frozen_default(), &catalog).unwrap();
    no_tables.seal().unwrap();
    let missing = AddRequest {
        source: root.join("empty"),
        store: StoreSelection::Sqlite(bare),
        binding: catalog.binding_key.clone(),
        cursor_key: catalog.cursor_key,
        stack: LayerStackId::from_authority([38; 16]),
        stack_name: HistoryName::new("absent").unwrap(),
        branch: BranchId::from_authority([62; 16]),
        branch_name: HistoryName::new("main").unwrap(),
        scope_seed: [58; 32],
        commands: CommandUser::default(),
        deadline,
    };
    let refused = Timing::disabled("project.init", |t| {
        api.add_project(missing, t, Arc::clone(&counters))
    })
    .0
    .unwrap_err();
    assert!(matches!(refused.error, InitError::NoAcquisition));
    assert!(refused.initialized.is_none());
    println!("CHECK refused missing acquisition schema");
    println!(
        "CHECK installed empty NTFS project main, reopened root and verified duplicate refusal"
    );
}

// A different active label must never authorize this writer. Exercise the
// SQLite transaction directly, with a real root from the native import.
fn lost_import_does_not_publish(
    config: PersistenceConfig,
    catalog: &HistoryCatalogConfig,
    root: layerfs_content::ObjectId,
) {
    use layerfs_content::filesystem::{profile_id, scope_for_seed};
    use layerfs_history::{
        records::{GcIntent, GcIntentKind, GcScopeKind},
        HistoryError, StackInitialization,
    };
    let opened =
        SqliteHandles::open_writable(config, &catalog.binding_key, catalog.cursor_key).unwrap();
    let history = &opened.history;
    let stack = LayerStackId::from_authority([81; 16]);
    let branch = BranchId::from_authority([82; 16]);
    let name = HistoryName::new("unpublished").unwrap();
    let request = StackInitialization {
        stack,
        name: name.clone(),
        scope: scope_for_seed([53; 32]).object(),
        profile: profile_id(),
        genesis_root: root,
        logical: 0,
    };
    let intent = |op| {
        GcIntent::shared(
            op,
            GcIntentKind::Init,
            GcScopeKind::Project,
            stack.as_slice(),
        )
        .named(Some(name.as_str()), None)
        .with_phase(Some("init"))
        .owned(Some("windows-import"), Some("boot-test"))
    };
    let lost = [83; 16];
    let peer = [84; 16];
    history.gc_register(&intent(lost)).unwrap();
    history.gc_release(&lost).unwrap();
    history.gc_register(&intent(peer)).unwrap();
    let result = history.initialize_project_with_holder(
        &request,
        branch,
        HistoryName::new("main").unwrap(),
        Some(lost),
    );
    assert!(
        matches!(result, Err(HistoryError::Conflict("holder label is gone"))),
        "{result:?}"
    );
    assert!(history.layer_stack(stack).unwrap().is_none());
    assert!(history.layer_stack_name_taken(&name).unwrap().is_none());
    let labels = history
        .gc_intents(GcScopeKind::Project, stack.as_slice())
        .unwrap();
    assert_eq!(labels.len(), 1);
    assert_eq!(labels[0].op_id, peer);
    history.gc_release(&peer).unwrap();
    println!("CHECK lost Init label refused, no project published, distinct holder unchanged");
}
