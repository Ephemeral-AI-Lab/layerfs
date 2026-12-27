//! One plain publication in one transaction (`Mode::Admit`, #389; `Mode::Write`
//! inside a lane the caller holds): no lane row of its own. Pack bodies go first, by `COPY BINARY`: their ids were reserved, so
//! no other writer can touch those rows. One data-modifying statement then
//! adds the locations, inode value blocks (#91), signatures and totals; the
//! COMMIT acknowledges packs and rows together. A refused or failed step
//! rolls the whole publication back; pack ids are never reused.
//!
//! A location is inserted when no row of its id exists (#90): schema 7's
//! unique key on `object_id` keeps one row per id (`ON CONFLICT DO
//! NOTHING`), so concurrent publications need no lane to keep it.
//! A signature must name a location of this publication or a stored one.
//!
//! Each pack row carries `directory`, a copy of its body's header and group
//! directory (`body[0..body_offset)`); the schema's `pack_directory_check`
//! refuses a copy that is not that prefix. Each inserted location carries
//! its ancestor list (#758, `object_location.ancestors`): `''` for a FULL
//! record, else one D1 entry per base down to the FULL record, nearest
//! first, each `varint(zigzag(pack - previous pack)) || u8 group ||
//! varint(record) || varint(canonical length - 1)`, the first relative to
//! the row's own pack. The ROWS statement fills them from the catalog's
//! winning rows in its one snapshot: a base stored before this publication,
//! or one this batch lost to it, gives `entry(winner) || winner.ancestors`,
//! found with the same id-key probe as the first-wins check; a base
//! this batch inserts gives `entry(its row) || its list`, by recursion over
//! the batch only. An in-batch base can still lose to a publication that
//! commits after that snapshot: [`rows`] then clears the lists that named
//! it (#389 R5), and a NULL list is read by walking the chain. The entry
//! being relative to the row's own pack is what lets a base's list be
//! appended verbatim.
use super::super::session::transaction::Transaction;
use crate::backend::error::BackendError;
use layerfs_content::ObjectId;
use layerfs_storage::{location::PackDomain, pack::layout, port::*};
use postgres::types::Type;
use std::collections::BTreeSet;

/// The pack bodies' `COPY`.
pub(crate) const COPY: &str =
    "COPY pack (pack_id,domain,digest,length,body,directory) FROM STDIN (FORMAT binary)";

/// Every pack body of a plain publication, by binary COPY.
pub(crate) fn packs(tx: &Transaction<'_>, packs: &[PublishedPack]) -> Result<(), BackendError> {
    let directories = packs.iter().map(directory).collect::<Result<Vec<_>, _>>()?;
    if tx.blobs.is_some() {
        let indexes = packs
            .iter()
            .map(|p| super::super::blob_index::encode(p.body()))
            .collect::<Result<Vec<_>, _>>()?;
        tx.copy_in(
            "COPY pack (pack_id,domain,digest,length,body,directory,record_index) FROM STDIN (FORMAT binary)",
            &[Type::INT8,Type::INT8,Type::BYTEA,Type::INT8,Type::BYTEA,Type::BYTEA,Type::BYTEA],
            |writer| {
                for ((pack,dir),index) in packs.iter().zip(&directories).zip(&indexes) {
                    let info = pack.info();
                    let payload = info.domain == PackDomain::Payload;
                    writer.write(&[
                        &info.pack_id,
                        &i64::from(payload),
                        &info.key.as_bytes().as_slice(),
                        &(info.length as i64),
                        &(!payload).then_some(pack.body().as_slice()),
                        dir,
                        index,
                    ])?;
                }
                Ok(())
            },
        )?;
        return Ok(());
    }
    tx.copy_in(
        COPY,
        &[
            Type::INT8,
            Type::INT8,
            Type::BYTEA,
            Type::INT8,
            Type::BYTEA,
            Type::BYTEA,
        ],
        |writer| {
            for (pack, directory) in packs.iter().zip(&directories) {
                let info = pack.info();
                let domain = i64::from(info.domain == PackDomain::Payload);
                writer.write(&[
                    &info.pack_id,
                    &domain,
                    &info.key.as_bytes().as_slice(),
                    &(info.length as i64),
                    &pack.body().as_slice(),
                    directory,
                ])?;
            }
            Ok(())
        },
    )?;
    Ok(())
}

/// A pack's directory copy: its header and group directory,
/// `body[0..body_offset)`, as the reader's group plan takes it.
fn directory(pack: &PublishedPack) -> Result<&[u8], BackendError> {
    let body = pack.body();
    let header = layout::parse_header(body).map_err(|_| BackendError::Integrity)?;
    body.get(..header.body_offset)
        .ok_or(BackendError::Integrity)
}

/// Every row of one publication in one statement. Its sub-statements see
/// one snapshot and touch distinct rows; the totals
/// count only locations this statement inserted, and a signature may name
/// one of them. A NULL id row refuses the publication: a block's ordinals
/// were already stored, or a signature names no location. `OFFSET 0` keeps
/// each probe for a location or for a stored block a correlated index
/// lookup: without it the planner may hash the whole table.
///
/// `src` probes each batch id once (`lost`: a row of that id is stored).
/// `lists` derives the ancestor lists of the rows to insert (module doc):
/// its first branch takes FULL rows and rows whose base is not inserted by
/// this batch, the winner found by one more id probe; its recursive
/// branch walks the batch only, children after their in-batch base, at most
/// 64 levels deep (`l.d<64`: deeper than any readable chain, whose policy
/// ceiling is 50, so it only stops a malformed batch). Each entry's operands are columns of an `OFFSET 0`
/// subquery, so `ancestor_entry` stays inlined. A list is NULL, unrecorded,
/// when its base's own list is, its base is stored nowhere, or it would have
/// more entries than the policy's depth cap for its role (that of a metadata
/// chain for roles 3, 4 and 6 to 9, of a chunk for 2, else of a whole file) or
/// more than the column's 850 bytes. A list is no proof of a chain's depth, so
/// none refuses a row (#1439).
///
/// Two things do, and with a row the whole statement: the depth the Save
/// counted ($23) is past that same cap (`2201F`, [`BackendError::DeepChain`]),
/// or the base is stored elsewhere than the Save read it ($20 to $22, `2201E`,
/// [`BackendError::BaseElsewhere`]). The first holds a Save that counted right
/// to the Store's cap; a count that is itself too small passes. The second
/// looks at the direct base only.
///
/// `gone` refuses a row whose list is NULL although its base is named, when no
/// location row stores that base (`2201G`, [`BackendError::LostBase`]): a Save
/// can find one in memory after its row was removed from outside, and nobody
/// could read a record on it. Only a row whose own base gives it a NULL list
/// is looked at, one probe of the unique id key each, so a batch whose lists
/// are all recorded pays none.
pub(crate) fn rows_sql(
    sql: &'static str,
    schema: Option<&str>,
    hybrid: bool,
) -> std::borrow::Cow<'static, str> {
    if !hybrid {
        return sql.into();
    }
    let prefix = schema.map(|s| format!("{s}.")).unwrap_or_default();
    // Only the winning location owns the edge, including in a deduplication race.
    let edges = format!(
        "edges AS (INSERT INTO {prefix}object_delta_base(object_id,base_object_id)
         SELECT ins.object_id,s.b FROM ins JOIN src s ON s.i=ins.object_id
         WHERE s.b IS NOT NULL),"
    );
    sql.replace("/*hybrid_edges*/", &edges).into()
}

pub(crate) const ROWS: &str = include_str!("../../../../sql/postgresql/metadata/publish_rows.sql");

/// Where the Save measured each row's base, in three columns; NULL is not
/// compared.
pub(super) fn places(batch: &Publication) -> [Vec<Option<i64>>; 3] {
    let at = |index: usize| batch.bases.get(index).copied().flatten();
    let column = |f: fn((i64, usize, usize)) -> i64| {
        let rows = 0..batch.objects.len();
        rows.map(|index| at(index).map(f)).collect()
    };
    [
        column(|(pack, _, _)| pack),
        column(|(_, group, _)| group as i64),
        column(|(_, _, record)| record as i64),
    ]
}

/// The depth the Save counted for each row; NULL is not checked.
pub(super) fn depths(batch: &Publication) -> Vec<Option<i64>> {
    let at = |index: usize| batch.depths.get(index).map(|depth| i64::from(*depth));
    (0..batch.objects.len()).map(at).collect()
}

pub(crate) fn rows(tx: &Transaction<'_>, batch: &Publication) -> Result<Published, BackendError> {
    // Ids are distinct: `storage::publication` refuses a repeated one.
    let objects = &batch.objects;
    let ids: Vec<&[u8]> = objects
        .iter()
        .map(|o| o.object_id.as_bytes().as_slice())
        .collect();
    let column = |f: fn(&layerfs_storage::location::ObjectLocation) -> i64| {
        objects.iter().map(f).collect::<Vec<_>>()
    };
    let roles = column(|o| i64::from(o.role.code()));
    let lengths = column(|o| o.canonical_length as i64);
    let packs = column(|o| o.pack_id);
    let groups = column(|o| o.group_number as i64);
    let records = column(|o| o.record_number as i64);
    let metadata = batch
        .packs
        .iter()
        .filter(|pack| pack.info().domain == PackDomain::Metadata)
        .map(|pack| pack.info().length as i64)
        .sum::<i64>();
    let stored = batch
        .packs
        .iter()
        .map(|pack| pack.info().length as i64)
        .sum::<i64>();
    // Blocks are encoded here, before the statement that holds the lane.
    let values = crate::storage::blocks::values::encode(&batch.inode_values)?;
    let ordinals: Vec<i64> = values.iter().map(|b| i64::from(b.first)).collect();
    let lasts: Vec<i64> = values.iter().map(|b| i64::from(b.last)).collect();
    let bodies: Vec<&[u8]> = values.iter().map(|b| b.body.as_slice()).collect();
    let (release, first, count) = match batch.release_ordinals {
        Some((first, count)) => (true, i64::from(first), count as i64),
        None => (false, 0, 0),
    };
    let signatures = &batch.signatures;
    let slots: Vec<i64> = signatures.iter().map(|r| r.slot as i64).collect();
    let stamps: Vec<i64> = signatures.iter().map(|r| r.stamp as i64).collect();
    let signed: Vec<&[u8]> = signatures
        .iter()
        .map(|r| r.object_id.as_bytes().as_slice())
        .collect();
    let digests: Vec<&[u8]> = signatures.iter().map(|r| r.signature.as_slice()).collect();
    // The logical base of each row, NULL for a FULL record (#758).
    let bases: Vec<Option<&[u8]>> = objects
        .iter()
        .map(|o| o.base.as_ref().map(|b| b.as_bytes().as_slice()))
        .collect();
    let [base_packs, base_groups, base_records] = places(batch);
    let depths = depths(batch);
    let bytes = objects.len() as u64 * 136
        + values.iter().map(|b| b.body.len() as u64 + 16).sum::<u64>()
        + signatures.len() as u64 * 80
        + 48;
    let mut inserted = BTreeSet::new();
    for row in tx.typed(
        &rows_sql(ROWS, None, tx.blobs.is_some()),
        &[
            &ids,
            &roles,
            &lengths,
            &packs,
            &groups,
            &records,
            &stored,
            &metadata,
            &ordinals,
            &bodies,
            &first,
            &count,
            &release,
            &slots,
            &stamps,
            &signed,
            &digests,
            &lasts,
            &bases,
            &base_packs,
            &base_groups,
            &base_records,
            &depths,
        ],
        bytes,
    )? {
        // A NULL id: a block's ordinals were already stored, or a signature
        // names no location; nothing commits.
        let id: Option<Vec<u8>> = row.try_get(0).map_err(|_| BackendError::Integrity)?;
        let id = id.ok_or(BackendError::Integrity)?;
        inserted.insert(ObjectId::from_bytes(&id).map_err(|_| BackendError::Integrity)?);
    }
    // #389 R5: if an in-batch base lost `ON CONFLICT` and its pack kept no live
    // locator in this batch, clear `ancestors` on any inserted delta whose
    // in-batch chain named that base, using only the batch's own ids (unique
    // `object_id` index, no `pack_id` scan, zero work in the normal case).
    let clear_ids = super::publish_flight::r5_clear_ids_from_inserted(objects, &inserted);
    if !clear_ids.is_empty() {
        let clear_bytes: Vec<&[u8]> = clear_ids.iter().map(|id| id.as_slice()).collect();
        tx.typed(
            "UPDATE object_location SET ancestors = NULL \
             WHERE object_id = ANY($1::bytea[]) AND ancestors IS NOT NULL",
            &[&clear_bytes],
            (clear_bytes.len() as u64) * 32,
        )?;
    }
    Ok(Published {
        lost: objects
            .iter()
            .filter(|o| !inserted.contains(&o.object_id))
            .map(|o| o.object_id)
            .collect(),
    })
}
