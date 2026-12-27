//! #389 stage G: PostgreSQL kept-pack repacking.
use super::op::stage;
use crate::backend::postgresql::session::connection::Session;
use crate::backend::seam::Param;
use layerfs_history::error::{HistoryError, HistoryResult};
use layerfs_storage::encoding::codec::{CompressionWorkspace, DecompressionWorkspace};
use layerfs_storage::pack::layout::parse_header;
use layerfs_storage::pack::repack::retain_records;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;

/// A live location row of a pack being repacked: its object id, group and record.
type LiveRow = (Vec<u8>, i16, i16);

/// Bytes reclaimed from repacked kept packs inside `{scratch}`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RepackStats {
    pub packs_repacked: u64,
    pub bytes_saved: i64,
    pub metadata_bytes_saved: i64,
}

/// Repacks wasteful kept packs in `{scratch}.pack` in place (after scratch
/// indexes exist so `WHERE object_id = $3` is an index seek, and before the
/// `pack_immutable` trigger is attached at swap time).
pub(crate) fn repack_scratch_packs(
    session: &Arc<Session>,
    schema: &str,
    scratch: &str,
) -> HistoryResult<RepackStats> {
    // Create a temporary index on scratch object_location(pack_id) so per-pack
    // locator lookups are O(log N) instead of O(packs * objects).
    stage(session, |tx| {
        tx.batch(&format!(
            "CREATE INDEX IF NOT EXISTS object_location_repack_pack_id ON {scratch}.object_location (pack_id)"
        ))?;
        Ok(())
    })?;

    let candidates: Vec<(i64, i64, i64, Vec<u8>)> = stage(session, |tx| {
        let rows = tx.query(
            &format!(
                "SELECT p.pack_id, p.domain, p.length, p.digest \
                 FROM {scratch}.pack p \
                 JOIN pg_temp.gc_partly_dead_pack d ON d.pack_id = p.pack_id \
                 WHERE p.length >= 256 \
                   AND EXISTS (SELECT 1 FROM {scratch}.object_location l WHERE l.pack_id = p.pack_id) \
                   AND NOT EXISTS (SELECT 1 FROM {scratch}.object_location l \
                                   WHERE l.pack_id = p.pack_id AND l.ancestors IS NOT NULL AND octet_length(l.ancestors) > 0) \
                   AND NOT EXISTS (SELECT 1 FROM {scratch}.object_location d, \
                                        LATERAL {schema}.ancestor_entries(d.pack_id, d.ancestors) a \
                                   WHERE d.ancestors IS NOT NULL AND octet_length(d.ancestors) > 0 \
                                     AND a.pack_id = p.pack_id) \
                 ORDER BY p.pack_id"
            ),
            Vec::new(),
        )?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?));
        }
        Ok(out)
    })?;

    if candidates.is_empty() {
        stage(session, |tx| {
            tx.batch(&format!(
                "DROP INDEX IF EXISTS {scratch}.object_location_repack_pack_id"
            ))?;
            Ok(())
        })?;
        return Ok(RepackStats::default());
    }

    let mut compression =
        CompressionWorkspace::new().map_err(|_| HistoryError::Integrity("repack compression"))?;
    let mut decompression = DecompressionWorkspace::new()
        .map_err(|_| HistoryError::Integrity("repack decompression"))?;
    let mut stats = RepackStats::default();

    for (pack_id, domain, old_len, stored_digest) in candidates {
        let external = session.settings.blobs.as_ref().filter(|_| domain == 1);
        let loaded = if let Some(store) = external {
            let info = crate::backend::seam::pack_info(pack_id, domain, &stored_digest, old_len)?;
            Some(
                store
                    .whole(info)
                    .map_err(|e| match e {
                        layerfs_storage::port::PersistenceError::BackendUnavailable => {
                            HistoryError::ContinuityUnavailable
                        }
                        _ => HistoryError::Integrity("repack external pack"),
                    })?
                    .into_parts()
                    .1,
            )
        } else {
            None
        };
        let (body, live_rows): (Vec<u8>, Vec<LiveRow>) = stage(session, |tx| {
            let body = if let Some(body) = loaded {
                body
            } else {
                let prows = tx.query(
                    &format!("SELECT body FROM {scratch}.pack WHERE pack_id = $1"),
                    vec![Param::I64(pack_id)],
                )?;
                let body: Vec<u8> = prows
                    .first()
                    .ok_or(HistoryError::Integrity("repack missing pack"))?
                    .get(0)?;
                body
            };
            let lrows = tx.query(
                &format!(
                    "SELECT object_id, group_number::bigint, record_number::bigint \
                     FROM {scratch}.object_location \
                     WHERE pack_id = $1 \
                     ORDER BY group_number, record_number"
                ),
                vec![Param::I64(pack_id)],
            )?;
            let mut live = Vec::with_capacity(lrows.len());
            for r in lrows {
                let oid: Vec<u8> = r.get(0)?;
                let grp: i64 = r.get(1)?;
                let rec: i64 = r.get(2)?;
                live.push((oid, grp as i16, rec as i16));
            }
            Ok((body, live))
        })?;

        if live_rows.is_empty() {
            continue;
        }

        // A pack that cannot be rebuilt exactly (its body differs from its
        // digest, a locator names a group or record it does not hold, or two
        // objects name one record) is kept whole, as SQLite does: the round
        // still collects everything else, and the next one does not stop on
        // the same pack.
        let actual_digest = Sha256::digest(&body);
        if actual_digest.as_slice() != stored_digest.as_slice() {
            continue;
        }

        let header = parse_header(&body)
            .map_err(|_| HistoryError::Integrity("repack invalid pack header"))?;
        let mut keep: Vec<Vec<usize>> = vec![Vec::new(); header.group_count];
        let mut by_group_rec: BTreeMap<(usize, usize), Vec<Vec<u8>>> = BTreeMap::new();
        let mut valid = true;
        for (oid, grp, rec) in &live_rows {
            let (g, r) = (*grp as usize, *rec as usize);
            if g >= header.group_count {
                valid = false;
                break;
            }
            let named = by_group_rec.entry((g, r)).or_default();
            if !named.is_empty() {
                valid = false;
                break;
            }
            named.push(oid.clone());
            keep[g].push(r);
        }
        if !valid {
            continue;
        }
        for recs in &mut keep {
            recs.sort_unstable();
        }

        let repacked = match retain_records(&body, &keep, &mut compression, &mut decompression) {
            Ok(Some(rep)) => rep,
            Ok(None) => continue,
            Err(_) => continue,
        };
        let new_len = i64::try_from(repacked.body.len())
            .map_err(|_| HistoryError::Integrity("repack length overflow"))?;
        if new_len >= old_len || repacked.body.len() < 32 {
            continue;
        }
        let Ok(new_header) = parse_header(&repacked.body) else {
            continue;
        };
        let new_dir = repacked.body[..new_header.body_offset].to_vec();
        let new_digest = Sha256::digest(&repacked.body).to_vec();

        let mut updates: Vec<(Vec<u8>, i64, i64)> = Vec::with_capacity(live_rows.len());
        for (old_g, recs) in keep.iter().enumerate() {
            if recs.is_empty() {
                continue;
            }
            let Some(new_g) = repacked.groups[old_g] else {
                continue;
            };
            for (new_r, &old_r) in recs.iter().enumerate() {
                if let Some(oids) = by_group_rec.get(&(old_g, old_r)) {
                    for oid in oids {
                        updates.push((oid.clone(), new_g as i64, new_r as i64));
                    }
                }
            }
        }
        if updates.len() != live_rows.len() {
            return Err(HistoryError::Integrity("repack locator count mismatch"));
        }

        if let Some(store) = external {
            stage(session, |tx| {
                let staged = tx.query(
                    "INSERT INTO gc_blob_retirement_item(op_id,pack_id,digest,replacement_digest)
                     SELECT op_id,$1,$2,$3 FROM gc_op WHERE id=1 RETURNING 1",
                    vec![
                        Param::I64(pack_id),
                        Param::Bytes(stored_digest.clone()),
                        Param::Bytes(new_digest.clone()),
                    ],
                )?;
                if staged.len() != 1 {
                    return Err(HistoryError::Integrity("missing repack operation"));
                }
                Ok(())
            })?;
            store
                .repack(pack_id, &new_digest, &repacked.body)
                .map_err(|_| HistoryError::ContinuityUnavailable)?;
        }
        stage(session, |tx| {
            let (column, bytes) = if external.is_some() {
                let index = super::super::blob_index::encode(&repacked.body)?
                    .ok_or(HistoryError::Integrity("repack index"))?;
                ("record_index", index)
            } else {
                ("body", repacked.body)
            };
            let p_upd = tx.query(
                &format!(
                    "UPDATE {scratch}.pack SET digest=$1, length=$2, {column}=$3, directory=$4
                     WHERE pack_id=$5 RETURNING 1"
                ),
                vec![
                    Param::Bytes(new_digest),
                    Param::I64(new_len),
                    Param::Bytes(bytes),
                    Param::Bytes(new_dir),
                    Param::I64(pack_id),
                ],
            )?;
            if p_upd.len() != 1 {
                return Err(HistoryError::Integrity("repack pack update count"));
            }
            let mut oids: Vec<Vec<u8>> = Vec::with_capacity(updates.len());
            let mut ngs: Vec<i64> = Vec::with_capacity(updates.len());
            let mut nrs: Vec<i64> = Vec::with_capacity(updates.len());
            for (oid, ng, nr) in updates {
                oids.push(oid);
                ngs.push(ng);
                nrs.push(nr);
            }
            let expected_len = oids.len();
            let l_upd = tx.typed(
                &format!(
                    "UPDATE {scratch}.object_location l \
                     SET group_number = u.g::smallint, record_number = u.r::smallint \
                     FROM unnest($1::bytea[], $2::bigint[], $3::bigint[]) u(o, g, r) \
                     WHERE l.object_id = u.o AND l.pack_id = $4 RETURNING 1"
                ),
                &[&oids, &ngs, &nrs, &pack_id],
                (expected_len as u64) * 48,
            )?;
            if l_upd.len() != expected_len {
                return Err(HistoryError::Integrity("repack locator update count"));
            }
            Ok(())
        })?;

        let saved = old_len - new_len;
        stats.packs_repacked += 1;
        stats.bytes_saved += saved;
        if domain == 0 {
            stats.metadata_bytes_saved += saved;
        }
    }

    stage(session, |tx| {
        tx.batch(&format!(
            "DROP INDEX IF EXISTS {scratch}.object_location_repack_pack_id"
        ))?;
        Ok(())
    })?;

    Ok(stats)
}
