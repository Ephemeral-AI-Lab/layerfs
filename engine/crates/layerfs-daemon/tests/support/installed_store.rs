//! Real sealed Store fixture; the copy is an external install fixture, not F5.
use layerfs_history::{
    BranchId, ForkRequest, ForkSource, HistoryCatalog, HistoryCatalogConfig, HistoryName,
    LayerStackId,
};
use layerfs_persistence::{
    PersistenceConfig, SqliteAcquisitionSchema, SqliteHandles, SqlitePersistenceProfile,
};
use layerfs_project::{init, InitRequest};
use layerfs_storage::{Storage, StoragePolicy};
use layerfs_telemetry::timer::Timing;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

pub const BINDING: &[u8] = b"daemon-installed-store";
pub const CURSOR: [u8; 32] = [43; 32];
/// Creates one directory owner-only (`0700`) as any directory holding a Store
/// file must be: the kernel guard refuses one that grants a group or other bit
/// (#663), and the daemon installs every Store that way.
fn private_directory(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    }
    #[cfg(not(unix))]
    std::fs::create_dir(path).unwrap();
}
/// A sealed Store installed as a consumer sees it.
pub struct Fixture {
    /// Everything this fixture owns. It stays traversable (`0755`): mounted
    /// Workspaces, the overlay template and the kernel source live here, and
    /// tests run commands as another uid inside them. Only `store/` below is
    /// private.
    pub directory: PathBuf,
    pub config: PersistenceConfig,
    pub branch: BranchId,
    pub count: usize,
}
impl Fixture {
    pub fn new(count: usize, label: &str) -> Self {
        Self::built(label, |source| {
            for n in 0..count {
                std::fs::write(source.join(format!("file-{n:06}")), bytes(n)).unwrap();
            }
            count
        })
    }
    /// `build` fills the kernel source and returns its entry count below the
    /// root; it may read the finished tree before the source is removed.
    pub fn built(label: &str, build: impl FnOnce(&std::path::Path) -> usize) -> Self {
        // Two tests of one program may use the same label at the same time.
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let directory = std::env::temp_dir().join(format!(
            "layerfs-installed-{}-{}-{label}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let store_directory = directory.join("store");
        private_directory(&store_directory);
        let source = directory.join("source");
        std::fs::create_dir(&source).unwrap();
        let count = build(&source);
        let sealed = store_directory.join("sealed.sqlite");
        let config = PersistenceConfig::sqlite(&sealed)
            .with_sqlite_profile(SqlitePersistenceProfile::Normal)
            .with_sqlite_acquisition(SqliteAcquisitionSchema::Tables);
        let handles = SqliteHandles::create(
            config.clone(),
            StoragePolicy::frozen_default(),
            &HistoryCatalogConfig {
                binding_key: BINDING.to_vec(),
                cursor_key: CURSOR,
                incarnation: 1,
            },
        )
        .unwrap();
        let storage = Storage::new(handles.storage.clone()).unwrap();
        let initialized = Timing::disabled("installed.init", |timing| {
            init(
                &storage,
                &handles.history,
                InitRequest {
                    source: &source,
                    acquisition: &handles.acquisition,
                    stack: LayerStackId::from_authority([23; 16]),
                    name: HistoryName::new("installed").unwrap(),
                    scope_seed: [31; 32],
                    deadline: Instant::now() + Duration::from_secs(10),
                },
                timing,
            )
        })
        .0
        .unwrap();
        assert_eq!(initialized.entries, count as u64 + 1);
        let branch = BranchId::from_authority([24; 16]);
        handles
            .history
            .fork(&ForkRequest {
                stack: initialized.stack.id,
                branch,
                name: HistoryName::new("main").unwrap(),
                source: ForkSource::Layer(initialized.stack.head_layer),
            })
            .unwrap();
        drop(storage);
        let sealed = handles.seal().unwrap();
        let installed = store_directory.join("store.sqlite");
        std::fs::copy(sealed.path, &installed).unwrap();
        // No source or sealed original remains available to the consumer.
        std::fs::remove_dir_all(source).unwrap();
        std::fs::remove_file(&config.path).unwrap();
        Self {
            directory,
            config: PersistenceConfig {
                path: installed,
                ..config
            },
            branch,
            count,
        }
    }
    pub fn cleanup(self) {
        std::fs::remove_dir_all(self.directory).unwrap();
    }
}
pub fn bytes(n: usize) -> Vec<u8> {
    format!("complete installed file {n:06}\n").into_bytes()
}
