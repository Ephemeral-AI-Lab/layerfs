//! #533 step 10b: a new PostgreSQL Store is empty, an existing schema is never
//! created over, and only the Store's own binding opens it.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
use crate::chains::{url, Store, BINDING, CURSOR};
use layerfs_history::{HistoryCatalog, HistoryCatalogConfig, HistoryName};
use layerfs_persistence::PostgresHandles;
use layerfs_storage::{port::PersistenceError, StoragePolicy};

#[test]
fn a_new_store_is_empty_refuses_a_second_create_and_reopens() {
    let Some(url) = url() else { return };
    let store = Store::new(&url, "create");
    let created = &store.handles;
    assert!(created
        .history
        .layer_stack_named(&HistoryName::new("main").unwrap())
        .unwrap()
        .is_none());
    assert_eq!(created.history.statistics().unwrap().canonical, 0);
    // An existing schema is refused with nothing written, never merged into.
    let again = PostgresHandles::create(
        &store.selection,
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: CURSOR,
            incarnation: 1,
        },
    );
    assert_eq!(
        again.err(),
        Some(PersistenceError::Refused {
            status: "schema exists".to_owned()
        })
    );
    // Another home reads the binding, then opens it read-only and writable.
    assert_eq!(PostgresHandles::binding(&store.selection).unwrap(), BINDING);
    assert!(PostgresHandles::open_writable(&store.selection, b"another", CURSOR).is_err());
    PostgresHandles::open_read_only(&store.selection, BINDING, CURSOR).unwrap();
    PostgresHandles::open_writable(&store.selection, BINDING, CURSOR).unwrap();
}
