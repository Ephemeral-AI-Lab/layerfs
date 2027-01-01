//! Raw engine evidence when schema/authority validation could not open handles.
use crate::backend::{
    error::BackendError,
    sqlite::{
        lane::lifetime::Lifetime,
        session::{close::close_under_lane, connection::open_diagnostic_read_only, rows},
    },
};
use crate::diagnostic::{emit, Observation, Options, Outcome};
use layerfs_storage::port::PersistenceError;
use rusqlite::{Error, ErrorCode};
use std::path::Path;

/// Whether a closed copy has the expected catalog and binding. Only the
/// stable identity row is needed for placement, including on schemas 1 to 4
/// that a normal Session cannot open. This does not authorize a data open.
pub fn sqlite_copy_identity(path: &Path, binding: &[u8]) -> Result<bool, PersistenceError> {
    let guard = Lifetime::existing_store_shared(path).map_err(PersistenceError::from)?;
    sqlite_copy_identity_under(path, binding, &guard)
}

/// [`sqlite_copy_identity`] borrowing an already held Store X guard.
pub fn sqlite_copy_identity_under(
    path: &Path,
    binding: &[u8],
    _guard: &Lifetime,
) -> Result<bool, PersistenceError> {
    use crate::backend::sqlite::upgrade::format::{classify, Header};

    let catalog =
        layerfs_history::CatalogId::derive(binding).map_err(|_| BackendError::Integrity)?;
    let (db, writer, _) = open_diagnostic_read_only(path, &mut rows::error)?;
    let check = || -> Result<bool, BackendError> {
        db.execute_batch("PRAGMA trusted_schema=OFF; BEGIN")
            .map_err(rows::error)?;
        let header = |sql| db.query_row(sql, [], |row| row.get(0)).map_err(rows::error);
        let version = header("PRAGMA user_version")?;
        match classify(header("PRAGMA application_id")?, version) {
            Header::Schema(1..=crate::upgrade::SQLITE_LATEST) => {}
            Header::Foreign => return Err(BackendError::Integrity),
            _ => return Err(BackendError::UnsupportedSchemaVersion(version)),
        }
        // Compare inside SQLite, without copying untrusted lengths. A
        // missing, duplicate, malformed or synthetic row proves nothing.
        let mut statement = db
            .prepare(
                "SELECT CASE WHEN typeof(catalog_id)='blob' AND length(catalog_id)=32
                    AND typeof(binding_key)='blob' AND length(binding_key) BETWEEN 1 AND 128
                    THEN catalog_id=?1 AND binding_key=?2 END
                 FROM main.history_meta WHERE id=1 AND EXISTS
                    (SELECT 1 FROM main.sqlite_schema WHERE name='history_meta'
                     AND type='table' AND rootpage>0) LIMIT 2",
            )
            .map_err(rows::error)?;
        let mut found = statement
            .query([catalog.as_slice(), binding])
            .map_err(rows::error)?;
        let matches = found
            .next()
            .map_err(rows::error)?
            .ok_or(BackendError::Integrity)?
            .get(0)
            .map_err(rows::error)?;
        if found.next().map_err(rows::error)?.is_some() {
            return Err(BackendError::Integrity);
        }
        Ok(matches)
    };
    let result = check();
    // Keep any acquired lane through SQLite's last close, even on error.
    drop(db);
    if let Some(writer) = writer {
        writer.release().map_err(|_| BackendError::Unknown)?;
    }
    Ok(result?)
}

/// Audits SQLite structure without assuming a supported LayerFS schema.
/// Used after a diagnostic handle open fails: only engine-confirmed structural
/// evidence is a failure; permission, contention and unsupported schemas are
/// not evidence of database corruption. No authority/content checks are claimed.
pub fn sqlite_structure(
    path: &Path,
    options: Options,
    observer: &mut dyn FnMut(Observation),
) -> Result<(), PersistenceError> {
    options.check()?;
    let _guard = Lifetime::existing_store_shared(path).map_err(PersistenceError::from)?;
    // The Store open rule: with no `-shm` (no connection holds the Store),
    // the lane is tried once and held through the first read. A held lane
    // leaves coverage incomplete. A first read on an unheld Store makes the
    // sidecars, and the close under the lane below removes them again.
    let (connection, writer, closes) =
        open_diagnostic_read_only(path, &mut |error| evidence(error, observer))?;
    if let Some(writer) = writer {
        writer.release().map_err(|_| BackendError::Unknown)?;
    }
    let check = || {
        options.check()?;
        connection.execute_batch("PRAGMA query_only=ON; PRAGMA cache_size=-2048; PRAGMA mmap_size=0; PRAGMA temp_store=FILE; BEGIN;")
            .map_err(|error| classify(error, observer))?;
        let sql = if options.quick {
            "PRAGMA quick_check(100)"
        } else {
            "PRAGMA integrity_check(100)"
        };
        let mut statement = connection.prepare(sql).map_err(|e| classify(e, observer))?;
        let mut result = statement.query([]).map_err(|e| classify(e, observer))?;
        let mut failures = 0;
        let mut checked = 0;
        while let Some(row) = result.next().map_err(|error| classify(error, observer))? {
            options.check()?;
            checked += 1;
            let message: String = row.get(0).map_err(|error| classify(error, observer))?;
            if message != "ok" {
                failures += 1;
                emit(observer, "store.database.structure", Outcome::Fail, format!("supplemental physical observation: {message}; original logical snapshot unverified"));
            }
        }
        options.check()?;
        if checked == 0 {
            emit(
                observer,
                "store.database.structure.coverage",
                Outcome::Unknown,
                "supplemental SQLite structural probe returned no evidence",
            );
        } else if failures == 0 {
            emit(observer,"store.database.structure",Outcome::Pass,"supplemental separate read-only SQLite structural check completed; original logical snapshot/schema/authority/data coverage remain unverified");
        } else if failures >= 100 {
            emit(
                observer,
                "store.database.structure.coverage",
                Outcome::Unknown,
                "SQLite structural findings reached limit 100; additional damage may exist",
            );
        }
        Ok::<(), PersistenceError>(())
    };
    let checked = options
        .watch_sqlite(
            "layerfs-sql-check-watch",
            connection.get_interrupt_handle(),
            BackendError::Unknown,
            check,
        )
        .map_err(PersistenceError::from)
        .and_then(|result| {
            options.check()?;
            result
        });
    if closes {
        close_under_lane(connection, path);
    }
    checked
}
fn classify(error: Error, observer: &mut dyn FnMut(Observation)) -> PersistenceError {
    evidence(error, observer).into()
}
/// The engine error, after emitting a structural failure SQLite confirmed.
fn evidence(error: Error, observer: &mut dyn FnMut(Observation)) -> BackendError {
    if let Error::SqliteFailure(code, _) = &error {
        let message=match code.code {
            ErrorCode::DatabaseCorrupt=>Some("SQLite reported SQLITE_CORRUPT while reading the original Store"),
            ErrorCode::NotADatabase=>Some("SQLite reported SQLITE_NOTADB: the selected Store file is not a readable SQLite database"),
            _=>None,
        };
        if let Some(message) = message {
            emit(observer, "store.database.structure", Outcome::Fail, format!("supplemental physical observation: {message}; original logical snapshot unverified"));
        }
    }
    rows::error(error)
}
