//! The global Store: embedded SQLite (the Normal profile; Durable is
//! disabled by the owner) or PostgreSQL (#506).
#![deny(unsafe_code)]
#![deny(missing_docs)]
pub(crate) mod acquisition;
mod backend;
pub(crate) mod config;
pub mod diagnostic;
/// Garbage collection: admission, the mark and its spill, and compaction metrics.
pub mod gc;
mod history;
/// Test-only re-exports for unit checks that live outside product source.
#[doc(hidden)]
pub mod internals;
pub mod plugin;
mod storage;
pub mod upgrade;
pub use backend::error::{
    outdated_store, store_before_2_0, upgradable_store, GC_INTENT_COMMIT, OLD_STORE_UPGRADER,
};
pub use backend::postgresql::compact::PostgresCompactError;
pub use backend::postgresql::hybrid_schema::{
    CatalogOutboxEntry, HybridPostgresConfig, PostgresHybridCatalog,
};
pub use backend::postgresql::server::access::{
    access as postgresql_access, access_before as postgresql_access_before, PostgresAccess,
};
pub use backend::postgresql::server::status::{
    compact_status as postgresql_compact_status, status as postgresql_status,
    PostgresCompactOpStatus, PostgresStatus, PostgresStatusError,
};
pub use backend::postgresql::session::connection::{
    dial_limit as postgresql_dial_limit, HANDSHAKE as POSTGRESQL_HANDSHAKE,
};
pub use backend::postgresql::session::first::FirstRead;
pub use backend::postgresql::session::reopen::one_call;
pub use backend::sqlite::acquisition::AcquisitionProvider;
pub use backend::sqlite::compact::{checked_compact_op_status, compact_op_status, CompactOpStatus};
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use backend::sqlite::lifecycle::headroom::STORE_HEADROOM_BYTES;
pub use backend::sqlite::lifecycle::heads::{heads_digest, read_heads};
pub use backend::sqlite::lifecycle::lost::{lost, Losses, Lost};
pub use backend::sqlite::lifecycle::reclamation::{SpaceReclamation, RECLAMATION_PAGE_LIMIT};
pub(crate) use backend::sqlite::objects::provider as storage_provider;
pub use backend::sqlite::session::connection::{ConnectionProfile, SqlWork};
pub use backend::sqlite::session::statement_work::StatementPhaseWork;
pub use backend::sqlite::session::thread_work::{
    profile_statements, take_statement_profile, thread_work, StatementCost,
};
pub use config::postgresql::{
    PostgresAcquisition, PostgresHandles, PostgresLaneHold, PostgresStorage,
};
pub use config::postgresql_options::{
    PersistenceConfig, PostgresCheck, PostgresSelection, SqliteAcquisitionSchema, SqlitePackLayout,
    SqlitePersistenceProfile, SynchronousCommit, READER_CHECK_TIMEOUT, READER_IDLE_CHECK_MS,
};
pub use config::selection::{Handles, StoreFile, StoreSelection};
pub use config::sqlite::SealedStore;
pub use config::sqlite::SqliteHandles;
pub use config::sqlite::{DeferredSqliteWriter, SqliteWriter};
pub use gc::admission::intents::{has_place_view, with_place_view};
pub use gc::compact::{
    CompactFailpoint, CompactKeptWaste, CompactPath, CompactReceipt, CompactRequest,
    CompactResidue, CompactStatus, CompactZeroReason, OwnerLiveness, DELTA_BASE_REFERENCES_CAP,
    POSTGRES_COMPACT_PHASES, SQLITE_COMPACT_PHASES,
};
pub use history::{
    Committer, Fused, HistoryProvider, KeptHistory, KeptNode, KeptNodeId, KeptObjects, KeptWaste,
    MarkResult, Sequence, Spans, FIXED_ROWS as FUSED_FIXED_ROWS, HINT_BATCH_ROWS,
};
/// The PostgreSQL client's own reading of a connection URL (its `FromStr`
/// is tokio-postgres's `UrlParser`), the one every Store session dials
/// with: control reads a Store's URL with it, never with a parser of its own.
pub use postgres::config::{
    Config as PostgresConfig, Host as PostgresHost, LoadBalanceHosts as PostgresLoadBalanceHosts,
};
pub use storage::local_disk::{local_filesystem, one_kernel, NotLocal, LOCAL_NAMES};
pub(crate) use storage::publication;
pub use storage::spill::merge_records::{
    MergeRecords, MergeRecordsWork, MergeScratch, MERGE_LEASE, RESIDENT_BYTES,
};
pub use storage::spill::sort::unnamed_file;
pub use storage_provider::StorageProvider;
