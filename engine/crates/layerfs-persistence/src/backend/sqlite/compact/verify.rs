//! §7 step 5: immutable verification of the staged file against the live tuple.

use super::build::Built;
use super::build::{cache_kib, CACHE_KIB};
use super::lengths::PackLengths;
use super::op::stop_at;
use super::repack::rewritten_row;
use super::repack::REWRITTEN;
use super::source::{file_heads_digest, immutable_uri, TUPLE_SQL};
use super::staged::PackScan;
use super::staged::StagedLocators;
use super::types::db_error;
use super::types::MarkTuple;
use super::window::staged_windows;
use super::window::ReadAhead;
use crate::backend::error::BackendError;
use crate::backend::sqlite::schema;
use crate::backend::sqlite::session::connection::Session;
use crate::backend::sqlite::session::connection::SqlWork;
use crate::gc::compact::CompactFailpoint;
use crate::gc::compact::CompactRequest;
use crate::MarkResult;
use layerfs_history::error::HistoryError;
use layerfs_history::error::HistoryResult;
use rusqlite::params;
use rusqlite::Connection;
use rusqlite::OpenFlags;
use std::cell::RefCell;
use std::path::Path;
use std::sync::Arc;

pub(crate) fn open_immutable(path: &Path) -> HistoryResult<Connection> {
    let connection = Connection::open_with_flags(
        immutable_uri(path)?,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(db_error)?;
    connection
        .busy_timeout(std::time::Duration::ZERO)
        .map_err(db_error)?;
    Ok(connection)
}

pub(crate) fn live_tuple(session: &Arc<Session>) -> HistoryResult<MarkTuple> {
    session
        .run::<_, BackendError>(false, |tx| {
            // A legacy SQL `gc_op` row (an older build or a PostgreSQL-shaped row
            // in the file) is never carried across a rebuild: refuse `Busy`
            // under the lane before judging any leftover.
            let has_gc_op = tx.query(
                "SELECT count(*) FROM sqlite_schema WHERE type='table' AND name='gc_op'",
                vec![],
            )?;
            let has_gc_op = has_gc_op
                .first()
                .ok_or(BackendError::Integrity)?
                .get::<i64>(0)?
                != 0;
            if has_gc_op {
                let legacy = tx.query("SELECT EXISTS(SELECT 1 FROM gc_op WHERE id=1)", vec![])?;
                if legacy
                    .first()
                    .ok_or(BackendError::Integrity)?
                    .get::<i64>(0)?
                    != 0
                {
                    return Err(BackendError::Busy);
                }
            }
            let rows = tx.query(TUPLE_SQL, vec![])?;
            let row = rows.first().ok_or(BackendError::Integrity)?;
            Ok(MarkTuple {
                catalog_id: row.get(0)?,
                generation: row.get(1)?,
                next_history_serial: row.get(2)?,
                next_pack_id: row.get(3)?,
                next_ordinal: row.get(4)?,
                logical: row.get(5)?,
                canonical: row.get(6)?,
                stored: row.get(7)?,
                metadata: row.get(8)?,
                stamp: row.get(9)?,
                history_rows: row.get(10)?,
            })
        })
        .map_err(Into::into)
}

pub(crate) fn file_tuple(connection: &Connection) -> HistoryResult<MarkTuple> {
    connection
        .query_row(TUPLE_SQL, params![], |row| {
            Ok(MarkTuple {
                catalog_id: row.get(0)?,
                generation: row.get(1)?,
                next_history_serial: row.get(2)?,
                next_pack_id: row.get(3)?,
                next_ordinal: row.get(4)?,
                logical: row.get(5)?,
                canonical: row.get(6)?,
                stored: row.get(7)?,
                metadata: row.get(8)?,
                stamp: row.get(9)?,
                history_rows: row.get(10)?,
            })
        })
        .map_err(db_error)
}

/// The staged file's history row count and logical sum, and the foreign-key
/// failures of every table but `object_location`, whose one key (its pack)
/// [`scan_packs`] checks by merge. The other tables with a foreign key are
/// the history tables, `content_signature` and `pack_unit`: small, or read in
/// the order of the table they name.
const SCAN_SQL: &str = "SELECT \
(SELECT count(*) FROM sqlite_schema s, pragma_foreign_key_check(s.name) \
WHERE s.type='table' AND s.name!='object_location'),\
(SELECT count(*) FROM kept_node),\
(SELECT COALESCE(SUM(logical),0) FROM \"commit\")+\
(SELECT COALESCE(SUM(logical),0) FROM layer)";

/// `object_location`'s foreign keys: how many, and how many of them are its
/// pack. [`scan_packs`] checks exactly that one.
const LOCATOR_KEYS_SQL: &str = "SELECT count(*),\
COALESCE(SUM(\"table\"='pack' AND \"from\"='pack_id' AND \"to\"='pack_id'),0) \
FROM pragma_foreign_key_list('object_location')";

/// A window whose packs average under this many stored bytes is asked for
/// whole before its rows are read. A pack's row is one page beside its
/// payload, so the rows of dense packs lie a few pages apart over the whole
/// file: one sequential request brings them in faster than one device round
/// trip per pack. Larger packs leave too much payload between two rows.
const DENSE_PACK_BYTES: u64 = 512 * 1024;

/// What the pass by pack found: the object rows and the pack rows.
struct Staged {
    objects: u64,
    canonical: i64,
    packs: PackScan,
}

/// Reads the staged file by pack: one scan of `object_location`, then the
/// `pack` rows in pack order with their locators and the packs the build
/// wrote again ([`super::staged`]).
///
/// The `pack` rows are read one window at a time. The windows say where each
/// run of retained packs lies in the fresh file. Read in one pass without
/// them, the rows of a file the kernel no longer holds cost one device round
/// trip per pack (measured on a 4.9 GB Store of 38,666 packs with the file
/// out of memory: 2.3 s, against 0.7 s window by window). The windows only
/// place the read-ahead: the ranges read are consecutive and cover every
/// identity, so the pass is one scan of the table, and a row outside every
/// window is read too. The file is immutable to this reader, so the
/// statements see one state. The windows are cut from the stream of pack
/// lengths and each is read as soon as it is cut. Without windows (the
/// group-row layouts keep `pack` small and in one place) one range reads the
/// table.
fn scan_packs(
    connection: &Connection,
    scratch: &Path,
    built: &Built,
    lengths: &mut PackLengths,
    mark: &MarkResult,
    request: &CompactRequest,
) -> HistoryResult<Staged> {
    let retained = mark.objects().retained_packs();
    let mut locators = StagedLocators::read(connection, mark.sort_space())?;
    let (objects, canonical) = (locators.objects, locators.canonical);
    // The packs the build wrote again are listed in its scratch, which no
    // one writes any more; without one there is no such table.
    let scratch = match built.repacked.rewritten {
        0 => None,
        _ => Some(open_immutable(scratch)?),
    };
    let mut listed = match &scratch {
        Some(scratch) => Some(scratch.prepare(REWRITTEN).map_err(db_error)?),
        None => None,
    };
    let mut rows = match listed.as_mut() {
        Some(listed) => Some(listed.query(params![]).map_err(db_error)?),
        None => None,
    };
    let mut rewritten = std::iter::from_fn(|| {
        let row = rows.as_mut()?.next().map_err(db_error).transpose()?;
        Some(row.and_then(rewritten_row))
    });
    let mut pass = locators.pass(connection, &mut rewritten)?;
    if built.payload_in_pack {
        // What a window's range holds beyond its own payload (see `windows`).
        let slack = built.target_bytes.saturating_sub(built.stored);
        let mut ahead = ReadAhead::open(&built.target)?;
        staged_windows(lengths.packs()?, retained, slack, &mut |window| {
            if request.stopped() {
                return Err(HistoryError::Stopped);
            }
            if window.bytes.saturating_sub(slack) < window.packs.saturating_mul(DENSE_PACK_BYTES) {
                ahead.ask(&window);
            }
            pass.through(window.last)
        })?;
    }
    // Every identity after the last window, or the whole table without one.
    let packs = pass.finish()?;
    if packs.rewritten != built.repacked.rewritten {
        return Err(HistoryError::Integrity("staged Store repacked pack"));
    }
    Ok(Staged {
        objects,
        canonical,
        packs,
    })
}

/// What [`SCAN_SQL`] returns, in column order.
struct Scan {
    foreign_keys: i64,
    history: i64,
    logical: i64,
}

/// The staged Store and the mark a verification reads it against.
pub(crate) struct VerifyInput<'a> {
    pub(crate) visited: &'a Path,
    pub(crate) built: &'a Built,
    /// Every pack of the sealed Store and its stored length.
    pub(crate) lengths: &'a mut PackLengths,
    pub(crate) mark: &'a MarkResult,
    pub(crate) tuple: &'a MarkTuple,
    pub(crate) layout: crate::SqlitePackLayout,
    pub(crate) acquisition: crate::SqliteAcquisitionSchema,
}

/// The §7 step 6 verification through an `immutable=1` reader: schema identity,
/// foreign keys, row counts against the mark, both live-heads digests, the
/// allocator tuple and the recomputed totals. `quick_check` and the full
/// doctor stay separate commands (§7 step 6), so this pass reads no payload
/// except the packs the build wrote again, which [`super::staged::read`]
/// reads back and hashes.
pub(crate) fn verify(input: VerifyInput<'_>, request: &CompactRequest) -> HistoryResult<()> {
    let VerifyInput {
        visited,
        built,
        lengths,
        mark,
        tuple,
        layout,
        acquisition,
    } = input;
    let connection = open_immutable(&built.target)?;
    // The passes over the objects and the packs read their tables forward
    // and need no cache. The foreign keys of the history tables are still
    // SQLite's check, one lookup per key at random over those tables: through
    // the default 2 MiB cache a Store of 426 thousand Commits read 453
    // thousand pages for it. The build's cache size, which the build's
    // connection has given back, keeps as many of those pages as a
    // compaction may hold.
    connection
        .execute_batch(&format!(
            "PRAGMA cache_size=-{}",
            cache_kib(mark.sort_space(), CACHE_KIB)
        ))
        .map_err(db_error)?;
    schema::check(
        &connection,
        &RefCell::new(SqlWork::default()),
        (layout, acquisition),
    )
    .map_err(HistoryError::from)?;
    // `object_location` has one foreign key, its pack, and the pass by pack
    // is what checks it. A schema that gave it another would not be covered.
    let keys: (i64, i64) = connection
        .query_row(LOCATOR_KEYS_SQL, params![], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .map_err(db_error)?;
    if keys != (1, 1) {
        return Err(HistoryError::Integrity("staged Store locator keys"));
    }
    // The objects, the packs and the packs written again: the row counts the
    // mark fixes, the sums the totals row must equal and every locator's
    // pack, in two forward scans.
    let staged = scan_packs(&connection, visited, built, lengths, mark, request)?;
    if request.stopped() {
        return Err(HistoryError::Stopped);
    }
    let packs = staged.packs;
    let scanned = connection
        .query_row(SCAN_SQL, params![], |row| {
            Ok(Scan {
                foreign_keys: row.get(0)?,
                history: row.get(1)?,
                logical: row.get(2)?,
            })
        })
        .map_err(db_error)?;
    let counted = |value: i64| -> HistoryResult<u64> {
        u64::try_from(value).map_err(|_| HistoryError::Integrity("verification count"))
    };
    if counted(scanned.foreign_keys)? != 0 {
        return Err(HistoryError::Integrity("staged Store foreign key"));
    }
    if staged.objects != mark.objects().len() as u64 {
        return Err(HistoryError::Integrity("staged Store object count"));
    }
    if counted(packs.packs)? != mark.objects().retained_packs().len() {
        return Err(HistoryError::Integrity("staged Store pack count"));
    }
    super::values::verify(&connection, mark.objects().inode_ordinal_runs())?;
    if counted(scanned.history)? != mark.history().len() as u64 {
        return Err(HistoryError::Integrity("staged Store history count"));
    }
    stop_at(request, CompactFailpoint::DuringVerify)?;
    if file_heads_digest(&connection)? != mark.live_heads_digest() {
        return Err(HistoryError::Conflict(
            "staged Store live heads differ from the mark",
        ));
    }
    let checked = file_tuple(&connection)?;
    if checked.catalog_id != tuple.catalog_id
        || checked.generation != tuple.generation + 1
        || checked.next_history_serial != tuple.next_history_serial
        || checked.next_pack_id != tuple.next_pack_id
        || checked.next_ordinal != tuple.next_ordinal
        || checked.stamp > tuple.stamp
    {
        return Err(HistoryError::Integrity("staged Store allocator tuple"));
    }
    // The totals row the tuple read, against the sums the scan recomputed.
    if checked.logical != scanned.logical
        || checked.canonical != staged.canonical
        || checked.stored != packs.stored
        || checked.metadata != packs.metadata
    {
        return Err(HistoryError::Integrity("staged Store totals"));
    }
    let built_logical = u64::try_from(checked.logical).unwrap_or(u64::MAX);
    let built_canonical = u64::try_from(checked.canonical).unwrap_or(u64::MAX);
    let built_stored = u64::try_from(checked.stored).unwrap_or(u64::MAX);
    let built_metadata = u64::try_from(checked.metadata).unwrap_or(u64::MAX);
    if built_logical != built.logical
        || built_canonical != built.canonical
        || built_stored != built.stored
        || built_metadata != built.metadata
    {
        return Err(HistoryError::Integrity("staged Store build totals"));
    }
    connection.close().map_err(|(_, error)| db_error(error))?;
    Ok(())
}

/// The sealed file's tuple and live-heads digest through one `immutable=1`
/// reader (§7 step 1.5).
pub(crate) fn sealed_state(path: &Path) -> HistoryResult<(MarkTuple, [u8; 32])> {
    let connection = open_immutable(path)?;
    let tuple = file_tuple(&connection)?;
    let digest = file_heads_digest(&connection)?;
    connection.close().map_err(|(_, error)| db_error(error))?;
    Ok((tuple, digest))
}
