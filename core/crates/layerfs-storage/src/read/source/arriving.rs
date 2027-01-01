//! Objects rebuilt from the groups that came with a read's locate reply
//! ([`LocatedGroups`]).
//!
//! The provider returns, pack by pack, the groups that located FULL chunks lie
//! in. Once its statement is over their objects are rebuilt and hashed, and
//! each pack's bytes dropped before the next pack's. Nothing is rebuilt while
//! the reply arrives: the connection's buffers would lie between the objects,
//! which stay for long, and hold their memory in the heap when they go. Only a
//! group the demand took some records of stays in the reader's pack cache, as
//! a group read leaves it there, and later locates name it as held: small
//! reads of a group's chunks get its bytes once. What the reply does not
//! carry, and a record that names a base, is read as before.
use super::{super::Fetch, fetch::checked_rows, hints::check_directory};
use crate::{
    encoding::{framed_record_count, GroupSlice, PackCache},
    error::{StorageError, StorageResult},
    location::{LocatedObject, ObjectLocation},
    pack::layout::PackLane,
    policy::located_group_bytes,
    port::LocatedGroups,
};
use layerfs_content::ObjectId;
use std::collections::BTreeSet;

/// What a read does with the objects its locate carries.
pub(crate) struct Carried<'a> {
    /// Canonical bytes the read may return.
    pub(crate) limit: usize,
    /// Rebuilds one located object from its group and keeps it, or leaves it,
    /// a record that names a base, to the read.
    pub(crate) rebuild: &'a mut Rebuild<'a>,
}
pub(crate) type Rebuild<'a> = dyn FnMut(&ObjectLocation, GroupSlice<'_>) -> StorageResult<()> + 'a;

impl Fetch {
    /// Rebuilds what `read` takes of `came`, the groups that the reply of a
    /// locate of `page` carried beside `rows`.
    pub(super) fn rebuild_carried(
        &self,
        page: &[ObjectId],
        rows: &[LocatedObject],
        resident: &[i64],
        came: Vec<LocatedGroups>,
        cache: &mut PackCache,
        read: &mut Carried<'_>,
    ) -> StorageResult<()> {
        let bad = || StorageError::Integrity("located groups reply");
        if came.is_empty() {
            return Ok(());
        }
        let order = in_order(page, rows, read.limit)?;
        let (mut packs, mut bytes) = (BTreeSet::new(), 0);
        for groups in came {
            let id = groups.pack.pack_id;
            bytes += groups.bytes.len();
            if bytes > located_group_bytes(page.len())
                || resident.binary_search(&id).is_ok()
                || !packs.insert(id)
            {
                return Err(bad());
            }
            if !order.is_empty() {
                self.rebuild_pack(rows, &order, &groups, cache, read)?;
            }
        }
        Ok(())
    }
    fn rebuild_pack(
        &self,
        rows: &[LocatedObject],
        order: &[usize],
        groups: &LocatedGroups,
        cache: &mut PackCache,
        read: &mut Carried<'_>,
    ) -> StorageResult<()> {
        let bad = || StorageError::Integrity("located groups reply");
        let info = groups.pack;
        let end = groups.offset + groups.bytes.len();
        let (header, views) = check_directory(info, &groups.directory)
            .map_err(|_| StorageError::Integrity("port chain locator"))?;
        if header.lane != PackLane::Chunk
            || !views.iter().any(|view| view.start == groups.offset)
            || !views.iter().any(|view| view.end == end)
        {
            return Err(bad());
        }
        let place = |at: &usize| {
            let row = &rows[*at].location;
            (row.pack_id, row.group_number)
        };
        let from = order.partition_point(|at| place(at).0 < info.pack_id);
        let own = &order[from..order.partition_point(|at| place(at).0 <= info.pack_id)];
        // Of a pack that some row names, and as that row's.
        if own.is_empty() || own.iter().any(|at| rows[*at].pack != info) {
            return Err(bad());
        }
        for records in own.chunk_by(|one, next| place(one) == place(next)) {
            let number = place(&records[0]).1;
            let view = *(views.get(number)).ok_or(StorageError::Integrity("group ordinal"))?;
            if view.start < groups.offset || view.end > end {
                continue;
            }
            let bytes = &groups.bytes[view.start - groups.offset..view.end - groups.offset];
            let group = GroupSlice {
                header,
                view,
                bytes,
            };
            for at in records {
                (read.rebuild)(&rows[*at].location, group)?;
            }
            let partly = records.len() < framed_record_count(bytes)?;
            if partly && cache.held(info.pack_id, number).is_none() {
                cache.keep_carried(self, info, number, group)?;
            }
        }
        self.note(|c| {
            c.located_group_packs += 1;
            c.located_group_bytes += groups.bytes.len() as u64;
            c.pack_read_bytes += groups.bytes.len() as u64;
            c.pack_misses += 1;
        });
        Ok(())
    }
}

/// The checked rows' positions in the order of their packs, groups and
/// records. None for a read that cannot succeed: one that names an object the
/// Store does not hold, or more bytes than it may return, is refused before
/// any body is used, as without carried groups.
fn in_order(page: &[ObjectId], rows: &[LocatedObject], limit: usize) -> StorageResult<Vec<usize>> {
    checked_rows(page, rows)?;
    let bytes: usize = rows.iter().map(|row| row.location.canonical_length).sum();
    if rows.len() < page.len() || bytes > limit {
        return Ok(Vec::new());
    }
    let mut order: Vec<_> = (0..rows.len()).collect();
    order.sort_unstable_by_key(|at| {
        let row = &rows[*at].location;
        (row.pack_id, row.group_number, row.record_number)
    });
    Ok(order)
}
