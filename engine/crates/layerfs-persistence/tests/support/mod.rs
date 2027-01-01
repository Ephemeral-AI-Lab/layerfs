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

/// Hides a path as `store-service` does: admitted, with every head checked.
/// An unknown project names no head.
pub fn hide_path(
    history: &dyn HistoryCatalog,
    request: &layerfs_history::PathRemovalRequest,
) -> layerfs_history::HistoryResult<layerfs_history::PathRemovalOutcome> {
    use layerfs_history::{GcIntent, GcIntentKind, GcScopeKind};
    let intent = GcIntent::operation(
        [0x6d; 16],
        GcIntentKind::Removal,
        GcScopeKind::Project,
        request.stack.as_slice(),
    )
    .named(Some("shop"), None);
    let heads = match history.layer_stack(request.stack)? {
        Some(_) => checked(history, request.stack),
        None => Vec::new(),
    };
    history.gc_remove_path(request, &heads, &intent)
}

/// Statements that take one project's history rows away for good, as only a
/// compaction does; `stack` is its id as a literal. The caller runs them in one
/// transaction with deferred foreign keys, after the Store totals.
pub fn project_row_deletes(stack: &str) -> String {
    let runs = format!(
        "SELECT l.run FROM commit_lineage l JOIN \"commit\" c ON c.commit_id=l.commit_id \
         WHERE c.layer_stack_id={stack}"
    );
    format!(
        "DELETE FROM absorbed WHERE run IN ({runs});
         DELETE FROM reach WHERE key={stack} OR key IN ({runs});
         DELETE FROM commit_lineage WHERE commit_id IN \
             (SELECT commit_id FROM \"commit\" WHERE layer_stack_id={stack});
         DELETE FROM layer_lineage WHERE layer_stack_id={stack};
         DELETE FROM branch WHERE layer_stack_id={stack};
         DELETE FROM \"commit\" WHERE layer_stack_id={stack};
         DELETE FROM layer WHERE layer_stack_id={stack};
         DELETE FROM layer_stack WHERE layer_stack_id={stack};"
    )
}

/// The logical bytes of one project's Layers and Commits.
pub fn project_logical(stack: &str) -> String {
    format!(
        "(SELECT coalesce(sum(logical),0) FROM layer WHERE layer_stack_id={stack})+\
         (SELECT coalesce(sum(logical),0) FROM \"commit\" WHERE layer_stack_id={stack})"
    )
}

/// The project's rows gone from a SQLite Store another handle has open.
pub fn delete_project_rows(path: &std::path::Path, stack: LayerStackId) {
    let mut literal = String::from("X'");
    for byte in stack.as_slice() {
        std::fmt::Write::write_fmt(&mut literal, format_args!("{byte:02X}")).unwrap();
    }
    let stack = literal + "'";
    let sql = rusqlite::Connection::open(path).unwrap();
    sql.busy_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    sql.execute_batch(&format!(
        "BEGIN IMMEDIATE; PRAGMA defer_foreign_keys=ON;
         UPDATE store_totals SET logical=logical-({}) WHERE id=1;
         {} COMMIT;",
        project_logical(&stack),
        project_row_deletes(&stack)
    ))
    .unwrap();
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
pub mod small_step;
pub mod upgrade;
