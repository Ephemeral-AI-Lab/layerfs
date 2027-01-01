//! Object location reads: locate, the locators a transaction holds, and the
//! walk in identity order. The shared modules check every bound around them.
use super::super::session::transaction::Transaction;
use crate::backend::error::BackendError;
use crate::backend::seam::{pack_info, Record};
use layerfs_content::{ObjectId, ObjectRole};
use layerfs_storage::{
    location::{LocatedObject, ObjectLocation},
    port::PersistenceError,
};
use std::collections::{BTreeSet, HashMap};

/// The locate statement, `{schema}` substituted; `$1` ids. The bench's
/// `b8_locate.sql` is this text (checked by the `postgresql_history_scaling`
/// test).
pub(crate) const LOCATE: &str = include_str!("../../../../sql/postgresql/metadata/locate.sql");

/// Every stored location among `ids`, in one statement that names the
/// schema, so it also runs outside a transaction.
pub(crate) fn locate(
    tx: &Transaction<'_>,
    ids: &[ObjectId],
    out: &mut Vec<LocatedObject>,
) -> Result<(), PersistenceError> {
    for row in locate_rows(tx, ids, LOCATE)? {
        out.push(location(&super::super::session::rows::record(&row)?)?);
    }
    Ok(())
}

/// The text of [`places`]: locators alone, no join to `pack`.
pub(crate) fn places_sql(schema: &str) -> String {
    format!(
        "SELECT CASE WHEN octet_length(o.object_id)=32 THEN o.object_id END,                o.role::bigint,o.canonical_length::bigint,o.pack_id,                o.group_number::bigint,o.record_number::bigint          FROM unnest((SELECT $1::bytea[])) k(i)          CROSS JOIN LATERAL (SELECT object_id,role,canonical_length,pack_id,group_number,record_number                              FROM {schema}.object_location x                              WHERE x.object_id=k.i AND (x.pack_id>0 OR to_tsvector('') IS NULL)                              OFFSET 0) o"
    )
}

/// Locators alone, for a scan window: no join to `pack`.
pub(crate) fn places(
    tx: &Transaction<'_>,
    ids: &[ObjectId],
    out: &mut Vec<ObjectLocation>,
) -> Result<(), PersistenceError> {
    if ids.is_empty() {
        return Ok(());
    }
    let ids: Vec<Vec<u8>> = ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|id| id.as_bytes().to_vec())
        .collect();
    let sql = places_sql(tx.schema);
    for row in tx.typed(&sql, &[&ids], ids.len() as u64 * 40)? {
        let r = super::super::session::rows::record(&row)?;
        let number =
            |index| usize::try_from(r.get::<i64>(index)?).map_err(|_| BackendError::Integrity);
        out.push(ObjectLocation {
            object_id: ObjectId::from_bytes(&r.get::<Vec<u8>>(0)?)
                .map_err(|_| BackendError::Integrity)?,
            role: ObjectRole::from_code(
                u8::try_from(r.get::<i64>(1)?).map_err(|_| BackendError::Integrity)?,
            )
            .map_err(|_| BackendError::Integrity)?,
            canonical_length: number(2)?,
            pack_id: r.get(3)?,
            group_number: number(4)?,
            record_number: number(5)?,
            base: None,
        });
    }
    Ok(())
}

/// [`LOCATE`] for a verification, which only needs the first locator and
/// whether another exists. A missing pack cannot hide a locator. The
/// independent inventory cursor still visits all rows.
pub(crate) fn diagnostic_sql() -> String {
    LOCATE
        .replace("OFFSET 0) o", "LIMIT 2) o")
        .replace("o CROSS JOIN LATERAL", "o LEFT JOIN LATERAL")
        + " ON true"
}

pub(crate) fn diagnostic_rows(
    tx: &Transaction<'_>,
    ids: &[ObjectId],
) -> crate::diagnostic::reader::LocationRows {
    locate_rows(tx, ids, &diagnostic_sql())?
        .into_iter()
        .map(|row| {
            let row = super::super::session::rows::record(&row)?;
            let id = ObjectId::from_bytes(&row.get::<Vec<u8>>(0)?)
                .map_err(|_| PersistenceError::Malformed)?;
            Ok((id, location(&row).map_err(Into::into)))
        })
        .collect()
}

fn locate_rows(
    tx: &Transaction<'_>,
    ids: &[ObjectId],
    sql: &str,
) -> Result<Vec<postgres::Row>, PersistenceError> {
    let ids: Vec<Vec<u8>> = ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|id| id.as_bytes().to_vec())
        .collect();
    // Each id finds its row through the unique `object_location_object_id`
    // key (#1417), and that row its pack through the `pack` key; `OFFSET 0`
    // keeps each a probe per id rather than a scan of the whole table.
    let sql = sql.replace("{schema}", tx.schema);
    tx.typed(&sql, &[&ids], ids.len() as u64 * 40)
        .map_err(Into::into)
}

fn location(r: &Record) -> Result<LocatedObject, BackendError> {
    let object_id =
        ObjectId::from_bytes(&r.get::<Vec<u8>>(0)?).map_err(|_| BackendError::Integrity)?;
    let pack = pack_info(r.get(5)?, r.get(6)?, &r.get::<Vec<u8>>(7)?, r.get(8)?)?;
    let role =
        ObjectRole::from_code(u8::try_from(r.get::<i64>(1)?).map_err(|_| BackendError::Integrity)?)
            .map_err(|_| BackendError::Integrity)?;
    let number = |index| usize::try_from(r.get::<i64>(index)?).map_err(|_| BackendError::Integrity);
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

/// Locators one transaction keeps between [`expect_locations`] and the
/// lookups it announced, in two generations: when the young one holds half
/// of this, the old one is dropped. About 120 bytes each.
const HELD_LOCATIONS: usize = 16_384;
/// Identities one [`expect_locations`] statement carries.
const LOCATE_IDS: usize = 4096;

/// The locators a transaction was told to expect lookups of.
///
/// A published locator never changes inside one snapshot, so a held one is
/// the row a lookup would return. A walk that rebuilds the records of a pack
/// asks for the locator of each one's delta base, one identity at a time;
/// announced together they cost one round trip and not one each.
#[derive(Default)]
pub(crate) struct HeldLocations {
    young: HashMap<ObjectId, ObjectLocation>,
    old: HashMap<ObjectId, ObjectLocation>,
}

impl HeldLocations {
    fn get(&self, id: &ObjectId) -> Option<ObjectLocation> {
        self.young.get(id).or_else(|| self.old.get(id)).copied()
    }

    fn keep(&mut self, location: ObjectLocation) {
        if self.young.len() >= HELD_LOCATIONS / 2 {
            self.old = std::mem::take(&mut self.young);
        }
        // The first row found for an identity answers for it, as it does
        // for a lookup on its own.
        self.young.entry(location.object_id).or_insert(location);
    }
}

/// Finds the locators of `ids` this transaction does not hold, a bounded
/// piece per statement, and keeps them for [`held_location`]. Inside a
/// transaction only: an autocommit statement is fenced on its own.
pub(crate) fn expect_locations(
    tx: &Transaction<'_>,
    ids: &[ObjectId],
) -> Result<(), PersistenceError> {
    if !tx.unfenced() {
        return Ok(());
    }
    let missing: Vec<ObjectId> = {
        let held = tx.located.borrow();
        ids.iter()
            .copied()
            .filter(|id| held.get(id).is_none())
            .collect()
    };
    for ids in missing.chunks(LOCATE_IDS) {
        let mut found = Vec::with_capacity(ids.len());
        locate(tx, ids, &mut found)?;
        let mut held = tx.located.borrow_mut();
        for located in found {
            held.keep(located.location);
        }
    }
    Ok(())
}

/// The locator of `id` when this transaction holds it.
pub(crate) fn held_location(tx: &Transaction<'_>, id: &ObjectId) -> Option<ObjectLocation> {
    tx.located.borrow().get(id)
}

/// Up to `limit` locators that follow `after` in the order of the unique
/// `object_location_object_id` key, the identity's bytes: one index range
/// read from `after`. The statement names the schema.
pub(crate) fn locations_after(
    tx: &Transaction<'_>,
    after: Option<&ObjectId>,
    limit: usize,
    out: &mut Vec<ObjectLocation>,
) -> Result<(), PersistenceError> {
    let sql = format!(
        "SELECT object_id,pack_id,group_number::bigint,record_number::bigint,role::bigint,canonical_length::bigint \
         FROM {s}.object_location WHERE object_id>$1 ORDER BY object_id LIMIT $2",
        s = tx.schema
    );
    let key: &[u8] = after.map_or(&[], |id| id.as_bytes().as_slice());
    let count = i64::try_from(limit).map_err(|_| BackendError::Integrity)?;
    for row in tx.typed(&sql, &[&key, &count], 48)? {
        let r = super::super::session::rows::record(&row)?;
        let number =
            |index| usize::try_from(r.get::<i64>(index)?).map_err(|_| BackendError::Integrity);
        out.push(ObjectLocation {
            object_id: ObjectId::from_bytes(&r.get::<Vec<u8>>(0)?)
                .map_err(|_| BackendError::Integrity)?,
            pack_id: r.get(1)?,
            group_number: number(2)?,
            record_number: number(3)?,
            role: ObjectRole::from_code(
                u8::try_from(r.get::<i64>(4)?).map_err(|_| BackendError::Integrity)?,
            )
            .map_err(|_| BackendError::Integrity)?,
            canonical_length: number(5)?,
            base: None,
        });
    }
    Ok(())
}
