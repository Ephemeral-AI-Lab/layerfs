//! layerfs-project#544: a Store in which an import of an older version was
//! killed holds its rows and its label. It opens, takes a project, compacts
//! and passes the doctor, on SQLite and on PostgreSQL
//! (`LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it).
use crate::old_import;
use layerfs_history::{
    BranchId, GcIntent, GcIntentKind, GcScopeKind, HistoryCatalog, HistoryCatalogConfig,
    HistoryName, LayerStackId,
};
use layerfs_persistence::{
    diagnostic::{Observation, Options, Outcome},
    CompactPath, CompactRequest, PersistenceConfig, PostgresHandles, PostgresSelection,
    SqliteHandles, SqlitePersistenceProfile, StoreSelection,
};
use layerfs_project::store::{projects, AddRequest, CreateRequest, ProjectApi};
use layerfs_storage::StoragePolicy;
use layerfs_telemetry::timer::Timing;
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

const CURSOR: [u8; 32] = [43; 32];
/// The project whose import was killed.
const KILLED: [u8; 16] = [3; 16];

fn create(store: StoreSelection, binding: &str) {
    let request = CreateRequest {
        policy: StoragePolicy::frozen_default(),
        catalog: HistoryCatalogConfig {
            binding_key: binding.as_bytes().to_vec(),
            cursor_key: CURSOR,
            incarnation: 1,
        },
        store: store.clone(),
    };
    match store {
        StoreSelection::Sqlite(_) => ProjectApi::new().create_store(request).map(drop),
        StoreSelection::Postgres(_) => ProjectApi::new().create_postgresql_store(request).map(drop),
    }
    .unwrap();
}

/// The label of the killed import: its process ran on an earlier boot.
fn label() -> GcIntent {
    let namespace = match std::fs::read_link("/proc/self/ns/pid") {
        Ok(link) => {
            let link = link.to_str().unwrap();
            format!("@ns:{}", &link["pid:[".len()..link.len() - 1])
        }
        Err(_) => String::new(),
    };
    let boot = layerfs_os::process::boot().unwrap().wrapping_add(1);
    let scope = LayerStackId::from_authority(KILLED);
    GcIntent::shared(
        [9; 16],
        GcIntentKind::Init,
        GcScopeKind::Project,
        scope.as_slice(),
    )
    .owned(
        Some(&format!("pid:1@1{namespace}")),
        Some(&format!("boot:{boot:032x}:test")),
    )
}

fn import(store: StoreSelection, source: &Path, binding: &str) {
    let request = AddRequest {
        source: source.to_path_buf(),
        store,
        binding: binding.as_bytes().to_vec(),
        cursor_key: CURSOR,
        stack: LayerStackId::from_authority([10; 16]),
        stack_name: HistoryName::new("shop").unwrap(),
        branch: BranchId::from_authority([11; 16]),
        branch_name: HistoryName::new("main").unwrap(),
        scope_seed: [12; 32],
        commands: layerfs_project::CommandUser::default(),
        deadline: Instant::now() + Duration::from_secs(20),
    };
    Timing::disabled("store.add_project", |timer| {
        ProjectApi::new().add_project(request, timer, Arc::new(Default::default()))
    })
    .0
    .map_err(|failure| failure.error)
    .unwrap();
}

/// The doctor finds nothing wrong and notes `rows` rows.
fn passes(findings: &[Observation], rows: u64) {
    let bad = |found: &&Observation| match found.outcome {
        Outcome::Fail => true,
        // A server without `amcheck` cannot check its own relations.
        Outcome::Unknown => !found.id.starts_with("store.database.relations"),
        _ => false,
    };
    assert_eq!(findings.iter().filter(bad).count(), 0, "{findings:?}");
    let note = findings.iter().find(|o| o.id == "store.acquisition.rows");
    let note = &note.expect("the count").message;
    assert!(note.starts_with(&format!("{rows} import rows")), "{note}");
}

fn request(tag: u8) -> CompactRequest {
    CompactRequest {
        op_id: [tag; 16],
        ..CompactRequest::default()
    }
}

#[test]
fn a_sqlite_store_with_the_rows_of_a_killed_import_is_used_as_any_other() {
    let fixture = tempfile("sqlite");
    let path = fixture.join("store.sqlite");
    let source = fixture.join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("README"), b"shop").unwrap();
    let config =
        || PersistenceConfig::sqlite(&path).with_sqlite_profile(SqlitePersistenceProfile::Normal);
    let open = || SqliteHandles::open_writable(config(), b"old-rows", CURSOR).unwrap();
    let doctor = |handles: &SqliteHandles, rows| {
        let mut found = Vec::new();
        handles
            .diagnose(Options::default(), &mut |o| found.push(o))
            .unwrap();
        passes(&found, rows);
    };
    create(config().into(), "old-rows");
    open().history.gc_register(&label()).unwrap();
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch(&old_import::rows(false, KILLED, 4))
        .unwrap();
    drop(raw);

    doctor(&open(), 10);
    import(config().into(), &source, "old-rows");
    let receipt = open().compact(&request(1)).unwrap();
    assert_eq!(receipt.path, CompactPath::None);
    let handles = open();
    assert_eq!(projects(&handles.history).unwrap().len(), 1);
    let killed = LayerStackId::from_authority(KILLED);
    let left = handles
        .history
        .gc_intents(GcScopeKind::Project, killed.as_slice())
        .unwrap();
    assert!(left.is_empty(), "{left:?}");
    doctor(&handles, 0);
    drop(handles);
    std::fs::remove_dir_all(&fixture).unwrap();
}

#[test]
fn a_postgresql_store_with_the_rows_of_a_killed_import_is_used_as_any_other() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let fixture = tempfile("postgresql");
    let source = fixture.join("source");
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join("README"), b"shop").unwrap();
    // Advisory keys are database-wide: a binding of its own.
    let schema = format!("lfs544_rows_{}", std::process::id());
    let _dropped = Schema(&url, &schema);
    let selection = PostgresSelection::new(&url, &schema);
    let store = || StoreSelection::Postgres(selection.clone());
    let open = || PostgresHandles::open_writable(&selection, schema.as_bytes(), CURSOR).unwrap();
    let doctor = |handles: &PostgresHandles, rows| {
        let mut found = Vec::new();
        handles
            .diagnose(Options::default(), &mut |o| found.push(o))
            .unwrap();
        passes(&found, rows);
    };
    create(store(), &schema);
    // The label stays when its connection ends.
    open().history.gc_register(&label()).unwrap();
    let mut raw = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    raw.batch_execute(&format!(
        "SET search_path TO {schema};{}",
        old_import::rows(true, KILLED, 4)
    ))
    .unwrap();

    doctor(&open(), 10);
    import(store(), &source, &schema);
    let handles = open();
    let receipt = handles.compact(&request(1)).unwrap();
    assert_eq!(receipt.path, CompactPath::None);
    assert_eq!(projects(&handles.history).unwrap().len(), 1);
    let labels = raw.query("SELECT 1 FROM gc_intent WHERE kind='init'", &[]);
    assert!(labels.unwrap().is_empty());
    doctor(&handles, 0);
    std::fs::remove_dir_all(&fixture).unwrap();
}

fn tempfile(tag: &str) -> std::path::PathBuf {
    let name = format!("layerfs-old-import-{tag}-{}", std::process::id());
    let folder = std::env::temp_dir().join(name);
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir(&folder).unwrap();
    folder
}

/// Drops the test's schema at its end.
struct Schema<'a>(&'a str, &'a str);

impl Drop for Schema<'_> {
    fn drop(&mut self) {
        if let Ok(mut client) = postgres::Client::connect(self.0, postgres::NoTls) {
            let _ = client.batch_execute(&format!("DROP SCHEMA IF EXISTS {} CASCADE", self.1));
        }
    }
}
