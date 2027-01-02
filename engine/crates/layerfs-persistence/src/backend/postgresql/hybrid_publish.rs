//! Full atomic registration (`publish_rows.sql`, `object_delta_base`,
//! split-pack `record_index` verification), `inode_values`, and `signatures`
//! for `PostgresHybridCatalog`.

use super::hybrid_helpers::{decode_domain, encode_domain, map_pg_err};
use super::objects::publish;
use super::objects::publish_flight;
use layerfs_content::ObjectId;
use layerfs_storage::location::{InodeValueRow, PackInfo, SignatureRow};
use layerfs_storage::port::{
    encode_pack_record_index, verify_split_pack_record, CatalogPublication, ExternalPackKey,
    ExternalStoreId, ObjectKey, PersistenceError, Published,
};
use postgres::Transaction;
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn read_inode_values(
    tx: &mut Transaction<'_>,
    schema: &str,
    ordinals: &[u32],
    out: &mut Vec<InodeValueRow>,
) -> Result<(), PersistenceError> {
    out.clear();
    if ordinals.is_empty() {
        return Ok(());
    }
    crate::storage::metadata::values::check_request(ordinals)?;
    let (mut lows, mut highs) = (Vec::new(), Vec::new());
    for &ord in ordinals {
        match highs.last_mut() {
            Some(hi) if *hi + 1 == i64::from(ord) => *hi += 1,
            _ => {
                lows.push(i64::from(ord));
                highs.push(i64::from(ord));
            }
        }
    }
    let skip: [i64; 0] = [];
    let sql = super::metadata::values::values_sql(schema);
    let rows = tx
        .query(&sql, &[&lows, &highs, &skip.as_slice()])
        .map_err(map_pg_err)?;
    let mut blocks = Vec::with_capacity(rows.len());
    for row in rows {
        let first = u32::try_from(row.get::<_, i64>(0)).map_err(|_| PersistenceError::Malformed)?;
        let last = u32::try_from(row.get::<_, i64>(1)).map_err(|_| PersistenceError::Malformed)?;
        let body: Option<Vec<u8>> = row.get(2);
        let body = body.ok_or(PersistenceError::Malformed)?;
        blocks.push(Ok((first, last, body)));
    }
    let mut local = Vec::new();
    crate::storage::blocks::values::pick(ordinals, blocks, &mut local)?;
    crate::storage::metadata::values::check_answer(ordinals, &local)?;
    *out = local;
    Ok(())
}

pub(super) fn read_signatures(
    tx: &mut Transaction<'_>,
    schema: &str,
    out: &mut Vec<SignatureRow>,
) -> Result<(), PersistenceError> {
    out.clear();
    let sql = super::metadata::signatures::signatures_sql(schema);
    let rows = tx.query(&sql, &[]).map_err(map_pg_err)?;
    if rows.len() > 8192 {
        return Err(PersistenceError::Malformed);
    }
    let mut local = Vec::with_capacity(rows.len());
    for row in rows {
        let slot =
            usize::try_from(row.get::<_, i64>(0)).map_err(|_| PersistenceError::Malformed)?;
        let stamp = u64::try_from(row.get::<_, i64>(1)).map_err(|_| PersistenceError::Malformed)?;
        let oid_bytes: Option<Vec<u8>> = row.get(2);
        let sig_bytes: Option<Vec<u8>> = row.get(3);
        let object_id = ObjectId::from_bytes(&oid_bytes.ok_or(PersistenceError::Malformed)?)
            .map_err(|_| PersistenceError::Malformed)?;
        let signature: [u8; 32] = sig_bytes
            .ok_or(PersistenceError::Malformed)?
            .try_into()
            .map_err(|_| PersistenceError::Malformed)?;
        local.push(SignatureRow {
            slot,
            stamp,
            object_id,
            signature,
        });
    }
    local.sort_unstable_by_key(|row| row.stamp);
    *out = local;
    Ok(())
}

pub(super) fn prepare_inline_indices(
    batch: &CatalogPublication,
    publication_bytes: u64,
    store_id: ExternalStoreId,
) -> Result<Vec<(usize, Vec<u8>)>, PersistenceError> {
    batch.validate(publication_bytes, Some(store_id))?;
    let mut out = Vec::with_capacity(batch.inline_packs().len());
    for pack in batch.inline_packs() {
        let dir_len = layerfs_storage::pack::layout::parse_header(pack.body())
            .map_err(|_| PersistenceError::Malformed)?
            .body_offset;
        let rec_idx = encode_pack_record_index(pack.info(), pack.body())?;
        out.push((dir_len, rec_idx));
    }
    Ok(out)
}

pub(super) fn register_tx(
    tx: &mut Transaction<'_>,
    schema: &str,
    key_prefix: &str,
    instance_hex: &str,
    batch: &CatalogPublication,
    inline_indices: &[(usize, Vec<u8>)],
) -> Result<Published, PersistenceError> {
    if inline_indices.len() != batch.inline_packs().len() {
        return Err(PersistenceError::Malformed);
    }

    enum PackIndex<'a> {
        Borrowed {
            info: PackInfo,
            dir: &'a [u8],
            rec_idx: &'a [u8],
        },
    }

    let mut batch_indices: BTreeMap<i64, PackIndex<'_>> = BTreeMap::new();
    for (pack, (dir_len, rec_idx)) in batch.inline_packs().iter().zip(inline_indices) {
        let info = pack.info();
        let len = i64::try_from(info.length).map_err(|_| PersistenceError::Malformed)?;
        let dir = &pack.body()[..*dir_len];
        tx.execute(
            &format!(
                "INSERT INTO {schema}.pack(pack_id,domain,digest,length,body,directory,record_index) \
                 VALUES($1,$2,$3,$4,$5,$6,$7)"
            ),
            &[
                &info.pack_id,
                &encode_domain(info.domain),
                &info.key.as_bytes().as_slice(),
                &len,
                &pack.body().as_slice(),
                &dir,
                &rec_idx.as_slice(),
            ],
        )
        .map_err(map_pg_err)?;
        batch_indices.insert(
            info.pack_id,
            PackIndex::Borrowed {
                info,
                dir,
                rec_idx: rec_idx.as_slice(),
            },
        );
    }
    for pack in batch.external_packs() {
        let info = pack.info();
        let len = i64::try_from(info.length).map_err(|_| PersistenceError::Malformed)?;
        let expected_key = ExternalPackKey::for_pack(key_prefix, instance_hex, info)?;
        if pack.key() != &expected_key {
            return Err(PersistenceError::Malformed);
        }
        tx.execute(
            &format!(
                "INSERT INTO {schema}.pack\
                 (pack_id,domain,digest,length,body,directory,external_key,record_index) \
                 VALUES($1,$2,$3,$4,NULL,$5,$6,$7)"
            ),
            &[
                &info.pack_id,
                &encode_domain(info.domain),
                &info.key.as_bytes().as_slice(),
                &len,
                &pack.directory(),
                &pack.key().as_str(),
                &pack.record_index(),
            ],
        )
        .map_err(map_pg_err)?;
        batch_indices.insert(
            info.pack_id,
            PackIndex::Borrowed {
                info,
                dir: pack.directory(),
                rec_idx: pack.record_index(),
            },
        );
    }

    // Verify EVERY object location (same-batch AND previously persisted packs)
    // against its pack's directory and canonical record_index.
    let mut seen_positions = BTreeSet::new();
    let mut cached_dirs: BTreeMap<i64, (PackInfo, Vec<u8>, Vec<u8>)> = BTreeMap::new();
    for loc in batch.objects() {
        if !seen_positions.insert((loc.pack_id, loc.group_number, loc.record_number)) {
            return Err(PersistenceError::Malformed);
        }
        if let Some(entry) = batch_indices.get(&loc.pack_id) {
            let PackIndex::Borrowed { info, dir, rec_idx } = *entry;
            verify_split_pack_record(info, dir, rec_idx, loc)?;
            continue;
        }
        let (info, dir, rec_idx) = match cached_dirs.get(&loc.pack_id) {
            Some(entry) => entry,
            None => {
                let row = tx
                    .query_opt(
                        &format!(
                            "SELECT domain, digest, length, directory, record_index \
                             FROM {schema}.pack WHERE pack_id = $1"
                        ),
                        &[&loc.pack_id],
                    )
                    .map_err(map_pg_err)?
                    .ok_or(PersistenceError::Malformed)?;
                let digest: [u8; 32] = row
                    .get::<_, Vec<u8>>(1)
                    .try_into()
                    .map_err(|_| PersistenceError::Malformed)?;
                let info = PackInfo {
                    pack_id: loc.pack_id,
                    domain: decode_domain(row.get(0))?,
                    key: ObjectKey::from_bytes(digest),
                    length: usize::try_from(row.get::<_, i64>(2))
                        .map_err(|_| PersistenceError::Malformed)?,
                };
                let dir: Vec<u8> = row.get(3);
                let rec_idx: Option<Vec<u8>> = row.get(4);
                let rec_idx = rec_idx.ok_or(PersistenceError::Malformed)?;
                cached_dirs
                    .entry(loc.pack_id)
                    .or_insert((info, dir, rec_idx))
            }
        };
        verify_split_pack_record(*info, dir, rec_idx, loc)?;
    }

    let objects = batch.objects();
    let ids: Vec<&[u8]> = objects
        .iter()
        .map(|o| o.object_id.as_bytes().as_slice())
        .collect();
    let roles: Vec<i64> = objects.iter().map(|o| i64::from(o.role.code())).collect();
    let lengths: Vec<i64> = objects
        .iter()
        .map(|o| i64::try_from(o.canonical_length).map_err(|_| PersistenceError::Malformed))
        .collect::<Result<_, _>>()?;
    let packs: Vec<i64> = objects.iter().map(|o| o.pack_id).collect();
    let groups: Vec<i64> = objects
        .iter()
        .map(|o| i64::try_from(o.group_number).map_err(|_| PersistenceError::Malformed))
        .collect::<Result<_, _>>()?;
    let records: Vec<i64> = objects
        .iter()
        .map(|o| i64::try_from(o.record_number).map_err(|_| PersistenceError::Malformed))
        .collect::<Result<_, _>>()?;
    let metadata = batch
        .inline_packs()
        .iter()
        .map(|p| i64::try_from(p.info().length).unwrap_or(0))
        .sum::<i64>();
    let stored = metadata
        + batch
            .external_packs()
            .iter()
            .map(|p| i64::try_from(p.info().length).unwrap_or(0))
            .sum::<i64>();
    let values = crate::storage::blocks::values::encode(batch.inode_values())?;
    let ordinals: Vec<i64> = values.iter().map(|b| i64::from(b.first)).collect();
    let lasts: Vec<i64> = values.iter().map(|b| i64::from(b.last)).collect();
    let bodies: Vec<&[u8]> = values.iter().map(|b| b.body.as_slice()).collect();
    let (release, first, count) = match batch.release_ordinals() {
        Some((first, count)) => (
            true,
            i64::from(first),
            i64::try_from(count).map_err(|_| PersistenceError::Malformed)?,
        ),
        None => (false, 0, 0),
    };
    let signatures = batch.signatures();
    let slots: Vec<i64> = signatures
        .iter()
        .map(|r| i64::try_from(r.slot).map_err(|_| PersistenceError::Malformed))
        .collect::<Result<_, _>>()?;
    let stamps: Vec<i64> = signatures
        .iter()
        .map(|r| i64::try_from(r.stamp).map_err(|_| PersistenceError::Malformed))
        .collect::<Result<_, _>>()?;
    let signed: Vec<&[u8]> = signatures
        .iter()
        .map(|r| r.object_id.as_bytes().as_slice())
        .collect();
    let digests: Vec<&[u8]> = signatures.iter().map(|r| r.signature.as_slice()).collect();
    let bases: Vec<Option<&[u8]>> = objects
        .iter()
        .map(|o| o.base.as_ref().map(|b| b.as_bytes().as_slice()))
        .collect();
    let base_places = batch.bases();
    let map_place = |f: fn((i64, usize, usize)) -> i64| -> Vec<Option<i64>> {
        (0..objects.len())
            .map(|i| base_places.get(i).copied().flatten().map(f))
            .collect()
    };
    let base_packs = map_place(|(p, _, _)| p);
    let base_groups = map_place(|(_, g, _)| g as i64);
    let base_records = map_place(|(_, _, r)| r as i64);
    let depths: Vec<Option<i64>> = (0..objects.len())
        .map(|i| batch.depths().get(i).map(|d| i64::from(*d)))
        .collect();

    let mut inserted = BTreeSet::new();
    for row in tx
        .query(
            publish::ROWS,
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
        )
        .map_err(map_pg_err)?
    {
        let id: Option<Vec<u8>> = row.get(0);
        let id = id.ok_or(PersistenceError::Malformed)?;
        inserted.insert(ObjectId::from_bytes(&id).map_err(|_| PersistenceError::Malformed)?);
    }

    let clear_ids = publish_flight::r5_clear_ids_from_inserted(objects, &inserted);
    if !clear_ids.is_empty() {
        let clear_bytes: Vec<&[u8]> = clear_ids.iter().map(|id| id.as_slice()).collect();
        tx.execute(
            &format!(
                "UPDATE {schema}.object_location SET ancestors = NULL \
                 WHERE object_id = ANY($1::bytea[]) AND ancestors IS NOT NULL"
            ),
            &[&clear_bytes],
        )
        .map_err(map_pg_err)?;
    }

    // Batch sparse winning delta-base edges via a single unnest insert.
    let mut delta_objs: Vec<&[u8]> = Vec::new();
    let mut delta_bases: Vec<&[u8]> = Vec::new();
    for loc in objects {
        if inserted.contains(&loc.object_id) {
            if let Some(ref base_id) = loc.base {
                delta_objs.push(loc.object_id.as_bytes().as_slice());
                delta_bases.push(base_id.as_bytes().as_slice());
            }
        }
    }
    if !delta_objs.is_empty() {
        tx.execute(
            &format!(
                "INSERT INTO {schema}.object_delta_base(object_id,base_object_id) \
                 SELECT * FROM unnest($1::bytea[], $2::bytea[])"
            ),
            &[&delta_objs, &delta_bases],
        )
        .map_err(map_pg_err)?;
    }

    Ok(Published {
        lost: objects
            .iter()
            .filter(|o| !inserted.contains(&o.object_id))
            .map(|o| o.object_id)
            .collect(),
    })
}
