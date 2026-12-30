//! A new empty, private NTFS project for the native Store tests.
//! Windows Init only accepts an empty source. No host import takes place.
use crate::support::Fixture;
use std::{fs, path::PathBuf};

pub(super) fn empty(directory: PathBuf) -> Fixture {
    use crate::installed::{self, BINDING, CURSOR};
    use layerfs_history::{BranchId, HistoryCatalogConfig, HistoryName, LayerStackId};
    use layerfs_persistence::{PersistenceConfig, SqlitePersistenceProfile, StoreSelection};
    use layerfs_project::{
        store::{AddRequest, CreateRequest, ProjectApi},
        CommandUser, InitCounters,
    };
    use layerfs_storage::StoragePolicy;
    use layerfs_telemetry::timer::Timing;
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    let data = directory.join("store");
    let source = directory.join("source");
    for dir in [&directory, &data, &source] {
        fs::create_dir(dir).unwrap();
    }
    let config = PersistenceConfig::sqlite(data.join("store.sqlite"))
        .with_sqlite_profile(SqlitePersistenceProfile::Normal);
    let api = ProjectApi::new();
    api.create_store(CreateRequest {
        store: StoreSelection::Sqlite(config.clone()),
        policy: StoragePolicy::frozen_default(),
        catalog: HistoryCatalogConfig {
            binding_key: BINDING.to_vec(),
            cursor_key: CURSOR,
            incarnation: 1,
        },
    })
    .unwrap();
    let branch = BranchId::from_authority([24; 16]);
    let request = AddRequest {
        store: StoreSelection::Sqlite(config.clone()),
        source,
        binding: BINDING.to_vec(),
        cursor_key: CURSOR,
        stack: LayerStackId::from_authority([23; 16]),
        stack_name: HistoryName::new("installed").unwrap(),
        branch,
        branch_name: HistoryName::new("main").unwrap(),
        scope_seed: [31; 32],
        commands: CommandUser::default(),
        deadline: Instant::now() + Duration::from_secs(20),
    };
    let added = Timing::disabled("installed.empty", |timer| {
        api.add_project(request, timer, Arc::new(InitCounters::new()))
    })
    .0
    .unwrap();
    assert_eq!(added.initialized.entries, 1);
    assert_eq!(added.initialized.root, added.branch.effective_root);
    Fixture::open(installed::Fixture {
        directory,
        config,
        branch,
        count: 0,
    })
}
