//! #533 step 10b: Init into a PostgreSQL Store. The same folder added to a
//! new SQLite Store and to a new PostgreSQL schema gives the same root, and
//! Init writes no row to the tables older versions kept their work in.
//!
//! Needs a PostgreSQL server: set `LAYERFS_TEST_POSTGRES_URL` (for example
//! `host=127.0.0.1 port=55433 user=postgres password=... dbname=postgres
//! sslmode=disable`). Without it the test reports NOT_RUN and passes nothing.
#![cfg(unix)]
use layerfs_content::{
    filesystem::{tree::entries::TreeTable, FilesystemRootId},
    read_all,
};
use layerfs_history::{
    error::{HolderKind, HolderState, NameSource},
    records::{GcIntent, GcIntentKind, GcScopeKind},
    BranchId, HistoryCatalog, HistoryCatalogConfig, HistoryName, LayerStackId,
};
use layerfs_persistence::{
    CompactRequest, PersistenceConfig, PostgresHandles, PostgresSelection,
    SqlitePersistenceProfile, StoreSelection,
};
use layerfs_project::store::{
    projects, AddRequest, AddedProject, CreateRequest, InitError, ProjectApi,
};
use layerfs_storage::{port::PersistenceError, Storage, StoragePolicy};
use layerfs_telemetry::timer::Timing;
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

const BINDING: &[u8] = b"init-postgresql";
const CURSOR: [u8; 32] = [61; 32];
const WIDE: usize = 1300;

fn catalog() -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: BINDING.to_vec(),
        cursor_key: CURSOR,
        incarnation: 1,
    }
}

/// A temporary directory and a PostgreSQL schema, both removed at the end.
struct Scratch {
    path: PathBuf,
    url: String,
    schema: String,
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
        if let Ok(mut client) = postgres::Client::connect(&self.url, postgres::NoTls) {
            let _ = client.batch_execute(&format!("DROP SCHEMA IF EXISTS {} CASCADE", self.schema));
        }
    }
}

/// Nested, wide, aliased, linked and chunked content.
fn source(root: &Path) -> PathBuf {
    let source = root.join("source");
    for directory in ["wide/zz-dir", "empty", "a/b/c", "a/empty-too"] {
        fs::create_dir_all(source.join(directory)).unwrap();
    }
    for n in (0..WIDE).rev() {
        let body = vec![(n % 251) as u8; n % 97 + 1];
        fs::write(source.join(format!("wide/n{n:05}")), body).unwrap();
    }
    let large: Vec<u8> = (0..700_000u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
        .collect();
    fs::write(source.join("a/large.bin"), large).unwrap();
    fs::write(source.join("a/b/c/file"), b"deep").unwrap();
    symlink("n00003", source.join("wide/aa-link")).unwrap();
    symlink("../missing", source.join("a/dangling")).unwrap();
    fs::hard_link(source.join("wide/n00007"), source.join("a/alias")).unwrap();
    fs::hard_link(source.join("wide/n00007"), source.join("a/b/alias-two")).unwrap();
    source
}

fn add(store: StoreSelection, source: &Path, name: &str) -> Result<AddedProject, InitError> {
    add_with_branch(
        store,
        source,
        name,
        BranchId::from_authority([name.len() as u8 + 100; 16]),
    )
}

fn add_with_branch(
    store: StoreSelection,
    source: &Path,
    name: &str,
    branch: BranchId,
) -> Result<AddedProject, InitError> {
    add_request(request(store, source, name, branch))
}

fn request(store: StoreSelection, source: &Path, name: &str, branch: BranchId) -> AddRequest {
    AddRequest {
        source: source.to_path_buf(),
        store,
        binding: BINDING.to_vec(),
        cursor_key: CURSOR,
        stack: LayerStackId::from_authority([name.len() as u8; 16]),
        stack_name: HistoryName::new(name).unwrap(),
        branch,
        branch_name: HistoryName::new("main").unwrap(),
        scope_seed: [29; 32],
        commands: layerfs_project::CommandUser::default(),
        deadline: Instant::now() + Duration::from_secs(60),
    }
}

fn add_request(request: AddRequest) -> Result<AddedProject, InitError> {
    Timing::disabled("store.add_project", |timer| {
        ProjectApi::new().add_project(request, timer, Arc::new(Default::default()))
    })
    .0
    .map_err(|failure| failure.error)
}

/// A collision on the first Branch happens after the Stack insert. A
/// second add with the same project name and identity must still work.
fn check_rollback(store: StoreSelection, source: &Path, occupied: BranchId) {
    let failed = add_with_branch(store.clone(), source, "other", occupied);
    assert!(
        matches!(
            failed,
            Err(InitError::Project(layerfs_project::ProjectError::History(
                layerfs_history::HistoryError::Integrity("Branch name")
            )))
        ),
        "{failed:?}"
    );
    let added = add(store, source, "other").unwrap();
    assert_eq!(added.branch.branch.stack, added.initialized.stack.id);
    assert_eq!(
        added.branch.branch.base_layer,
        added.initialized.stack.head_layer
    );
    assert_eq!(added.branch.effective_root, added.initialized.root);
}

#[test]
fn sqlite_failed_first_branch_rolls_back_the_project() {
    let fixture = crate::support::Fixture::new(1);
    let store = StoreSelection::Sqlite(
        PersistenceConfig::sqlite(fixture.path.join("atomic.sqlite"))
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
    );
    ProjectApi::new()
        .create_store(CreateRequest {
            store: store.clone(),
            policy: StoragePolicy::frozen_default(),
            catalog: catalog(),
        })
        .unwrap();
    let first = add(store.clone(), &fixture.source, "app").unwrap();
    check_rollback(store, &fixture.source, first.branch.branch.id);
}

fn read(storage: &Storage, root: layerfs_content::ObjectId, path: &str) -> Vec<u8> {
    let reader = storage.reader().unwrap();
    let tree = TreeTable::open(&reader, FilesystemRootId(root)).unwrap();
    let serial = tree.at(&reader, path).unwrap().expect(path);
    let inode = tree.value(&reader, serial).unwrap().expect(path);
    let mut body = Vec::new();
    Timing::disabled("read", |scope| {
        read_all(&reader, inode.content_root, &mut body, scope.child("file"))
    })
    .0
    .unwrap();
    body
}

#[test]
fn a_folder_inits_into_postgresql_with_the_root_sqlite_gives() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let scratch = Scratch {
        path: std::env::temp_dir().join(format!("lfs533-init-pg-{}", std::process::id())),
        url: url.clone(),
        schema: format!("lfs533_init_{}", std::process::id()),
    };
    let _ = fs::remove_dir_all(&scratch.path);
    fs::create_dir_all(&scratch.path).unwrap();
    let source = source(&scratch.path);
    let api = ProjectApi::new();

    let file = scratch.path.join("store.sqlite");
    let sqlite = || {
        StoreSelection::Sqlite(
            PersistenceConfig::sqlite(&file).with_sqlite_profile(SqlitePersistenceProfile::Normal),
        )
    };
    api.create_store(CreateRequest {
        store: sqlite(),
        policy: StoragePolicy::frozen_default(),
        catalog: catalog(),
    })
    .unwrap();
    let on_sqlite = add(sqlite(), &source, "app").unwrap();

    let selection = PostgresSelection::new(&url, &scratch.schema);
    let postgresql = || StoreSelection::Postgres(selection.clone());
    // No schema yet: an add is refused before anything is scanned.
    assert!(matches!(
        add(postgresql(), &source, "app"),
        Err(InitError::Persistence(_))
    ));
    api.create_postgresql_store(CreateRequest {
        store: postgresql(),
        policy: StoragePolicy::frozen_default(),
        catalog: catalog(),
    })
    .unwrap();
    let refused = api.create_postgresql_store(CreateRequest {
        store: postgresql(),
        policy: StoragePolicy::frozen_default(),
        catalog: catalog(),
    });
    assert!(matches!(
        refused,
        Err(InitError::Persistence(PersistenceError::Refused { .. }))
    ));
    // A row put there fails the statement, so none can come and go unseen.
    let mut client = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let (schema, tables) = (
        &scratch.schema,
        ["init_operation", "init_entry", "init_host_file"],
    );
    client
        .batch_execute(&format!(
            "CREATE FUNCTION {schema}.no_row() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN RAISE EXCEPTION 'a row in %', TG_TABLE_NAME; END $$"
        ))
        .unwrap();
    for table in tables {
        client
            .batch_execute(&format!(
                "CREATE TRIGGER no_row BEFORE INSERT ON {schema}.{table} \
                 EXECUTE FUNCTION {schema}.no_row()"
            ))
            .unwrap();
    }
    let on_postgresql = add(postgresql(), &source, "app").unwrap();

    // The same canonical tree, Layer and Branch on both engines.
    assert_eq!(on_postgresql.initialized.root, on_sqlite.initialized.root);
    assert_eq!(
        on_postgresql.initialized.entries,
        on_sqlite.initialized.entries
    );
    assert_eq!(on_postgresql.initialized.entries as usize, WIDE + 14);
    assert_eq!(on_postgresql.branch, on_sqlite.branch);
    assert!(on_postgresql.sqlite_version.starts_with("postgresql "));
    let work = on_postgresql.initialized.namespace_work;
    assert_eq!(
        (work.directory_children, work.regular_aliases),
        (WIDE + 2, 2)
    );

    // A taken name is the typed `NameTaken`; another project is added.
    let taken = add(postgresql(), &source, "app");
    let Err(InitError::NameTaken(state)) = taken else {
        panic!("a held project name is NameTaken: {taken:?}");
    };
    assert_eq!(state.holder.kind, HolderKind::Project);
    assert_eq!(state.holder.name, "app");
    assert_eq!(state.holder.state, HolderState::Live);
    assert_eq!(state.source, NameSource::Store);
    let other = scratch.path.join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("README"), b"other").unwrap();
    check_rollback(postgresql(), &other, on_postgresql.branch.branch.id);

    // A fresh session reads both projects and the files back.
    let opened = PostgresHandles::open_read_only(&selection, BINDING, CURSOR).unwrap();
    let names: Vec<String> = projects(&opened.history)
        .unwrap()
        .into_iter()
        .map(|stack| stack.name.as_str().to_owned())
        .collect();
    assert_eq!(names, ["app", "other"]);
    let storage = Storage::new(opened.storage.clone()).unwrap();
    let root = on_postgresql.initialized.root;
    assert_eq!(
        read(&storage, root, "a/large.bin"),
        fs::read(source.join("a/large.bin")).unwrap()
    );
    assert_eq!(
        read(&storage, root, "a/b/alias-two"),
        fs::read(source.join("wide/n00007")).unwrap()
    );
    let head = opened
        .history
        .branch_named(
            on_postgresql.initialized.stack.id,
            &HistoryName::new("main").unwrap(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(head.base_layer, on_postgresql.initialized.stack.head_layer);

    for table in tables {
        let count: i64 = client
            .query_one(&format!("SELECT count(*) FROM {schema}.{table}"), &[])
            .unwrap()
            .get(0);
        assert_eq!(count, 0, "{table}");
    }
}

/// A server that ends quiet sessions does not end an import that reads its
/// folder for longer than that; the limit stays as it is for every other
/// session.
#[test]
fn an_import_outlives_the_server_s_limit_on_quiet_sessions() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let scratch = Scratch {
        path: std::env::temp_dir().join(format!("lfs544-quiet-{}", std::process::id())),
        url: url.clone(),
        schema: format!("lfs544_quiet_{}", std::process::id()),
    };
    let _ = fs::remove_dir_all(&scratch.path);
    fs::create_dir_all(&scratch.path).unwrap();
    fs::write(scratch.path.join("README"), b"quiet").unwrap();
    let selection = PostgresSelection::new(&url, &scratch.schema);
    ProjectApi::new()
        .create_postgresql_store(CreateRequest {
            store: StoreSelection::Postgres(selection.clone()),
            policy: StoragePolicy::frozen_default(),
            catalog: catalog(),
        })
        .unwrap();
    // The limit, for the sessions this address opens.
    const LIMIT: &str = "-c idle_session_timeout=300ms";
    let short = match url.contains("://") {
        true => {
            let and = if url.contains('?') { '&' } else { '?' };
            let limit = LIMIT.replace(' ', "%20").replace('=', "%3D");
            format!("{url}{and}options={limit}")
        }
        false => format!("{url} options='{LIMIT}'"),
    };
    let mut other = postgres::Client::connect(&short, postgres::NoTls).unwrap();
    let selection = PostgresSelection::new(&short, &scratch.schema);
    let handles = PostgresHandles::open_writable(&selection, BINDING, CURSOR).unwrap();
    let (kind, scope) = (GcIntentKind::Init, GcScopeKind::Project);
    let stack = LayerStackId::from_authority([9; 16]);
    let label = GcIntent::shared([7; 16], kind, scope, stack.as_slice());
    handles.history.gc_register(&label).unwrap();
    // A merge's label lifts nothing.
    let merge = PostgresHandles::open_writable(&selection, BINDING, CURSOR).unwrap();
    let stack = LayerStackId::from_authority([10; 16]);
    let label = GcIntent::shared([8; 16], GcIntentKind::Merge, scope, stack.as_slice());
    merge.history.gc_register(&label).unwrap();
    std::thread::sleep(Duration::from_millis(900));
    assert!(other.simple_query("SELECT 1").is_err(), "no limit");
    assert!(merge.history.gc_release(&[8; 16]).is_err(), "no limit");
    handles.history.gc_release(&[7; 16]).unwrap();
    handles.close();
}

/// An import whose connection ends never opens another: it publishes nothing
/// and cannot even give its label back. A compaction relies on it: with the
/// Store key alone it takes every import label for dead (#1685).
#[test]
fn an_import_never_reopens_its_connection() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    let scratch = Scratch {
        path: std::env::temp_dir().join(format!("lfs544-lost-{}", std::process::id())),
        url: url.clone(),
        schema: format!("lfs544_lost_{}", std::process::id()),
    };
    let _ = fs::remove_dir_all(&scratch.path);
    fs::create_dir_all(&scratch.path).unwrap();
    fs::write(scratch.path.join("README"), b"lost").unwrap();
    // Advisory keys are database-wide: a Store of its own.
    let binding = scratch.schema.as_bytes();
    let selection = PostgresSelection::new(&url, &scratch.schema);
    let import = || {
        let store = StoreSelection::Postgres(selection.clone());
        let branch = BranchId::from_authority([1; 16]);
        add_request(AddRequest {
            binding: binding.to_vec(),
            ..request(store, &scratch.path, "app", branch)
        })
    };
    ProjectApi::new()
        .create_postgresql_store(CreateRequest {
            store: StoreSelection::Postgres(selection.clone()),
            policy: StoragePolicy::frozen_default(),
            catalog: HistoryCatalogConfig {
                binding_key: binding.to_vec(),
                ..catalog()
            },
        })
        .unwrap();

    // The import waits for this lock with its project's first row, and its
    // connection is ended there.
    let mut holder = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let mut held = holder.transaction().unwrap();
    held.batch_execute(&format!(
        "LOCK TABLE {}.layer_stack IN EXCLUSIVE MODE",
        scratch.schema
    ))
    .unwrap();
    let blocker: i32 = (held.query_one("SELECT pg_backend_pid()", &[]).unwrap()).get(0);
    let mut admin = postgres::Client::connect(&url, postgres::NoTls).unwrap();
    let lost = std::thread::scope(|scope| {
        let importing = scope.spawn(import);
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let ended = admin
                .query(
                    "SELECT pg_terminate_backend(pid, 30000) FROM pg_stat_activity \
                      WHERE backend_type='client backend' AND $1=ANY(pg_blocking_pids(pid))",
                    &[&blocker],
                )
                .unwrap();
            if !ended.is_empty() {
                break;
            }
            assert!(!importing.is_finished(), "the import did not wait");
            assert!(Instant::now() < until, "the import did not publish");
            std::thread::sleep(Duration::from_millis(10));
        }
        importing.join().unwrap()
    });
    held.rollback().unwrap();
    assert!(lost.is_err(), "{lost:?}");
    let mut labels = || -> Vec<String> {
        let sql = format!(
            "SELECT kind || ' ' || state FROM {}.gc_intent",
            scratch.schema
        );
        let rows = admin.query(&sql, &[]).unwrap();
        rows.iter().map(|row| row.get(0)).collect()
    };
    // Neither its release nor its `uncertain` mark reached the Store.
    assert_eq!(labels(), ["init live"]);

    let opened = PostgresHandles::open_writable(&selection, binding, CURSOR).unwrap();
    assert!(projects(&opened.history).unwrap().is_empty());
    opened.compact(&CompactRequest::default()).unwrap();
    assert_eq!(labels(), [""; 0]);
    import().unwrap();
}
