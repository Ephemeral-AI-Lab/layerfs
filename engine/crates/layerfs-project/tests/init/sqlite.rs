//! Canonical namespace oracle over both explicit embedded Store profiles.
//!
//! The same Store opens on macOS/Linux. Unsupported platforms retain
//! the explicit before-file-creation refusal.
use crate::support;
use layerfs_history::HistoryCatalogConfig;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use layerfs_persistence::SqliteAcquisitionSchema;
use layerfs_persistence::{PersistenceConfig, SqliteHandles, SqlitePersistenceProfile};
use layerfs_storage::StoragePolicy;
use support::*;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[test]
fn an_unsupported_platform_refuses_the_store_before_any_file_exists() {
    use layerfs_storage::port::PersistenceError;
    for selected in DEVELOPMENT_PROFILES {
        let fixture = Fixture::new(0);
        let store = fixture.path.join("store.sqlite");
        let refused = SqliteHandles::create(
            PersistenceConfig::sqlite(&store).with_sqlite_profile(selected),
            StoragePolicy::frozen_default(),
            &HistoryCatalogConfig {
                binding_key: b"init-sqlite".to_vec(),
                cursor_key: [71; 32],
                incarnation: 1,
            },
        );
        assert!(
            matches!(refused, Err(PersistenceError::BackendUnavailable)),
            "{selected:?} must be refused on this platform"
        );
        assert!(!store.exists(), "a refused Store creates no file");
    }
}
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn selected_profiles_init_100_and_1000_pass_the_full_namespace_oracle() {
    for selected in DEVELOPMENT_PROFILES {
        for count in [100, 1000] {
            let fixture = Fixture::new(count);
            let h = SqliteHandles::create(
                PersistenceConfig::sqlite(fixture.path.join("store.sqlite"))
                    .with_sqlite_profile(selected)
                    .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables),
                StoragePolicy::frozen_default(),
                &HistoryCatalogConfig {
                    binding_key: b"init-sqlite".to_vec(),
                    cursor_key: [71; 32],
                    incarnation: 1,
                },
            )
            .unwrap();
            let storage = storage(h.storage.clone());
            let initialized = fixture.run_beside(&storage, &h.history, Some(&fixture.path));
            fixture.verify_namespace(&storage, &h.history, &initialized);
            // The provider-backed root is the one the memory ports derive.
            let memory = support::storage(std::sync::Arc::new(
                memory_metadata::MemoryMetadata::default(),
            ));
            let reference = fixture.run(&memory, &memory_history::MemoryHistory::default());
            assert_eq!(initialized.root, reference.root);
            assert_eq!(initialized.entries, reference.entries);
            println!(
                "DIAGNOSTIC {selected:?}-init-{count} SQL={:?} namespace={:?}",
                h.diagnostics().unwrap(),
                initialized.namespace_work
            );
            drop(storage);
            h.seal().unwrap();
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn attempt(
    fixture: &Fixture,
    handles: &SqliteHandles,
    store_folder: &std::path::Path,
) -> Result<layerfs_project::Initialized, layerfs_project::ProjectError> {
    use layerfs_history::{HistoryName, LayerStackId};
    use layerfs_project::{init, InitRequest};
    use std::time::{Duration, Instant};
    let storage = storage(handles.storage.clone());
    layerfs_telemetry::timer::Timing::disabled("project.init", |scope| {
        init(
            &storage,
            &handles.history,
            InitRequest {
                source: &fixture.source,
                store_folder: Some(store_folder),
                stack: LayerStackId::from_authority([19; 16]),
                name: HistoryName::new("main").unwrap(),
                scope_seed: [29; 32],
                deadline: Instant::now() + Duration::from_secs(60),
            },
            scope,
        )
    })
    .0
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn create(store: &std::path::Path, acquisition: SqliteAcquisitionSchema) -> SqliteHandles {
    SqliteHandles::create(
        PersistenceConfig::sqlite(store).with_sqlite_acquisition(acquisition),
        StoragePolicy::frozen_default(),
        &HistoryCatalogConfig {
            binding_key: b"init-sqlite".to_vec(),
            cursor_key: [71; 32],
            incarnation: 1,
        },
    )
    .unwrap()
}

/// Init writes no row of its own to the Store, so one created without the
/// tables older versions kept such rows in takes a project too.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_store_without_acquisition_tables_takes_a_project() {
    use layerfs_history::{HistoryCatalog, LayerStackId};
    let fixture = Fixture::new(20);
    let store = fixture.path.join("store.sqlite");
    let handles = create(&store, SqliteAcquisitionSchema::Absent);
    let initialized = attempt(&fixture, &handles, &fixture.path).unwrap();
    fixture.verify_namespace(
        &storage(handles.storage.clone()),
        &handles.history,
        &initialized,
    );
    let stack = LayerStackId::from_authority([19; 16]);
    assert!(handles.history.layer_stack(stack).unwrap().is_some());
}

/// A Store inside the source would be read while it is written and imported
/// as part of the root.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn a_store_inside_the_source_is_refused_before_anything_begins() {
    use layerfs_history::{HistoryCatalog, LayerStackId};
    use layerfs_project::ProjectError;
    let fixture = Fixture::new(5);
    let inside = fixture.source.join("d0/state");
    std::fs::create_dir(&inside).unwrap();
    let handles = create(
        &inside.join("store.sqlite"),
        SqliteAcquisitionSchema::Tables,
    );
    let error = attempt(&fixture, &handles, &inside).unwrap_err();
    assert!(
        matches!(error, ProjectError::StoreInsideSource),
        "{error:?}"
    );
    let stack = LayerStackId::from_authority([19; 16]);
    assert!(handles.history.layer_stack(stack).unwrap().is_none());
}

/// Owner direction 2026-11-23: Normal is the sole active development
/// verification profile. Durable execution of these bodies is NOT_RUN —
/// deferred by owner for Normal-only development. Durable support and its
/// retained historical receipts are unchanged.
const DEVELOPMENT_PROFILES: [SqlitePersistenceProfile; 1] = [SqlitePersistenceProfile::Normal];
