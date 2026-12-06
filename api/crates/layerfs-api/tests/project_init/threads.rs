//! An import whose first constructor thread the OS refused to start
//! (layerfs-project#213): the Init is refused, and the same folder is
//! imported once threads are admitted.
use crate::thread_limit;
use layerfs_history::{BranchId, HistoryCatalogConfig, HistoryName, LayerStackId};
use layerfs_persistence::{PersistenceConfig, SqlitePersistenceProfile};
use layerfs_project::store::{InitRequest, ProjectApi};
use layerfs_storage::StoragePolicy;
use layerfs_telemetry::timer::Timing;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// In the copy: the Init under the limit, then the same once the limit is
/// gone, each into its own Store.
fn import_copy(copy: &thread_limit::Copy) {
    let token = copy.arg();
    copy.ready();
    copy.limited(format!("{:?}", imported(&token.join("under"))));
    copy.restored(format!("{:?}", imported(&token.join("after"))));
}

/// Imports a folder with one file into a new sealed Store under `token`:
/// how many entries it has, or the Init's error.
fn imported(token: &Path) -> Result<u64, String> {
    std::fs::create_dir_all(token).unwrap();
    let source = token.join("source");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(source.join("file"), b"one file\n").unwrap();
    let request = InitRequest {
        source,
        store: PersistenceConfig::sqlite(token.join("sealed.sqlite"))
            .with_sqlite_profile(SqlitePersistenceProfile::Normal),
        locator: "/store/store.sqlite".into(),
        policy: StoragePolicy::frozen_default(),
        catalog: HistoryCatalogConfig {
            binding_key: b"thread-limit-proof".to_vec(),
            cursor_key: [29; 32],
            incarnation: 1,
        },
        stack: LayerStackId::from_authority([21; 16]),
        stack_name: HistoryName::new("project").unwrap(),
        branch: BranchId::from_authority([22; 16]),
        branch_name: HistoryName::new("main").unwrap(),
        scope_seed: [23; 32],
        deadline: Instant::now() + Duration::from_secs(5),
    };
    Timing::disabled("thread-limit.init", |timer| {
        ProjectApi::new().init(request, timer)
    })
    .0
    .map(|project| project.initialized.entries)
    .map_err(|error| error.to_string())
}

#[test]
fn thread_limit_an_import_whose_constructor_did_not_start_is_refused() {
    const ENTRY: &str =
        "threads::thread_limit_an_import_whose_constructor_did_not_start_is_refused";
    if let Some(copy) = thread_limit::copy("import-file") {
        return import_copy(&copy);
    }
    let token: PathBuf =
        std::env::temp_dir().join(format!("layerfs-import-threads-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&token);
    std::fs::create_dir_all(&token).unwrap();
    let Some(mut parent) = thread_limit::Parent::start("import-file", ENTRY, &token) else {
        eprintln!("NOT_RUN thread_limit: only Linux, through prlimit, denies a copy its threads");
        let _ = std::fs::remove_dir_all(&token);
        return;
    };
    // one task more than the user holds: the open Store's checkpoint thread
    // takes it, and the first constructor is refused before a file is fed
    parent.deny_all_but(1);
    assert_eq!(
        parent.limited(),
        "Err(\"Project Init: Project(WorkerUnavailable)\")"
    );
    assert_eq!(parent.restored(), "Ok(2)");
    parent.finish();
    let _ = std::fs::remove_dir_all(&token);
}
