//! Immutable bodies and bounded multi-row locator statements in one transaction.
use super::layout;
use crate::backend::error::BackendError;
use crate::backend::seam::Param;
use crate::backend::sqlite::session::transaction::Transaction;
use layerfs_content::ObjectId;
use layerfs_storage::{location::PackDomain, port::*};
use std::collections::BTreeSet;
/// Adds a publication's bytes and answers how many of its delta bases (`?4`,
/// their ids end to end) are not stored: a Save can find a base in memory after
/// its row was removed from outside, and nobody could read a record on it.
const TOTALS: &str = "UPDATE store_totals SET canonical=canonical+?1,stored=stored+?2,metadata=metadata+?3 WHERE id=1 \
RETURNING (WITH RECURSIVE base(at) AS (VALUES(1) UNION ALL SELECT at+32 FROM base WHERE at+32<length(?4)) \
SELECT count(*) FROM base WHERE at<length(?4) \
AND NOT EXISTS(SELECT 1 FROM object_location WHERE object_id=substr(?4,at,32)))";
pub(crate) fn run(tx: &Transaction<'_>, batch: &Publication) -> Result<Published, BackendError> {
    match tx.layout() {
        crate::SqlitePackLayout::Monolithic => write_packs(tx, &batch.packs)?,
        crate::SqlitePackLayout::GroupRows | crate::SqlitePackLayout::GroupRowsIndexed => {
            self::write(tx, &batch.packs)?
        }
    }
    let mut inserted = BTreeSet::new();
    // Both actual limits constrain one statement. SQL size is bounded conservatively.
    let limit = tx
        .input_limit(6, 192, 32)?
        .min(Transaction::STATEMENT_ROW_LIMIT);
    let mut remaining = batch.objects.as_slice();
    while !remaining.is_empty() {
        // Stable powers of two reuse prepared statements without padding rows.
        // Every subpage remains ordered inside the same atomic publication.
        let count = 1usize << remaining.len().min(limit).ilog2();
        let (page, tail) = remaining.split_at(count);
        remaining = tail;
        let sql=format!("INSERT INTO object_location(object_id,role,canonical_length,pack_id,group_number,record_number) VALUES {} ON CONFLICT(object_id) DO NOTHING RETURNING object_id",std::iter::repeat_n("(?,?,?,?,?,?)",page.len()).collect::<Vec<_>>().join(","));
        let params = page
            .iter()
            .flat_map(|o| {
                [
                    Param::Bytes(o.object_id.as_bytes().to_vec()),
                    Param::I64(i64::from(o.role.code())),
                    Param::I64(o.canonical_length as i64),
                    Param::I64(o.pack_id),
                    Param::I64(o.group_number as i64),
                    Param::I64(o.record_number as i64),
                ]
            })
            .collect();
        for r in tx.query(&sql, params)? {
            inserted.insert(
                ObjectId::from_bytes(&r.get::<Vec<u8>>(0)?).map_err(|_| BackendError::Integrity)?,
            );
        }
    }
    let canonical = batch
        .objects
        .iter()
        .filter(|row| inserted.contains(&row.object_id))
        .map(|row| row.canonical_length as u64)
        .sum::<u64>();
    let metadata = batch
        .packs
        .iter()
        .filter(|pack| pack.info().domain == PackDomain::Metadata)
        .map(|pack| pack.info().length as u64)
        .sum::<u64>();
    let stored = batch
        .packs
        .iter()
        .map(|pack| pack.info().length as u64)
        .sum::<u64>();
    // A base inserted here is stored; any other is asked for once.
    let bases: BTreeSet<ObjectId> = batch
        .objects
        .iter()
        .filter(|row| inserted.contains(&row.object_id))
        .filter_map(|row| row.base)
        .filter(|base| !inserted.contains(base))
        .collect();
    // One totals UPDATE per publication that adds bytes. Signature, inode
    // value and ordinal-only publications add none and leave the row clean.
    if canonical != 0 || stored != 0 || metadata != 0 {
        let bases = bases.iter().flat_map(|id| *id.as_bytes()).collect();
        let params = vec![
            Param::I64(canonical as i64),
            Param::I64(stored as i64),
            Param::I64(metadata as i64),
            Param::Bytes(bases),
        ];
        for row in tx.query(TOTALS, params)? {
            if row.get::<i64>(0)? != 0 {
                return Err(BackendError::LostBase);
            }
        }
    }
    crate::backend::sqlite::metadata::values::write(tx, &batch.inode_values)?;
    if let Some((first, count)) = batch.release_ordinals {
        tx.query(
            "UPDATE store_policy SET next_ordinal=?1 WHERE id=1 AND next_ordinal=?1+?2",
            vec![Param::I64(i64::from(first)), Param::I64(count as i64)],
        )?;
    }
    crate::backend::sqlite::metadata::signatures::write(tx, &batch.signatures)?;
    Ok(Published {
        lost: batch
            .objects
            .iter()
            .filter(|o| !inserted.contains(&o.object_id))
            .map(|o| o.object_id)
            .collect(),
    })
}

/// Borrow complete immutable bodies into bounded INSERT pages in caller order.
fn write_packs(tx: &Transaction<'_>, packs: &[PublishedPack]) -> Result<(), BackendError> {
    if packs.is_empty() {
        return Ok(());
    }
    const PREFIX: &str = "INSERT INTO pack(pack_id,domain,digest,length,body) VALUES ";
    const ROW: &str = "(?,?,?,?,?)";
    let limit = tx
        .input_limit(5, PREFIX.len(), ROW.len() + 1)?
        .min(Transaction::STATEMENT_ROW_LIMIT);
    let mut remaining = packs;
    while !remaining.is_empty() {
        // rusqlite's safe BLOB binding copies into SQLite. Keep the aggregate
        // binding charge within the preceding one-ordinary-pack statement bound.
        // An existing large singleton remains alone, with no companion bodies.
        let mut count = 1;
        let mut bytes = remaining[0].body().len() as u64 + 56;
        while count < remaining.len().min(limit) {
            let next = remaining[count].body().len() as u64 + 56;
            if bytes.saturating_add(next) > layerfs_storage::policy::PACK_LIMIT as u64 + 56 {
                break;
            }
            bytes += next;
            count += 1;
        }
        let (page, tail) = remaining.split_at(count);
        remaining = tail;
        let sql = format!(
            "{}{}",
            PREFIX,
            std::iter::repeat_n(ROW, page.len())
                .collect::<Vec<_>>()
                .join(",")
        );
        let encoded = page
            .iter()
            .map(|p| {
                let info = p.info();
                (
                    info.pack_id,
                    if info.domain == PackDomain::Metadata {
                        0i64
                    } else {
                        1
                    },
                    *info.key.as_bytes(),
                    info.length as i64,
                    p.body().as_slice(),
                )
            })
            .collect::<Vec<_>>();
        let values = encoded
            .iter()
            .flat_map(|r| [&r.0 as &dyn rusqlite::ToSql, &r.1, &r.2, &r.3, &r.4])
            .collect::<Vec<_>>();
        tx.borrowed(&sql, &values, bytes)?;
        let mut w = tx.work.borrow_mut();
        w.sealed_inserts += page.len() as u64;
        w.sealed_body_bytes += page.iter().map(|p| p.body().len() as u64).sum::<u64>();
    }
    Ok(())
}

// Immutable control/unit INSERTs in the existing publication transaction.
pub(crate) fn write(tx: &Transaction<'_>, packs: &[PublishedPack]) -> Result<(), BackendError> {
    for pack in packs {
        let (header, views) = layout::views(pack).map_err(|_| BackendError::Integrity)?;
        let info = pack.info();
        let id = info.pack_id;
        let domain = i64::from(info.domain == PackDomain::Payload);
        let length = info.length as i64;
        let digest = info.key.as_bytes().as_slice();
        let control = &pack.body()[..header.body_offset];
        tx.borrowed(
            "INSERT INTO pack(pack_id,domain,digest,length,control) VALUES(?,?,?,?,?)",
            &[&id, &domain, &digest, &length, &control],
            56 + control.len() as u64,
        )?;
        for (number, view) in views.iter().enumerate() {
            let number = number as i64;
            let offset = view.start as i64;
            let length = (view.end - view.start) as i64;
            let body = &pack.body()[view.start..view.end];
            tx.borrowed(
                "INSERT INTO pack_unit(pack_id,group_number,offset,length,body) VALUES(?,?,?,?,?)",
                &[&id, &number, &offset, &length, &body],
                32 + body.len() as u64,
            )?;
        }
        let mut work = tx.work.borrow_mut();
        work.sealed_inserts += 1 + views.len() as u64;
        work.sealed_body_bytes += pack.body().len() as u64;
    }
    Ok(())
}
