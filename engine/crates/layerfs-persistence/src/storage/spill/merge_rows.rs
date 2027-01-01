//! Unlinked SQLite container for a PostgreSQL Save's evicted packs only.
//! The historic file prefix is kept so startup removes abandoned files.
use layerfs_storage::port::PersistenceError;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::path::Path;
use std::sync::Arc;

/// The start of a spill file's name, while it has one.
pub(crate) const NAME: &str = ".layerfs-merge-";
/// Page cache of one spill file: 2 MiB.
const CACHE_KIB: i64 = 2048;
/// Page size of a spill file: 4 KiB.
const PAGE_BYTES: i64 = 4096;

pub(crate) const TABLE: &str = "CREATE TABLE record(kind INTEGER NOT NULL, key BLOB NOT NULL,
    value BLOB NOT NULL); CREATE UNIQUE INDEX record_key ON record(kind, key)";
const GET: &str = "SELECT value FROM record WHERE kind=?1 AND key=?2";
const PUT: &str = "INSERT INTO record(kind, key, value) VALUES(?1, ?2, ?3)
    ON CONFLICT(kind, key) DO UPDATE SET value=excluded.value";
/// The one connection owns the anonymous pack file.
pub(crate) struct Spill {
    connection: Connection,
    directory: Arc<Path>,
    what: &'static str,
}

/// Removes the names of spill files a killed process left in `directory`.
pub(crate) fn sweep(directory: &Path) {
    crate::storage::spill::sort::sweep(directory, NAME);
}

impl Spill {
    pub(crate) fn open_as(
        directory: &Arc<Path>,
        what: &'static str,
    ) -> Result<Self, PersistenceError> {
        let path = directory.join(crate::storage::spill::sort::fresh_name(NAME));
        create(&path).map_err(|error| io(what, directory, error))?;
        let opened = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|error| sql(what, directory, error))
        .map(|connection| Self {
            connection,
            directory: directory.clone(),
            what,
        })
        .and_then(|spill| spill.configure().map(|()| spill));
        // The name goes whatever the open answered: the file lives by its
        // connection only, and a failed open leaves nothing behind.
        let removed = match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                Err(io(what, directory, error))
            }
            _ => Ok(()),
        };
        let spill = opened?;
        removed?;
        spill
            .connection
            .execute_batch(TABLE)
            .map_err(|error| sql(what, directory, error))?;
        Ok(spill)
    }

    /// What this file is, as its refusals name it.
    pub(crate) fn what(&self) -> &'static str {
        self.what
    }

    /// Sets every setting before the first write, then reads each back.
    fn configure(&self) -> Result<(), PersistenceError> {
        let c = &self.connection;
        let run = |statement: &str| c.execute_batch(statement);
        run(&format!("PRAGMA page_size={PAGE_BYTES}"))
            .and_then(|()| run("PRAGMA locking_mode=EXCLUSIVE"))
            .and_then(|()| run("PRAGMA journal_mode=MEMORY"))
            .and_then(|()| run("PRAGMA synchronous=OFF"))
            .and_then(|()| run("PRAGMA temp_store=MEMORY"))
            .and_then(|()| run(&format!("PRAGMA cache_size=-{CACHE_KIB}")))
            .and_then(|()| run("PRAGMA mmap_size=0"))
            .map_err(|error| self.sql(error))?;
        let text = |pragma: &str| c.query_row(pragma, [], |row| row.get::<_, String>(0));
        let number = |pragma: &str| c.query_row(pragma, [], |row| row.get::<_, i64>(0));
        let read = (|| {
            Ok::<_, rusqlite::Error>((
                number("PRAGMA page_size")?,
                text("PRAGMA locking_mode")?,
                text("PRAGMA journal_mode")?,
                number("PRAGMA synchronous")?,
                number("PRAGMA temp_store")?,
                number("PRAGMA cache_size")?,
                number("PRAGMA mmap_size")?,
            ))
        })()
        .map_err(|error| self.sql(error))?;
        let wanted = (
            PAGE_BYTES,
            "exclusive".to_owned(),
            "memory".to_owned(),
            0,
            2,
            -CACHE_KIB,
            0,
        );
        if read != wanted {
            return Err(refused(
                self.what,
                &self.directory,
                "Failed",
                format!("settings read back as {read:?}"),
            ));
        }
        Ok(())
    }

    pub(crate) fn get_raw(
        &mut self,
        kind: u32,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, PersistenceError> {
        self.connection
            .prepare_cached(GET)
            .and_then(|mut statement| {
                statement
                    .query_row(params![i64::from(kind), key], |row| {
                        row.get::<_, Vec<u8>>(0)
                    })
                    .optional()
            })
            .map_err(|error| sql(self.what, &self.directory, error))
    }

    /// Writes `value` as `(kind, key)`: one point write by the index, in a
    /// statement's own local transaction (nothing outlives the file, so no
    /// write is waited for, `synchronous=OFF`).
    pub(crate) fn put_raw(
        &mut self,
        kind: u32,
        key: &[u8],
        value: &[u8],
    ) -> Result<(), PersistenceError> {
        self.connection
            .prepare_cached(PUT)
            .and_then(|mut statement| statement.execute(params![i64::from(kind), key, value]))
            .map(drop)
            .map_err(|error| sql(self.what, &self.directory, error))
    }

    fn sql(&self, error: rusqlite::Error) -> PersistenceError {
        sql(self.what, &self.directory, error)
    }
}

/// Creates the file under its fresh name: only by this user, never through a
/// link, refused if the name exists.
fn create(path: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path).map(drop)
}

/// A refusal naming the spill and its directory: `class: the <what> in
/// <dir>: <cause>` (`pack spill`), where class is `Capacity` for a full disk (and for a file
/// create refused by a quota or size limit), and `Unsupported`,
/// `Unavailable` or `Failed` otherwise. A write past a quota or a file size
/// limit reaches SQLite as an I/O error (`EDQUOT`, `EFBIG`), so it is
/// `Failed`.
pub(crate) fn refused(
    what: &str,
    directory: &Path,
    class: &str,
    cause: impl std::fmt::Display,
) -> PersistenceError {
    PersistenceError::Refused {
        status: format!("{class}: the {what} in {}: {cause}", directory.display()),
    }
}

fn io(what: &str, directory: &Path, error: std::io::Error) -> PersistenceError {
    use std::io::ErrorKind as Kind;
    let class = match error.kind() {
        Kind::StorageFull | Kind::QuotaExceeded | Kind::FileTooLarge => "Capacity",
        _ => "Unavailable",
    };
    refused(what, directory, class, error)
}

fn sql(what: &str, directory: &Path, error: rusqlite::Error) -> PersistenceError {
    let cause = error.to_string();
    let class = match crate::backend::sqlite::session::rows::error(error) {
        crate::backend::error::BackendError::Capacity => "Capacity",
        _ => "Failed",
    };
    refused(what, directory, class, cause)
}
