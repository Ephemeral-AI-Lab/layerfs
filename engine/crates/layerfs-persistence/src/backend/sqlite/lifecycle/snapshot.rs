//! One consistent copy of a live Store to a new file (`VACUUM INTO`, #510).
//!
//! The copy runs on its own read-only connection, so the shared session and
//! its writer stay free: writers in this and other processes continue under
//! WAL while `VACUUM INTO` reads one snapshot in one read transaction; the
//! result is the Store exactly as of that transaction. It rewrites each
//! table and index as one contiguous run of pages, which a ranged reader of
//! the pushed file fetches in few requests (#510). Every Store table is
//! WITHOUT ROWID or keys its rows by an `INTEGER PRIMARY KEY`, which a
//! vacuum keeps, and `sqlite_sequence` is copied (rowid audit on #510).
//! Page size, `auto_vacuum`, `user_version` and `application_id` carry over;
//! the output is a rollback-journal file, so the copy is then switched to
//! WAL, the mode every Store open requires. The copy runs on the calling
//! thread; a busy source is reported, never retried.
use super::super::session::connection::{Session, SqlWork};
use super::super::session::query;
use super::super::session::rows;
use crate::{backend::error::BackendError, SealedStore};
use layerfs_storage::port::PersistenceError;
use rusqlite::{Connection, OpenFlags};
use std::cell::RefCell;
use std::path::Path;
use std::time::Duration;

fn integer(c: &Connection, sql: &str, work: &RefCell<SqlWork>) -> Result<i64, PersistenceError> {
    Ok(query::run(c, sql, vec![], work)?
        .first()
        .ok_or(PersistenceError::Malformed)?
        .get::<i64>(0)?)
}

fn refused(error: impl std::fmt::Display) -> PersistenceError {
    PersistenceError::Refused {
        status: error.to_string(),
    }
}

impl Session {
    /// Copies this Store to `destination`, which must not exist, on the calling
    /// thread. The file is left closed with no sidecar, in WAL mode with the
    /// source's schema version, ready for the sealed-Store install. On failure
    /// an incomplete destination file may remain; it is the caller's to remove.
    ///
    /// A panic inside `VACUUM INTO` unwinds directly on the calling thread
    /// (there is no helper thread, so neither thread-spawn `Capacity` nor
    /// join-panic `Uncertain` applies). In `layerfs-store`'s `StoreStep::Stage`,
    /// that panic unwinds through `with_service::transition` (which publishes
    /// `"Store cache transition panicked"` to waiters and resumes unwind) and
    /// `events.run_alive` (`resume_unwind`), skipping `Unstage` and
    /// `ended::failed`; an incomplete `.backup` file is removed at the start of
    /// the next `Stage`, and the interrupted op is settled on recovery.
    pub(crate) fn snapshot(&self, destination: &Path) -> Result<SealedStore, PersistenceError> {
        // VACUUM INTO itself refuses an existing output file; this names it first
        if std::fs::symlink_metadata(destination).is_ok() {
            return Err(refused("the snapshot destination exists"));
        }
        let target = destination
            .to_str()
            .ok_or_else(|| refused("the snapshot path is not UTF-8"))?
            .to_owned();
        let work = RefCell::new(SqlWork::default());
        // The Store open rule: the lane only while no connection holds the
        // Store, through the source's first read (#776).
        let (source, writer) = self.admitted_read_only()?;
        if let Some(writer) = writer {
            writer.release().map_err(|_| BackendError::Unknown)?;
        }
        // VACUUM INTO writes its output with the source connection's
        // synchronous setting: the Store's own (NORMAL), never OFF.
        let synchronous = self.profile.persistence.synchronous();
        query::run(
            &source,
            &format!("PRAGMA synchronous={synchronous}"),
            vec![],
            &work,
        )?;
        if let Err(error) = source.execute("VACUUM INTO ?1", [&target]) {
            let message = error.to_string();
            return Err(match rows::error(error) {
                BackendError::Busy => PersistenceError::Busy,
                BackendError::Capacity => BackendError::Capacity.into(),
                _ => refused(format!("VACUUM INTO: {message}")),
            });
        }
        source.close().map_err(|(_, error)| rows::error(error))?;
        let copy = Connection::open_with_flags(
            destination,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(rows::error)?;
        copy.busy_timeout(Duration::ZERO).map_err(rows::error)?;
        query::run(
            &copy,
            &format!("PRAGMA synchronous={synchronous}"),
            vec![],
            &work,
        )?;
        let mode = query::run(&copy, "PRAGMA journal_mode=wal", vec![], &work)?
            .first()
            .ok_or(PersistenceError::Malformed)?
            .get::<String>(0)?;
        if mode != "wal" {
            return Err(PersistenceError::Malformed);
        }
        #[cfg(target_os = "macos")]
        super::file_control::disable_persistent_wal(&copy)?;
        if integer(&copy, "PRAGMA wal_checkpoint(TRUNCATE)", &work)? != 0 {
            return Err(PersistenceError::Busy);
        }
        let kept = [
            ("user_version", self.schema_version()),
            ("application_id", super::super::schema::APPLICATION_ID),
            ("page_size", self.profile.page_size),
            ("auto_vacuum", self.profile.auto_vacuum),
        ];
        for (pragma, expected) in kept {
            if integer(&copy, &format!("PRAGMA {pragma}"), &work)? != expected {
                return Err(BackendError::Integrity.into());
            }
        }
        copy.close().map_err(|(_, error)| rows::error(error))?;
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = destination.as_os_str().to_os_string();
            sidecar.push(suffix);
            match std::fs::symlink_metadata(sidecar) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Ok(_) => return Err(refused("snapshot sidecar remains after close")),
                Err(error) => return Err(refused(error)),
            }
        }
        let bytes = std::fs::metadata(destination).map_err(refused)?.len();
        Ok(SealedStore {
            path: destination.to_path_buf(),
            profile: self.profile.persistence,
            sqlite_version: self.profile.sqlite_version.clone(),
            bytes,
        })
    }
}
