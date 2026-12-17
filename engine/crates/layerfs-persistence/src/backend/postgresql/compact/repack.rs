//! #389 stage G: PostgreSQL kept-pack repacking.
//!
//! Previously PostgreSQL compaction copied every pack in `gc_live_pack` whole,
//! so dead duplicate objects inside a kept pack (`kept_waste`) remained forever.
//! This pass inspects kept packs in `{scratch}.pack` whose live objects occupy
//! a strict subset of the pack's records (and have no delta descendants whose
//! `ancestors` list references their old `(group_number, record_number)`),
//! rebuilds the pack with `layerfs_storage::pack::repack::retain_records`, and
//! updates `{scratch}.pack` and `{scratch}.object_location` before the swap.
use super::op::stage;
use crate::backend::postgresql::session::connection::Session;
use crate::backend::seam::Param;
use layerfs_history::error::{HistoryError, HistoryResult};
use layerfs_storage::encoding::codec::{CompressionWorkspace, DecompressionWorkspace};
use layerfs_storage::pack::layout::parse_header;
use layerfs_storage::pack::repack::retain_records;
use std::collections::BTreeMap;
use std::sync::Arc;

/// Bytes reclaimed from repacked kept packs inside `{scratch}`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RepackStats {
    pub packs_repacked: u64,
    pub bytes_saved: i64,
    pub metadata_bytes_saved: i64,
}

/// Repacks wasteful kept packs in `{scratch}.pack` in place (before the
/// `pack_immutable` trigger is attached and before `{scratch}` is swapped live).
pub(crate) fn repack_scratch_packs(
    session: &Arc<Session>,
    scratch: &str,
) -> HistoryResult<RepackStats> {
    // Only repack packs that have at least one live object and whose objects
    // carry empty `ancestors` (FULL records) and are not referenced as delta
    // bases by other packs 鈥?preserving every ancestor list verbatim.
    let candidates: Vec<(i64, i64, i64)> = stage(session, |tx| {
        let rows = tx.query(
            &format!(
                "SELECT p.pack_id, p.domain, p.length \
                 FROM {scratch}.pack p \
                 WHERE p.length >= 256 \
                   AND EXISTS (SELECT 1 FROM {scratch}.object_location l WHERE l.pack_id = p.pack_id) \
                   AND NOT EXISTS (SELECT 1 FROM {scratch}.object_location l \
                                   WHERE l.pack_id = p.pack_id AND l.ancestors IS NOT NULL AND octet_length(l.ancestors) > 0) \
                   AND NOT EXISTS (SELECT 1 FROM {scratch}.object_location d \
                                   WHERE d.ancestors IS NOT NULL AND octet_length(d.ancestors) > 0) \
                 ORDER BY p.pack_id"
            ),
            Vec::new(),
        )?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push((row.get(0)?, row.get(1)?, row.get(2)?));
        }
        Ok(out)
    })?;

    if candidates.is_empty() {
        return Ok(RepackStats::default());
    }

    let mut compression = CompressionWorkspace::new().map_err(|_| HistoryError::Integrity("repack compression"))?;
    let mut decompression = DecompressionWorkspace::new().map_err(|_| HistoryError::Integrity("repack decompression"))?;
    let mut stats = RepackStats::default();

    for (pack_id, domain, old_len) in candidates {
        let (body, live_rows): (Vec<u8>, Vec<(Vec<u8>, i16, i16)>) = stage(session, |tx| {
            let prows = tx.query(
                &format!("SELECT body FROM {scratch}.pack WHERE pack_id = $1"),
                vec![Param::I64(pack_id)],
            )?;
            let body: Vec<u8> = prows
                .first()
                .ok_or(HistoryError::Integrity("repack missing pack"))?
                .get(0)?;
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

        let Ok(header) = parse_header(&body) else {
            continue;
        };
        let mut keep: Vec<Vec<usize>> = vec![Vec::new(); header.group_count];
        let mut by_group_rec: BTreeMap<(usize, usize), Vec<u8>> = BTreeMap::new();
        let mut valid = true;
        for (oid, grp, rec) in &live_rows {
            let (g, r) = (*grp as usize, *rec as usize);
            if g >= header.group_count {
                valid = false;
                break;
            }
            keep[g].push(r);
            by_group_rec.insert((g, r), oid.clone());
        }
        if !valid {
            continue;
        }
        for recs in &mut keep {
            recs.sort_unstable();
            recs.dedup();
        }

        let repacked = match retain_records(&body, &keep, &mut compression, &mut decompression) {
            Ok(Some(rep)) => rep,
            Ok(None) => continue,
            Err(_) => continue,
        };
        let new_len = repacked.body.len() as i64;
        if new_len >= old_len {
            continue;
        }
        let Ok(new_header) = parse_header(&repacked.body) else {
            continue;
        };
        let new_dir = repacked.body[..new_header.body_offset].to_vec();
        let new_digest = blake3::hash(&repacked.body).as_bytes().to_vec();

        // Build updated (object_id, new_group, new_record) triples.
        let mut updates: Vec<(Vec<u8>, i64, i64)> = Vec::with_capacity(live_rows.len());
        for (old_g, recs) in keep.iter().enumerate() {
            if recs.is_empty() {
                continue;
            }
            let Some(new_g) = repacked.groups[old_g] else {
                continue;
            };
            for (new_r, &old_r) in recs.iter().enumerate() {
                if let Some(oid) = by_group_rec.get(&(old_g, old_r)) {
                    updates.push((oid.clone(), new_g as i64, new_r as i64));
                }
            }
        }

        stage(session, |tx| {
            tx.query(
                &format!(
                    "UPDATE {scratch}.pack \
                     SET digest = $1, length = $2, body = $3, directory = $4 \
                     WHERE pack_id = $5"
                ),
                vec![
                    Param::Bytes(new_digest),
                    Param::I64(new_len),
                    Param::Bytes(repacked.body),
                    Param::Bytes(new_dir),
                    Param::I64(pack_id),
                ],
            )?;
            for (oid, ng, nr) in updates {
                tx.query(
                    &format!(
                        "UPDATE {scratch}.object_location \
                         SET group_number = $1::smallint, record_number = $2::smallint \
                         WHERE object_id = $3"
                    ),
                    vec![Param::I64(ng), Param::I64(nr), Param::Bytes(oid)],
                )?;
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

    Ok(stats)
}
