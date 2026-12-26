//! The raw group count and end offsets are needed for exact kept-waste
//! accounting. Store just those directories beside the pack directory.
//! Compressed groups are charged at their decoded width, like stored_edge.
use super::session::{rows, transaction::Transaction};
use crate::backend::error::BackendError;
use layerfs_content::ObjectId;
use layerfs_storage::{
    encoding::delta::{
        edge::{sparse_directory, RecordDirectory, Sparse},
        read::ChainEdge,
    },
    location::{ObjectLocation, PackDomain},
    pack::layout::{self, GroupCodec, GroupView},
};
use std::collections::HashMap;
use BackendError::Integrity;

pub(crate) fn encode(body: &[u8]) -> Result<Option<Vec<u8>>, BackendError> {
    let header = layout::parse_header(body).map_err(|_| Integrity)?;
    if PackDomain::for_lane(header.lane) != PackDomain::Payload {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    for n in 0..header.group_count {
        let v = layout::group_view(body, header, n).map_err(|_| Integrity)?;
        if v.codec == GroupCodec::Raw {
            let group = body.get(v.start..v.end).ok_or(Integrity)?;
            let dir = RecordDirectory::of(group).map_err(|_| Integrity)?;
            bytes.extend_from_slice(&group[..4 + 4 * dir.count()]);
        }
    }
    Ok(Some(bytes))
}

struct Index {
    groups: Vec<GroupView>,
    raw: HashMap<usize, RecordDirectory>,
}
impl Index {
    fn parse(length: i64, header: &[u8], mut index: &[u8]) -> Result<Self, BackendError> {
        let header_info =
            layout::parse_directory_header(header, length.try_into().map_err(|_| Integrity)?)
                .map_err(|_| Integrity)?;
        let groups = layout::directory_group_views(header, header_info).map_err(|_| Integrity)?;
        let mut raw = HashMap::new();
        for v in &groups {
            if v.codec != GroupCodec::Raw {
                continue;
            }
            let Sparse::Ready(dir) = sparse_directory(*v, |start, len| {
                let at = start.checked_sub(v.start)?;
                index.get(at..at.checked_add(len)?)
            })
            .map_err(|_| Integrity)?
            else {
                return Err(Integrity);
            };
            index = &index[4 + 4 * dir.count()..];
            raw.insert(v.start, dir);
        }
        if !index.is_empty() {
            return Err(Integrity);
        }
        Ok(Self { groups, raw })
    }
    fn width(&self, item: &ObjectLocation) -> Result<u64, BackendError> {
        let view = self.groups.get(item.group_number).ok_or(Integrity)?;
        if view.codec == GroupCodec::Raw {
            let (start, end) = self
                .raw
                .get(&view.start)
                .ok_or(Integrity)?
                .range(item.record_number)
                .map_err(|_| Integrity)?;
            return Ok((end - start) as u64);
        }
        Ok(view.decoded_length as u64)
    }
}
fn indexes(tx: &Transaction<'_>, ids: &[i64]) -> Result<HashMap<i64, Index>, BackendError> {
    let sql=format!("SELECT pack_id,length,directory,record_index FROM {}.pack WHERE domain=1 AND pack_id=ANY($1::bigint[])",tx.schema);
    let mut out = HashMap::new();
    for row in tx.typed(&sql, &[&ids], 8 * ids.len() as u64)? {
        let r = rows::record_first(&row, 4)?;
        out.insert(
            r.get(0)?,
            Index::parse(r.get(1)?, &r.get::<Vec<u8>>(2)?, &r.get::<Vec<u8>>(3)?)?,
        );
    }
    Ok(out)
}
pub(crate) fn edges(
    tx: &Transaction<'_>,
    wave: &[ObjectLocation],
) -> Result<Vec<(ObjectId, ChainEdge)>, BackendError> {
    let mut packs: Vec<_> = wave
        .iter()
        .filter(|o| !o.role.has_references())
        .map(|o| o.pack_id)
        .collect();
    packs.dedup();
    if packs.is_empty() {
        return Ok(Vec::new());
    }
    let indices = indexes(tx, &packs)?;
    let ids: Vec<_> = wave
        .iter()
        .filter(|o| indices.contains_key(&o.pack_id))
        .map(|o| o.object_id.as_bytes().as_slice())
        .collect();
    let mut bases = HashMap::new();
    let sql=format!("SELECT object_id,base_object_id FROM {}.object_delta_base WHERE object_id=ANY($1::bytea[])",tx.schema);
    for row in tx.typed(&sql, &[&ids], 32 * ids.len() as u64)? {
        let r = rows::record_first(&row, 2)?;
        let id = |i| ObjectId::from_bytes(&r.get::<Vec<u8>>(i)?).map_err(|_| Integrity);
        bases.insert(id(0)?, id(1)?);
    }
    let mut out = Vec::new();
    for o in wave {
        if let Some(index) = indices.get(&o.pack_id) {
            out.push((
                o.object_id,
                ChainEdge {
                    base: bases.get(&o.object_id).copied(),
                    width: index.width(o)?,
                },
            ));
        }
    }
    Ok(out)
}
pub(crate) fn directories(
    tx: &Transaction<'_>,
    pack: i64,
    views: &[GroupView],
) -> Result<Option<Vec<RecordDirectory>>, BackendError> {
    let Some(index) = indexes(tx, &[pack])?.remove(&pack) else {
        return Ok(None);
    };
    views
        .iter()
        .map(|v| index.raw.get(&v.start).cloned().ok_or(Integrity))
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}
