//! §7/§11 compaction types, sidecar constants and the error classification.

use crate::backend::sqlite::session::rows;
use layerfs_history::error::HistoryError;
use layerfs_storage::port::PersistenceError;

/// The sidecar record suffix (§11: SQLite keeps its phase outside the sealed
/// database).
pub(crate) const OP_SUFFIX: &str = ".compact-op";

/// The legacy fresh rebuild suffix, kept for legacy settlement and the
/// unrecorded-stray refusal only; new runs build a per-run `.lfs-rebuild-*.db`.
pub(crate) const COMPACT_SUFFIX: &str = ".compact";

/// The legacy visited scratch suffix, for legacy settlement and stray refusal.
pub(crate) const VISITED_SUFFIX: &str = ".compact-visited";

/// The legacy fixed SQLite artifact suffixes, without the variable `-mj*`
/// journals: the legacy staged file and visited names plus `.compact-op.tmp`.
/// They are recognized only to settle a recorded legacy leftover and to refuse
/// an unrecorded stray `Exists`; new runs never write them.
pub(crate) const ARTIFACT_SUFFIXES: [&str; 7] = [
    COMPACT_SUFFIX,
    ".compact-journal",
    ".compact-wal",
    ".compact-shm",
    VISITED_SUFFIX,
    ".compact-visited-journal",
    ".compact-op.tmp",
];

/// The mark tuple a compaction records before its first checkpoint (§8 Phase M
/// on PostgreSQL; the same first-statement tuple in the SQLite sidecar here).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MarkTuple {
    pub(crate) catalog_id: Vec<u8>,
    pub(crate) generation: i64,
    pub(crate) next_history_serial: i64,
    pub(crate) next_pack_id: i64,
    pub(crate) next_ordinal: i64,
    pub(crate) logical: i64,
    pub(crate) canonical: i64,
    pub(crate) stored: i64,
    pub(crate) metadata: i64,
    pub(crate) stamp: i64,
    pub(crate) history_rows: i64,
}

/// §7 step 3's capacity classification: `ENOSPC`, `EDQUOT` and `EFBIG` are
/// a `Capacity` refusal; every other I/O failure stays `Integrity`.
pub fn io_error(error: std::io::Error) -> HistoryError {
    match error.raw_os_error() {
        Some(28) | Some(122) | Some(27) | Some(69) => HistoryError::Capacity("disk space"),
        _ => HistoryError::Integrity("Store compaction I/O"),
    }
}

/// A rusqlite failure as the compaction answers it. A statement the build's
/// stop watcher interrupted is the stop's own refusal, `Stopped`; every other
/// failure keeps the class the session gives it, stop or no stop (D4).
pub fn db_error(error: rusqlite::Error) -> HistoryError {
    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::OperationInterrupted) {
        return HistoryError::Stopped;
    }
    rows::error(error).into()
}

pub(crate) fn seal_error(error: PersistenceError) -> HistoryError {
    match error {
        PersistenceError::Busy => HistoryError::Busy,
        PersistenceError::Refused { status } if status == "Capacity" => {
            HistoryError::Capacity("Store compaction")
        }
        PersistenceError::Refused { status } if status == "Store sidecar remains after seal" => {
            HistoryError::Conflict("Store sidecar remains after seal")
        }
        PersistenceError::Refused { .. } | PersistenceError::Malformed => {
            HistoryError::Integrity("Store seal")
        }
        PersistenceError::Uncertain => HistoryError::UnknownOutcome,
        PersistenceError::Missing | PersistenceError::BackendUnavailable => {
            HistoryError::Unsupported("SQLite Store compaction")
        }
    }
}
