//! Bounded locator reads and immutable pack descriptor decoding.
use crate::backend::error::BackendError;
use crate::backend::seam::Record;
use crate::backend::Transaction;
use layerfs_content::{ObjectId, ObjectRole};
use layerfs_storage::{
    location::{LocatedObject, ObjectLocation, PackInfo},
    policy,
    port::PersistenceError,
};
/// Locators with their packs' descriptors, by identity. Plain columns: a row
/// is found by its 32-byte key, and [`typed_location`] refuses a value of
/// another type or width, which the tables' own checks never let in.
const LOCATE: &str = "SELECT o.object_id,o.role,o.canonical_length,o.group_number,o.record_number,p.pack_id,p.domain,p.digest,p.length FROM object_location o JOIN pack p ON p.pack_id=o.pack_id WHERE o.object_id IN";
/// How many identities a locate statement names for `count` of them: a power
/// of two or one of three equal steps up to the next, at least `count` and at
/// most `limit`. A connection keeps its prepared statements by their text, so
/// a demand finds its statement whatever number of identities it lacks, and a
/// connection keeps four texts per doubling, 44 up to
/// [`policy::READ_OBJECT_LIMIT`], instead of one per number.
pub fn locate_width(count: usize, limit: usize) -> usize {
    let step = (count.next_power_of_two() / 8).max(1);
    count.next_multiple_of(step).min(limit)
}

pub(crate) fn info(r: &Record, start: usize) -> Result<PackInfo, BackendError> {
    crate::backend::seam::pack_info(
        r.get(start)?,
        r.get(start + 1)?,
        &r.get::<Vec<u8>>(start + 2)?,
        r.get(start + 3)?,
    )
}
pub(crate) fn typed_info(r: &rusqlite::Row<'_>, start: usize) -> Result<PackInfo, BackendError> {
    crate::backend::seam::pack_info(
        r.get(start)
            .map_err(crate::backend::sqlite::session::rows::error)?,
        r.get(start + 1)
            .map_err(crate::backend::sqlite::session::rows::error)?,
        crate::backend::sqlite::session::rows::blob(r, start + 2)?,
        r.get(start + 3)
            .map_err(crate::backend::sqlite::session::rows::error)?,
    )
}
pub(crate) fn read(
    tx: &Transaction<'_>,
    ids: &[ObjectId],
    out: &mut Vec<LocatedObject>,
) -> Result<(), PersistenceError> {
    locate_rows(tx, ids, out, typed_location)
}

/// Locators alone, for a scan window: no join, so no pack row is read.
pub(crate) fn places(
    tx: &Transaction<'_>,
    ids: &[ObjectId],
    out: &mut Vec<ObjectLocation>,
) -> Result<(), PersistenceError> {
    const PLACES: &str = "SELECT object_id,pack_id,group_number,record_number,role,canonical_length FROM object_location WHERE object_id IN";
    let limit = tx.input_limit(1, 256, 2)?;
    for page in ids.chunks(limit) {
        let width = locate_width(page.len(), limit);
        let named = page.iter().chain(std::iter::repeat(&page[page.len() - 1]));
        let keys: Vec<&[u8]> = named.take(width).map(|id| &id.as_bytes()[..]).collect();
        let values: Vec<&dyn rusqlite::ToSql> = keys.iter().map(|key| key as _).collect();
        let sql = format!("{PLACES}({}?)", "?,".repeat(width - 1));
        let bytes = keys.iter().map(|key| key.len() as u64).sum();
        let found = tx
            .prepare(&sql)?
            .mapped_bulk(&values, bytes, page.len(), locator)?;
        out.extend(found);
    }
    Ok(())
}

pub(crate) fn diagnostic_rows(
    tx: &Transaction<'_>,
    ids: &[ObjectId],
) -> crate::diagnostic::reader::LocationRows {
    let mut found = Vec::new();
    locate_rows(tx, ids, &mut found, |row| {
        let id = ObjectId::from_bytes(crate::backend::sqlite::session::rows::blob(row, 0)?)
            .map_err(|_| BackendError::Integrity)?;
        Ok((id, typed_location(row).map_err(PersistenceError::from)))
    })?;
    Ok(found)
}

fn locate_rows<T>(
    tx: &Transaction<'_>,
    ids: &[ObjectId],
    out: &mut Vec<T>,
    mut decode: impl FnMut(&rusqlite::Row<'_>) -> Result<T, BackendError>,
) -> Result<(), PersistenceError> {
    if ids.len() > policy::READ_OBJECT_LIMIT {
        return Err(PersistenceError::Malformed);
    }
    let mut ids = ids.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let limit = tx.input_limit(1, 256, 2)?;
    for page in ids.chunks(limit) {
        // The last identity fills the statement up: an identity named again
        // finds the row it found before, once.
        let width = locate_width(page.len(), limit);
        let named = page.iter().chain(std::iter::repeat(&page[page.len() - 1]));
        let keys: Vec<&[u8]> = named.take(width).map(|id| &id.as_bytes()[..]).collect();
        let values: Vec<&dyn rusqlite::ToSql> = keys.iter().map(|key| key as _).collect();
        let sql = format!("{LOCATE}({}?)", "?,".repeat(width - 1));
        let bytes = keys.iter().map(|key| key.len() as u64).sum();
        let found = tx
            .prepare(&sql)?
            .mapped_bulk(&values, bytes, page.len(), &mut decode)?;
        out.extend(found);
    }
    Ok(())
}

/// The locators that follow `after` in identity order, one bounded piece.
/// An identity is the table's key, so the piece is one seek and a walk along
/// the key, and an empty key precedes every identity.
const AFTER: &str = "SELECT object_id,pack_id,group_number,record_number,role,canonical_length FROM object_location WHERE object_id>?1 ORDER BY object_id LIMIT ?2";
/// One locator by identity, without its pack's descriptor.
const LOCATOR: &str = "SELECT object_id,pack_id,group_number,record_number,role,canonical_length FROM object_location WHERE object_id=?1";

fn locator(r: &rusqlite::Row<'_>) -> Result<ObjectLocation, BackendError> {
    use crate::backend::sqlite::session::rows::{blob, error};
    let number = |index| {
        usize::try_from(r.get::<_, i64>(index).map_err(error)?).map_err(|_| BackendError::Integrity)
    };
    Ok(ObjectLocation {
        object_id: ObjectId::from_bytes(blob(r, 0)?).map_err(|_| BackendError::Integrity)?,
        pack_id: r.get(1).map_err(error)?,
        group_number: number(2)?,
        record_number: number(3)?,
        role: ObjectRole::from_code(
            u8::try_from(r.get::<_, i64>(4).map_err(error)?)
                .map_err(|_| BackendError::Integrity)?,
        )
        .map_err(|_| BackendError::Integrity)?,
        canonical_length: number(5)?,
        base: None,
    })
}

pub(crate) fn after(
    tx: &Transaction<'_>,
    after: Option<&ObjectId>,
    limit: usize,
    out: &mut Vec<ObjectLocation>,
) -> Result<(), PersistenceError> {
    let key: &[u8] = after.map_or(&[], |id| id.as_bytes().as_slice());
    let count = i64::try_from(limit).map_err(|_| BackendError::Integrity)?;
    let found = tx
        .prepare(AFTER)?
        .mapped_bulk(&[&key, &count], 40, limit, locator)?;
    out.extend(found);
    Ok(())
}

pub(crate) fn one(
    tx: &Transaction<'_>,
    id: &ObjectId,
) -> Result<Option<ObjectLocation>, PersistenceError> {
    let key = id.as_bytes().as_slice();
    Ok(tx.mapped(LOCATOR, &[&key], 32, 1, locator)?.pop())
}

/// One locator by identity with the count of locators between `?1` and it:
/// a seek to the row and a walk along the key from `?1`, which reads no row.
const RANKED: &str = "SELECT object_id,pack_id,group_number,record_number,role,canonical_length,(SELECT count(*) FROM object_location WHERE object_id>?1 AND object_id<?2) FROM object_location WHERE object_id=?2";

pub(crate) fn ranked(
    tx: &Transaction<'_>,
    after: Option<&ObjectId>,
    id: &ObjectId,
) -> Result<crate::backend::Ranked, PersistenceError> {
    use crate::backend::sqlite::session::rows::error;
    let from: &[u8] = after.map_or(&[], |id| id.as_bytes().as_slice());
    let key = id.as_bytes().as_slice();
    let found = tx
        .prepare(RANKED)?
        .mapped_bulk(&[&from, &key], 72, 1, |r| {
            let before: i64 = r.get(6).map_err(error)?;
            Ok((
                u64::try_from(before).map_err(|_| BackendError::Integrity)?,
                locator(r)?,
            ))
        })?
        .pop();
    Ok(match found {
        Some((before, location)) => crate::backend::Ranked::Found(before, location),
        None => crate::backend::Ranked::Absent,
    })
}

fn typed_location(r: &rusqlite::Row<'_>) -> Result<LocatedObject, BackendError> {
    let object_id = ObjectId::from_bytes(crate::backend::sqlite::session::rows::blob(r, 0)?)
        .map_err(|_| BackendError::Integrity)?;
    let pack = typed_info(r, 5)?;
    let role = ObjectRole::from_code(
        u8::try_from(
            r.get::<_, i64>(1)
                .map_err(crate::backend::sqlite::session::rows::error)?,
        )
        .map_err(|_| BackendError::Integrity)?,
    )
    .map_err(|_| BackendError::Integrity)?;
    let number = |index| {
        usize::try_from(
            r.get::<_, i64>(index)
                .map_err(crate::backend::sqlite::session::rows::error)?,
        )
        .map_err(|_| BackendError::Integrity)
    };
    Ok(LocatedObject {
        location: ObjectLocation {
            object_id,
            role,
            canonical_length: number(2)?,
            pack_id: pack.pack_id,
            group_number: number(3)?,
            record_number: number(4)?,
            base: None,
        },
        pack,
    })
}
