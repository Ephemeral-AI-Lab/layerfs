#![allow(dead_code)]
//! Shared fixtures for the catalog's external tests.
//!
//! Everything here goes through the public API: `sqlite::create`,
//! `sqlite::open_read_only` and the `HistoryCatalog` methods. No private item is
//! reached and no statement is issued against the catalog by the tests.

use layerfs_content::ObjectId;
use layerfs_history::{
    BranchId, CatalogId, HistoryCatalog, HistoryCatalogConfig, HistoryName, LayerId, LayerStackId,
    NodeId, WorkspaceId,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// A temporary directory removed when the test ends.
pub struct Temp(PathBuf);

impl Temp {
    /// Creates one uniquely named directory.
    pub fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "layerfs-history-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            name
        ));
        std::fs::create_dir_all(&path).expect("temporary directory");
        Self(path)
    }

    /// The directory path.
    pub fn path(&self) -> &std::path::Path {
        &self.0
    }

    /// A file path inside this directory.
    pub fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The binding key every fixture catalog uses.
pub const BINDING: &[u8] = b"layerfs-history-test-binding";

/// Creates one fresh writable catalog inside this process.
pub fn create(path: &std::path::Path) -> sqlite::SqliteCatalog {
    sqlite::create(
        path,
        &HistoryCatalogConfig {
            cursor_key: [71; 32],
            binding_key: BINDING.to_vec(),
            incarnation: 7,
        },
    )
    .expect("catalog creation")
}

/// Opens one existing catalog read-only.
pub fn reopen(path: &std::path::Path) -> sqlite::SqliteCatalog {
    sqlite::open_read_only(path, BINDING, [71; 32]).expect("read-only reopen")
}

/// The catalog identity of the fixture binding.
pub fn catalog_id() -> CatalogId {
    CatalogId::derive(BINDING).expect("catalog identity")
}

/// One deterministic root identity.
pub fn root(tag: u8) -> ObjectId {
    ObjectId::for_bytes(&[b"layerfs/test/root/".as_slice(), &[tag]].concat())
}

/// One deterministic stack identity.
pub fn stack(body: u8) -> LayerStackId {
    LayerStackId::from_authority([body; 16])
}

/// One deterministic Branch identity.
pub fn branch_id(body: u8) -> BranchId {
    BranchId::from_authority([body; 16])
}

/// One deterministic Workspace incarnation.
pub fn workspace(body: u8) -> WorkspaceId {
    WorkspaceId::from_authority([body; 32]).expect("Workspace incarnation")
}

/// One checked history name.
pub fn name(text: &str) -> HistoryName {
    HistoryName::new(text).expect("history name")
}

/// The genesis Layer identity of one stack and root.
pub fn genesis(stack: LayerStackId, root: ObjectId) -> LayerId {
    LayerId::derive(stack, None, root)
}

/// The heads a `project.hide_path` caller validates its path against and
/// names to `gc_remove_path`, as `store-service` does: main's head Layer and
/// every Branch head, in pages.
pub fn checked(history: &dyn HistoryCatalog, stack: LayerStackId) -> Vec<NodeId> {
    let record = history.layer_stack(stack).unwrap().expect("the project");
    let mut heads = vec![NodeId::Layer(record.head_layer)];
    let mut page = layerfs_history::Page {
        cursor: None,
        limit: layerfs_history::MAXIMUM_PAGE_RECORDS,
    };
    loop {
        let found = history.branches(stack, &page).unwrap();
        heads.extend(found.records.iter().map(|branch| {
            branch
                .head_commit
                .map_or(NodeId::Layer(branch.base_layer), NodeId::Commit)
        }));
        match found.continuation {
            Some(cursor) => page.cursor = Some(cursor),
            None => break,
        }
    }
    heads
}

// Test-only public API fixture facade; no engine imports in domain source.
pub mod sqlite {
    use layerfs_history::{HistoryCatalogConfig, HistoryError, HistoryResult};
    use layerfs_persistence::{
        HistoryProvider, PersistenceConfig, SqliteHandles, SqlitePersistenceProfile,
    };
    use layerfs_storage::StoragePolicy;
    pub type SqliteCatalog = HistoryProvider;
    pub fn create(
        path: &std::path::Path,
        config: &HistoryCatalogConfig,
    ) -> HistoryResult<SqliteCatalog> {
        SqliteHandles::create(
            PersistenceConfig::sqlite(path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
            StoragePolicy::frozen_default(),
            config,
        )
        .map(|h| h.history)
        .map_err(|_| HistoryError::Integrity("persistence open"))
    }
    pub fn open_read_only(
        path: &std::path::Path,
        binding: &[u8],
        cursor: [u8; 32],
    ) -> HistoryResult<SqliteCatalog> {
        SqliteHandles::open_read_only(
            PersistenceConfig::sqlite(path).with_sqlite_profile(SqlitePersistenceProfile::Normal),
            binding,
            cursor,
        )
        .map(|h| h.history)
        .map_err(|_| HistoryError::Integrity("persistence open"))
    }
}

pub mod doctor;
pub mod marks;
pub mod metrics;
pub mod pg;
pub mod upgrade;
