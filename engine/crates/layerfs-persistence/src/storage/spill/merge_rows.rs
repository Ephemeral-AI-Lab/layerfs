//! A merge's records past the resident bound: one private SQLite file of
//! this one merge, in the spill directory of the process doing the work (the
//! folder of its overlay template), never in the Store.
//!
//! The file is created under a fresh name (`create_new`, mode 0600), opened,
//! configured, then unlinked at once: it lives by its one connection, which
//! the merge owns, and goes with it however the merge or the process ends
//! (a refusal, a panic, a kill). A process killed between the create and the
//! unlink leaves the name. Only a daemon's `overlay/` outlives its process,
//! so only the daemon sweeps ([`sweep`], through `MergeScratch::sweep`), once
//! as it assembles, before any merge of it: every such name goes, as the
//! GC's sort files are swept (`storage/spill/sort.rs`, whose names have another
//! prefix). A host worker's or SDK's folder is new at every Store open and
//! goes whole with the service, or, after a kill, with the home's `tmp/`
//! sweep (`layerfs-store`'s `private_in`). Linux and macOS.
//!
//! Settings, each read back once: `locking_mode=EXCLUSIVE` (the lock is
//! taken once, not per statement), `journal_mode=MEMORY` (a failed flush
//! rolls back, there is no journal file, and an unlinked file is never
//! refused as moved), `synchronous=OFF` (nothing outlives the merge),
//! `temp_store=MEMORY` (no temporary file in `TMPDIR`; no statement needs
//! one, the plans are tested), 4 KiB pages (the default, set so a pack
//! spill's budget can count them), a 2 MiB page cache and no memory map. The
//! table is `record(kind, key, value)` with a rowid and the unique index
//! `record_key` on `(kind, key)`; every statement is a point read, a key or
//! key/value range of that index or a point write. A table keyed by `(kind, key)` without a rowid
//! keeps less than about 1,000 bytes of a row on its 4 KiB page and puts the
//! rest on a page of its own, so the names of a directory of some dozens of
//! files (one to three KiB) took three to four and a half times their bytes;
//! with a rowid a row up to 4 KiB stays on its page (about 1.0 to 1.7 times
//! the bytes of the records, measured with values of 100 bytes to 60 KiB).
use crate::storage::spill::memory_rows::MemoryRows;
use crate::storage::spill::merge_records::{RecordRows, WINDOW};
use layerfs_content::EditRecordKey;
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
const KEYS_AFTER: &str = "SELECT key FROM record WHERE kind=?1 AND key>?2 ORDER BY key LIMIT ?3";
const ENTRIES_AFTER: &str = "SELECT key, value FROM record WHERE kind=?1 AND key>?2 ORDER BY key";
const PUT: &str = "INSERT INTO record(kind, key, value) VALUES(?1, ?2, ?3)
    ON CONFLICT(kind, key) DO UPDATE SET value=excluded.value";
const DELETE: &str = "DELETE FROM record WHERE kind=?1 AND key=?2";

/// One merge's spill file: its only connection.
pub(crate) struct Spill {
    connection: Connection,
    directory: Arc<Path>,
    /// What its refusals name: `merge spill`, or `pack spill` for a Save's
    /// spilled packs (`packs.rs`).
    what: &'static str,
    /// Full-scan steps, sorts and automatic indexes of its statements since
    /// the last [`Spill::take_plan`]: each stays 0 while every statement
    /// reads the `(kind, key)` index.
    plan: [u64; 3],
}

/// Adds what `statement` did since its last note to `plan`.
fn noted(plan: &mut [u64; 3], statement: &rusqlite::Statement<'_>) {
    use rusqlite::StatementStatus as Status;
    let statuses = [Status::FullscanStep, Status::Sort, Status::AutoIndex];
    for (slot, status) in plan.iter_mut().zip(statuses) {
        *slot += statement.reset_status(status).max(0) as u64;
    }
}

/// Removes the names of spill files a killed process left in `directory`.
pub(crate) fn sweep(directory: &Path) {
    crate::storage::spill::sort::sweep(directory, NAME);
}

impl Spill {
    /// A new, empty, nameless spill file in `directory`.
    pub(crate) fn open(directory: &Arc<Path>) -> Result<Self, PersistenceError> {
        Self::open_as(directory, "merge spill")
    }

    /// [`Self::open`], for a file whose refusals name `what`.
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
            plan: [0; 3],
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

    /// The stored value of `key`, by the `(kind, key)` index.
    pub(crate) fn get(&mut self, key: &EditRecordKey) -> Result<Option<Vec<u8>>, PersistenceError> {
        self.get_raw(key.kind, &key.key)
    }

    /// The stored value of `(kind, key)` for key bytes of any length, by
    /// the same index and statement: records that are not a merge's (a
    /// Save's spilled packs, `packs.rs`).
    pub(crate) fn get_raw(
        &mut self,
        kind: u32,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, PersistenceError> {
        let plan = &mut self.plan;
        self.connection
            .prepare_cached(GET)
            .and_then(|mut statement| {
                let value = statement
                    .query_row(params![i64::from(kind), key], |row| {
                        row.get::<_, Vec<u8>>(0)
                    })
                    .optional();
                noted(plan, &statement);
                value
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
        let plan = &mut self.plan;
        self.connection
            .prepare_cached(PUT)
            .and_then(|mut statement| {
                let written = statement.execute(params![i64::from(kind), key, value]);
                noted(plan, &statement);
                written
            })
            .map(drop)
            .map_err(|error| sql(self.what, &self.directory, error))
    }

    /// At most [`WINDOW`] keys of `kind` after `bound`,
    /// in key order: one range of the `(kind, key)` index.
    pub(crate) fn keys(
        &mut self,
        kind: u32,
        bound: &[u8],
    ) -> Result<Vec<[u8; 32]>, PersistenceError> {
        let plan = &mut self.plan;
        let keys = self
            .connection
            .prepare_cached(KEYS_AFTER)
            .and_then(|mut statement| {
                let keys = statement
                    .query_map(params![i64::from(kind), bound, WINDOW as i64], |row| {
                        row.get::<_, Vec<u8>>(0)
                    })?
                    .collect::<Result<Vec<_>, _>>();
                noted(plan, &statement);
                keys
            })
            .map_err(|error| sql(self.what, &self.directory, error))?;
        keys.into_iter()
            .map(|key| <[u8; 32]>::try_from(key).map_err(|_| PersistenceError::Malformed))
            .collect()
    }

    /// Up to `window` `(key, value)` rows of `kind` with `key` strictly after
    /// `bound` (`[]` includes every 32-byte key) in key order whose keys are not
    /// held by the write-back buffer (`in_buffer`: the buffer answers every key
    /// it holds, so a buffer tombstone or replacement never lets a stale file
    /// value count against the page's budget or block its page) and whose value
    /// bytes sum to at most `byte_budget`. Returns `(rows, stopped_at, exhausted)`:
    /// `exhausted` is `true` only when SQLite ran out of rows of `kind` after
    /// `bound` (skipping buffer-held rows too), and then `stopped_at` is `None`.
    /// Whenever `exhausted` is `false`, `stopped_at` is `Some(key)` of the first
    /// uncollected unbuffered row that stopped the read — either one peeked row
    /// past the `window` row count or a row exceeding `byte_budget` (sized via
    /// `as_blob` without copying its value). Neither is returned in `rows`; the
    /// caller continues from its page's last returned key.
    pub(crate) fn entries(
        &mut self,
        kind: u32,
        bound: &[u8],
        window: usize,
        byte_budget: usize,
        in_buffer: impl Fn(&[u8]) -> bool,
    ) -> Result<(RecordRows, Option<[u8; 32]>, bool), PersistenceError> {
        let plan = &mut self.plan;
        let (pairs, stopped_at, exhausted) = self
            .connection
            .prepare_cached(ENTRIES_AFTER)
            .and_then(|mut statement| {
                let mut cursor = statement.query(params![i64::from(kind), bound])?;
                let mut out: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
                let mut stopped_at: Option<Vec<u8>> = None;
                let mut bytes = 0usize;
                let mut exhausted = false;
                // No SQL `LIMIT`: buffer-held rows are skipped below, and a
                // cursor end must mean the true end of the index range. The
                // cursor steps lazily and is dropped as soon as this loop stops.
                loop {
                    match cursor.next()? {
                        None => {
                            exhausted = true;
                            break;
                        }
                        Some(row) => {
                            let key = row.get::<_, Vec<u8>>(0)?;
                            if in_buffer(&key) {
                                continue;
                            }
                            if out.len() == window {
                                // Peek one unbuffered row past the chunk: it is
                                // neither returned nor in `buf`, so `limit_key`
                                // names an exact live row after this chunk.
                                stopped_at = Some(key);
                                break;
                            }
                            let len = row.get_ref(1)?.as_blob()?.len();
                            if bytes.saturating_add(len) > byte_budget {
                                stopped_at = Some(key);
                                break;
                            }
                            let value = row.get::<_, Vec<u8>>(1)?;
                            bytes += value.len();
                            out.push((key, value));
                        }
                    }
                }
                drop(cursor);
                noted(plan, &statement);
                Ok((out, stopped_at, exhausted))
            })
            .map_err(|error| sql(self.what, &self.directory, error))?;
        let mut rows = Vec::with_capacity(pairs.len());
        for (key, value) in pairs {
            let key = <[u8; 32]>::try_from(key).map_err(|_| PersistenceError::Malformed)?;
            rows.push((key, value));
        }
        let stopped_key = stopped_at
            .map(<[u8; 32]>::try_from)
            .transpose()
            .map_err(|_| PersistenceError::Malformed)?;
        Ok((rows, stopped_key, exhausted))
    }

    /// Writes buffered changes in one local transaction; a failure rolls
    /// it back and the merge ends (its first-failure latch).
    pub(crate) fn flush(&mut self, pending: &MemoryRows) -> Result<(), PersistenceError> {
        let written = (|| {
            let tx = self.connection.transaction()?;
            {
                let mut put = tx.prepare_cached(PUT)?;
                let mut delete = tx.prepare_cached(DELETE)?;
                for (key, value) in pending.iter_all() {
                    let kind = i64::from(key.kind);
                    match value {
                        Some(value) => put.execute(params![kind, &key.key[..], value]),
                        None => delete.execute(params![kind, &key.key[..]]),
                    }?;
                }
                noted(&mut self.plan, &put);
                noted(&mut self.plan, &delete);
            }
            tx.commit()
        })();
        written.map_err(|error| self.sql(error))
    }

    /// The full-scan steps, sorts and automatic indexes noted since the last
    /// call.
    pub(crate) fn take_plan(&mut self) -> [u64; 3] {
        std::mem::take(&mut self.plan)
    }

    /// The file's size: it never shrinks while open, so this is its peak.
    pub(crate) fn bytes(&self) -> Result<u64, PersistenceError> {
        self.connection
            .query_row(
                "SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|bytes| bytes.max(0) as u64)
            .map_err(|error| self.sql(error))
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
/// <dir>: <cause>` (`merge spill` or `pack spill`), where class is `Capacity` for a full disk (and for a file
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
