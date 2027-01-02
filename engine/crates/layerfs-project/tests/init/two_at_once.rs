//! Two imports at once into one Store, on SQLite and on PostgreSQL: each has
//! the tree it has alone and reads back whole.
//!
//! The PostgreSQL half needs `LAYERFS_TEST_POSTGRES_URL`, as `postgresql.rs`.
use crate::support::{
    at_first_publication::AtFirstPublication, memory_history::MemoryHistory,
    memory_metadata::MemoryMetadata, storage, Fixture,
};
use layerfs_history::{HistoryCatalog, HistoryCatalogConfig, HistoryName, LayerStackId};
use layerfs_persistence::{
    HistoryProvider, PersistenceConfig, PostgresHandles, PostgresSelection, SqliteHandles,
};
use layerfs_project::{init, InitRequest, Initialized};
use layerfs_storage::{port::PackPersistence, Storage, StoragePolicy};
use layerfs_telemetry::timer::Timing;
use std::{
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};

const BINDING: &[u8] = b"init-two-at-once";
const CURSOR: [u8; 32] = [83; 32];

fn catalog() -> HistoryCatalogConfig {
    HistoryCatalogConfig {
        binding_key: BINDING.to_vec(),
        cursor_key: CURSOR,
        incarnation: 1,
    }
}

/// Imports the source as the project `id`, which has a scope of its own.
fn import(
    source: &Fixture,
    storage: &Storage,
    history: &dyn HistoryCatalog,
    id: u8,
) -> Initialized {
    let request = InitRequest {
        source: &source.source,
        store_folder: None,
        stack: LayerStackId::from_authority([id; 16]),
        name: HistoryName::new(&format!("project-{id}")).unwrap(),
        scope_seed: [id; 32],
        deadline: Instant::now() + Duration::from_secs(60),
    };
    Timing::disabled("project.init", |scope| {
        init(storage, history, request, scope)
    })
    .0
    .unwrap()
}

/// `open` makes one session of one Store, for each import its own.
fn check(open: impl Fn() -> (Arc<dyn PackPersistence>, HistoryProvider) + Sync) {
    // The files of the smaller source are in the other too: both imports save
    // them, and both save some of their own.
    let sources = [Fixture::new(300), Fixture::new(500)];
    // Neither publishes anything before the other has something to publish.
    let ((to_one, from_one), (to_two, from_two)) = (mpsc::channel(), mpsc::channel());
    let meets = [(to_two, from_one), (to_one, from_two)];
    let done: Vec<Initialized> = std::thread::scope(|scope| {
        let imports: Vec<_> = (1..)
            .zip(&sources)
            .zip(meets)
            .map(|((id, source), (here, there))| {
                let open = &open;
                scope.spawn(move || {
                    let (packs, history) = open();
                    let meet = move || {
                        here.send(()).unwrap();
                        (there.recv_timeout(Duration::from_secs(30))).expect("the other import");
                    };
                    let storage = storage(Arc::new(AtFirstPublication::over(packs, meet)));
                    import(source, &storage, &history, id)
                })
            })
            .collect();
        let done = imports.into_iter().map(|import| import.join().unwrap());
        done.collect()
    });
    let (packs, history) = open();
    let store = storage(packs);
    for ((id, source), both) in (1..).zip(&sources).zip(&done) {
        source.verify_namespace(&store, &history, both);
        let memory = storage(Arc::new(MemoryMetadata::default()));
        let alone = import(source, &memory, &MemoryHistory::default(), id);
        assert_eq!(both.root, alone.root, "project {id}");
    }
}

#[test]
fn two_imports_at_once_into_sqlite() {
    let folder = Fixture::new(0);
    let config = || PersistenceConfig::sqlite(folder.path.join("store.sqlite"));
    SqliteHandles::create(config(), StoragePolicy::frozen_default(), &catalog())
        .unwrap()
        .close();
    check(|| {
        let handles = SqliteHandles::open_writable(config(), BINDING, CURSOR).unwrap();
        (handles.storage, handles.history)
    });
}

#[test]
fn two_imports_at_once_into_postgresql() {
    let Ok(url) = std::env::var("LAYERFS_TEST_POSTGRES_URL") else {
        eprintln!("NOT_RUN: LAYERFS_TEST_POSTGRES_URL is unset");
        return;
    };
    struct Schema(String, String);
    impl Drop for Schema {
        fn drop(&mut self) {
            if let Ok(mut client) = postgres::Client::connect(&self.0, postgres::NoTls) {
                let _ = client.batch_execute(&format!("DROP SCHEMA IF EXISTS {} CASCADE", self.1));
            }
        }
    }
    let schema = Schema(url, format!("lfs544_two_{}", std::process::id()));
    let selection = PostgresSelection::new(&schema.0, &schema.1);
    PostgresHandles::create(&selection, StoragePolicy::frozen_default(), &catalog())
        .unwrap()
        .close();
    check(|| {
        let handles = PostgresHandles::open_writable(&selection, BINDING, CURSOR).unwrap();
        (handles.storage, handles.history)
    });
}
