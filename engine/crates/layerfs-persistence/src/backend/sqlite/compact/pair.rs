//! Opt-in experiment on small Monolithic SQLite rebuilds. No live file is
//! edited, and only the existing, verified staged-file install can publish.
use super::{repack, types::db_error};
use layerfs_content::{encode_whole_file_payload, FinalizedObject, ObjectId, ObjectRole};
use layerfs_history::error::{HistoryError, HistoryResult};
use layerfs_storage::{
    encoding::{
        delta::record, encode_full, framed_record, CodecProfile, CompressionWorkspace,
        DecompressionWorkspace,
    },
    location::ObjectLocation,
    pack::{assemble, build_group, layout, layout::GroupCodec, PackLane},
    port::ObjectKey,
    save::SaveProfile,
    StorageCapacities, StoragePolicy,
};
use rusqlite::{params, Connection};
use std::collections::BTreeMap;

pub(super) const MAX_OBJECTS: u64 = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Removed {
    pub(crate) id: ObjectId,
    pub(crate) saved: u64,
    pub(crate) base_width: u64,
}
type Edge = (ObjectLocation, Option<ObjectId>);

fn integrity() -> HistoryError {
    HistoryError::Integrity("staged pair rewrite")
}
fn storage(_: layerfs_storage::StorageError) -> HistoryError {
    integrity()
}

fn record_at<'a>(pack: &'a [u8], loc: &ObjectLocation) -> HistoryResult<&'a [u8]> {
    let header = layout::parse_header(pack).map_err(storage)?;
    let group = layout::group_view(pack, header, loc.group_number).map_err(storage)?;
    if header.lane != PackLane::WholeFile || group.codec != GroupCodec::Raw {
        return Err(integrity());
    }
    framed_record(&pack[group.start..group.end], loc.record_number).map_err(storage)
}

/// Parse the complete small mark's physical edges, including metadata.
fn edges(c: &Connection, codec: &mut DecompressionWorkspace) -> HistoryResult<Option<Vec<Edge>>> {
    let mut s = c.prepare("SELECT object_id,role,canonical_length,pack_id,group_number,record_number         FROM main.object_location ORDER BY pack_id,group_number,record_number").map_err(db_error)?;
    let mut rows = s.query([]).map_err(db_error)?;
    let mut out = Vec::new();
    let mut previous = None;
    while let Some(r) = rows.next().map_err(db_error)? {
        if out.len() as u64 == MAX_OBJECTS {
            return Ok(None);
        }
        let id: Vec<u8> = r.get(0).map_err(db_error)?;
        let loc = ObjectLocation {
            object_id: ObjectId::from_bytes(&id).map_err(|_| integrity())?,
            role: ObjectRole::from_code(r.get(1).map_err(db_error)?).map_err(|_| integrity())?,
            canonical_length: r.get::<_, u32>(2).map_err(db_error)? as usize,
            pack_id: r.get(3).map_err(db_error)?,
            group_number: r.get::<_, u16>(4).map_err(db_error)? as usize,
            record_number: r.get::<_, u16>(5).map_err(db_error)? as usize,
            base: None,
        };
        if previous.as_ref().map(|(id, _)| *id) != Some(loc.pack_id) {
            let size: i64 = c
                .query_row(
                    "SELECT length FROM main.pack WHERE pack_id=?1",
                    [loc.pack_id],
                    |r| r.get(0),
                )
                .map_err(db_error)?;
            if size < 0 || size > layerfs_storage::policy::PACK_LIMIT as i64 {
                return Ok(None);
            }
            let Some(pack) = repack::read(c, "main", loc.pack_id, false)? else {
                return Ok(None);
            };
            previous = Some((loc.pack_id, pack));
        }
        let pack = &previous.as_ref().ok_or_else(integrity)?.1.body;
        let header = layout::parse_header(pack).map_err(storage)?;
        let group = layout::group_view(pack, header, loc.group_number).map_err(storage)?;
        let body = &pack[group.start..group.end];
        let decoded;
        let body = if group.codec == GroupCodec::Zstandard {
            if header.lane != PackLane::Ordinary {
                return Ok(None);
            }
            decoded = codec
                .decompress_group(body, group.decoded_length)
                .map_err(storage)?;
            &decoded[..]
        } else {
            body
        };
        let ordinal = if header.lane == PackLane::Singleton {
            0
        } else {
            loc.record_number
        };
        let record = framed_record(body, ordinal).map_err(storage)?;
        let base = record::stored_base(header.lane, record, loc.canonical_length, loc.role)
            .map_err(storage)?;
        out.push((loc, base));
    }
    Ok(Some(out))
}

fn raw(
    codec: &mut DecompressionWorkspace,
    capacities: &StorageCapacities,
    bytes: &[u8],
    loc: &ObjectLocation,
    base: Option<&[u8]>,
) -> HistoryResult<Vec<u8>> {
    let rec = record::parse(PackLane::WholeFile, bytes, loc.canonical_length).map_err(storage)?;
    let profile = CodecProfile::whole_file(capacities);
    let payload = match (base, rec.base, record::is_stored(rec.tag)) {
        (None, None, true) if rec.raw_length == rec.frame.len() => rec.frame.to_vec(),
        (None, None, false) => codec
            .decompress(profile, rec.frame, rec.raw_length)
            .map_err(storage)?,
        (Some(b), Some(_), false) => codec
            .decompress_prefix(profile, rec.frame, rec.raw_length, b)
            .map_err(storage)?,
        _ => return Err(integrity()),
    };
    let canonical = encode_whole_file_payload(&payload).map_err(|_| integrity())?;
    let obj = FinalizedObject::new(ObjectRole::WholeFile, canonical).map_err(|_| integrity())?;
    if obj.id() != loc.object_id {
        return Err(integrity());
    }
    Ok(payload)
}

fn records(pack: &[u8]) -> HistoryResult<Option<usize>> {
    let header = layout::parse_header(pack).map_err(storage)?;
    if header.lane != PackLane::WholeFile || header.group_count != 1 {
        return Ok(None);
    }
    let group = layout::group_view(pack, header, 0).map_err(storage)?;
    if group.codec != GroupCodec::Raw {
        return Ok(None);
    }
    Ok(Some(
        layerfs_storage::encoding::framed_record_count(&pack[group.start..group.end])
            .map_err(storage)?,
    ))
}

/// Run inside copy_rows' transaction, with normal repack excluded. Reuse the
/// two-record pack id and remove a different pack containing only the base.
pub(super) fn try_once(c: &Connection, candidates: &[[u8; 32]]) -> HistoryResult<Option<Removed>> {
    if candidates.is_empty() || candidates.len() as u64 > MAX_OBJECTS {
        return Ok(None);
    }
    let mut decoder = DecompressionWorkspace::new().map_err(storage)?;
    let Some(rows) = edges(c, &mut decoder)? else {
        return Ok(None);
    };
    let lookup: BTreeMap<_, _> = rows.iter().map(|(l, b)| (l.object_id, (*l, *b))).collect();
    let capacity = c.query_row("SELECT format_profile,small_file_threshold_bytes,whole_file_delta_max_depth,chunk_delta_max_depth,metadata_delta_max_depth FROM main.store_policy WHERE id=1", [], |r|
        Ok(StoragePolicy::new(r.get(0)?,u64::from(r.get::<_,u32>(1)?),r.get(2)?,r.get(3)?)
            .with_metadata_depth(r.get(4)?))).map_err(db_error)?;
    let capacity = StorageCapacities::from_policy(capacity).map_err(storage)?;
    for id in candidates {
        let id = ObjectId::from_bytes(id).map_err(|_| integrity())?;
        let Some((base, None)) = lookup.get(&id) else {
            continue;
        };
        if base.role != ObjectRole::WholeFile
            || base.group_number != 0
            || base.record_number != 0
            || rows
                .iter()
                .filter(|(l, _)| l.pack_id == base.pack_id)
                .count()
                != 1
        {
            continue;
        }
        let kids = rows
            .iter()
            .filter(|(_, p)| *p == Some(id))
            .map(|(l, _)| *l)
            .collect::<Vec<_>>();
        let [a, b] = kids.as_slice() else {
            continue;
        };
        if a.role != ObjectRole::WholeFile
            || b.role != ObjectRole::WholeFile
            || a.pack_id != b.pack_id
            || a.pack_id == base.pack_id
            || a.group_number != 0
            || b.group_number != 0
            || a.record_number != 0
            || b.record_number != 1
            || rows.iter().filter(|(l, _)| l.pack_id == a.pack_id).count() != 2
            || rows
                .iter()
                .any(|(_, p)| *p == Some(a.object_id) || *p == Some(b.object_id))
        {
            continue;
        }
        let approved: bool = c
            .query_row(
                "SELECT base_only=1 FROM scratch.visited WHERE object_id=?1",
                [id.as_bytes().as_slice()],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if !approved {
            continue;
        }
        let Some(old_base) = repack::read(c, "main", base.pack_id, false)? else {
            continue;
        };
        let Some(old_pair) = repack::read(c, "main", a.pack_id, false)? else {
            continue;
        };
        if records(&old_base.body)? != Some(1) || records(&old_pair.body)? != Some(2) {
            continue;
        }
        let raw_base = raw(
            &mut decoder,
            &capacity,
            record_at(&old_base.body, base)?,
            base,
            None,
        )?;
        let mut encoder = CompressionWorkspace::new().map_err(storage)?;
        let mut frames = Vec::new();
        for l in [a, b] {
            let payload = raw(
                &mut decoder,
                &capacity,
                record_at(&old_pair.body, l)?,
                l,
                Some(&raw_base),
            )?;
            let canonical = encode_whole_file_payload(&payload).map_err(|_| integrity())?;
            frames.push(
                encode_full(
                    &canonical,
                    l.role,
                    &capacity,
                    &mut encoder,
                    &mut SaveProfile::default(),
                )
                .map_err(storage)?
                .record,
            );
        }
        let Ok(group) = build_group(PackLane::WholeFile, &frames, Some(&mut encoder)) else {
            continue;
        };
        let Ok(body) = assemble(PackLane::WholeFile, &[group]) else {
            continue;
        };
        let before = old_base.body.len() + old_pair.body.len();
        if body.len() >= before {
            continue;
        }
        for l in [a, b] {
            raw(&mut decoder, &capacity, record_at(&body, l)?, l, None)?;
        }
        let digest = ObjectKey::for_bytes(&body);
        let key = id.as_bytes().as_slice();
        c.execute(
            "DELETE FROM main.content_signature WHERE object_id=?1",
            [key],
        )
        .map_err(db_error)?;
        c.execute("DELETE FROM main.file_digest WHERE root=?1", [key])
            .map_err(db_error)?;
        let old_deleted = c
            .execute("DELETE FROM main.object_location WHERE object_id=?1", [key])
            .map_err(db_error)?;
        let pack_deleted = c
            .execute("DELETE FROM main.pack WHERE pack_id=?1", [base.pack_id])
            .map_err(db_error)?;
        let updated = c
            .execute(
                "UPDATE main.pack SET body=?1,digest=?2,length=?3 WHERE pack_id=?4",
                params![
                    &body,
                    digest.as_bytes().as_slice(),
                    body.len() as i64,
                    a.pack_id
                ],
            )
            .map_err(db_error)?;
        if (old_deleted, pack_deleted, updated) != (1, 1, 1) {
            return Err(integrity());
        }
        c.execute_batch("CREATE TABLE scratch.rewritten (          pack_id INTEGER PRIMARY KEY,digest BLOB NOT NULL,length INTEGER NOT NULL,records INTEGER NOT NULL        ) STRICT, WITHOUT ROWID").map_err(db_error)?;
        c.execute(
            "INSERT INTO scratch.rewritten VALUES(?1,?2,?3,2)",
            params![a.pack_id, digest.as_bytes().as_slice(), body.len() as i64],
        )
        .map_err(db_error)?;
        return Ok(Some(Removed {
            id,
            saved: (before - body.len()) as u64,
            base_width: layerfs_storage::encoding::delta::read::record_width(&old_base.body, base)
                .map_err(storage)?,
        }));
    }
    Ok(None)
}

/// Add the experiment to the common staged accounting without changing
/// the default build, or sharing bookkeeping with the normal repack path.
pub(super) fn after_copy(
    connection: &Connection,
    request: &crate::gc::compact::CompactRequest,
    kept: &crate::KeptObjects,
    monolithic: bool,
    repacked: &mut repack::Repacked,
    stored: &mut i64,
) -> HistoryResult<()> {
    if !request.experimental_pair_rewrite
        || !monolithic
        || kept.len() as u64 > MAX_OBJECTS
        || kept.partly_dead_count() != 0
    {
        return Ok(());
    }
    let ids: Vec<_> = kept
        .waste()
        .delta_base_references()
        .iter()
        .map(|id| *id.as_bytes())
        .collect();
    if let Some(removed) = try_once(connection, &ids)? {
        *stored = stored
            .checked_sub(removed.saved as i64)
            .filter(|&n| n >= 0)
            .ok_or_else(integrity)?;
        repacked.rewritten += 1;
        repacked.bases_before += removed.base_width;
        repacked.pair_removed = Some(removed);
    }
    Ok(())
}
