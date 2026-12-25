//! Existing group/pack grammar with bounded immutable placement.
use crate::{
    encoding::CompressionWorkspace,
    error::{StorageError, StorageResult},
    location::{ObjectLocation, PackDomain},
    pack::{
        assemble_consuming, build_group,
        layout::{self, EncodedGroup, PackLane},
    },
    policy::PACK_LIMIT,
    port::{BasePlace, PublishedPack},
};
use layerfs_content::{ObjectId, ObjectRole};
use std::{cell::Cell, collections::HashMap};

pub(crate) struct Member {
    pub(crate) id: ObjectId,
    pub(crate) role: ObjectRole,
    pub(crate) length: usize,
    pub(crate) references: Vec<ObjectId>,
    /// The record's delta base; `None` for a FULL record.
    pub(crate) base: Option<ObjectId>,
    /// Where that base was when the record was packed.
    pub(crate) measured: Option<BasePlace>,
    /// `EncodedRecord::depth`.
    pub(crate) depth: u8,
}
#[derive(Default)]
pub(crate) struct Group {
    pub(crate) records: Vec<Vec<u8>>,
    pub(crate) members: Vec<Member>,
    pub(crate) payload: usize,
    pub(crate) canonical: usize,
}
struct Framed {
    group: EncodedGroup,
    members: Vec<Member>,
}
#[derive(Default)]
struct Queue {
    lane: Option<PackLane>,
    groups: Vec<Framed>,
    bytes: usize,
    rows: usize,
}
/// The most member rows the queues hold at once: a page of its own, apart
/// from the pending wave's object bound.
const PACK_QUEUE_ROW_LIMIT: usize = 512;
pub(crate) struct Sealed {
    pub(crate) pack: PublishedPack,
    pub(super) members: Vec<(ObjectLocation, Member)>,
}
/// Where one of the packer's members is (#414). Every member is in exactly
/// one place: a lane's open group, that lane's queue, or a ready pack.
#[derive(Clone, Copy)]
enum Slot {
    /// Not sealed yet: in `lane`'s open group, or framed in its queue.
    Pending {
        lane: PackLane,
        queued: bool,
        length: usize,
    },
    /// Sealed into a ready pack at this location.
    Ready(ObjectLocation),
}
/// This Save's unregistered objects: open groups, queued groups and ready
/// packs. `index` names every member of all three, so a lookup is one hash
/// probe instead of a walk over them (#414); it changes exactly where a
/// member moves (`push`, `seal_lane`, `place`, `clear_ready`), and a failed
/// seal or flush, which may drop members it had taken, rebuilds it from the
/// containers. It holds no more members than they do.
pub(crate) struct Packer {
    groups: [Group; 4],
    queued: [Queue; 4],
    ready: Vec<Sealed>,
    index: HashMap<ObjectId, Slot>,
    /// Position in `ready` of each ready pack.
    packs: HashMap<i64, usize>,
    pub(crate) group_ns: u64,
    /// Lookups of this Save's own objects, and the members they compared
    /// (#414, `IndexProfile`).
    pub(crate) lookups: Cell<u64>,
    pub(crate) steps: Cell<u64>,
}
impl Packer {
    pub(crate) fn new() -> Self {
        Self {
            groups: std::array::from_fn(|_| Group::default()),
            queued: std::array::from_fn(|_| Queue::default()),
            ready: Vec::new(),
            index: HashMap::new(),
            packs: HashMap::new(),
            group_ns: 0,
            lookups: Cell::new(0),
            steps: Cell::new(0),
        }
    }
    fn count(&self, steps: usize) {
        self.lookups.set(self.lookups.get() + 1);
        self.steps.set(self.steps.get() + steps as u64);
    }
    fn slot(&self, id: ObjectId) -> Option<Slot> {
        self.count(1);
        self.index.get(&id).copied()
    }
    pub(crate) fn unfinished(&self) -> bool {
        self.groups.iter().any(|group| !group.records.is_empty())
            || self.queued.iter().any(|queue| queue.lane.is_some())
    }
    /// Whether the packer holds `id`: open, queued or in a ready pack.
    pub(crate) fn holds(&self, id: ObjectId) -> bool {
        self.slot(id).is_some()
    }
    pub(crate) fn pending(&self, id: ObjectId) -> bool {
        self.pending_length(id).is_some()
    }
    /// Canonical length of a member not sealed yet, read without sealing.
    pub(crate) fn pending_length(&self, id: ObjectId) -> Option<usize> {
        match self.slot(id)? {
            Slot::Pending { length, .. } => Some(length),
            Slot::Ready(_) => None,
        }
    }
    pub(crate) fn location(&self, id: ObjectId) -> Option<ObjectLocation> {
        self.held(id).flatten()
    }
    /// The location of `id` when the packer holds it: `Some(None)` before it
    /// is sealed.
    pub(crate) fn held(&self, id: ObjectId) -> Option<Option<ObjectLocation>> {
        Some(match self.slot(id)? {
            Slot::Ready(location) => Some(location),
            Slot::Pending { .. } => None,
        })
    }
    /// `lane`'s open group.
    pub(crate) fn group(&self, lane: PackLane) -> &Group {
        &self.groups[lane.index()]
    }
    /// Appends one record and its member to `lane`'s open group. A member the
    /// packer already holds is `Integrity`: admission places an object once.
    pub(crate) fn push(
        &mut self,
        lane: PackLane,
        record: Vec<u8>,
        member: Member,
    ) -> StorageResult<()> {
        let std::collections::hash_map::Entry::Vacant(slot) = self.index.entry(member.id) else {
            return Err(StorageError::Integrity("save object packed twice"));
        };
        slot.insert(Slot::Pending {
            lane,
            queued: false,
            length: member.length,
        });
        let group = &mut self.groups[lane.index()];
        group.payload += record.len();
        group.canonical += member.length;
        group.records.push(record);
        group.members.push(member);
        Ok(())
    }
    /// The sealed packs not registered yet, in sealing order.
    pub(crate) fn ready(&self) -> &[Sealed] {
        &self.ready
    }
    /// The ready pack `pack_id`.
    pub(crate) fn sealed(&self, pack_id: i64) -> Option<&Sealed> {
        self.packs.get(&pack_id).map(|at| &self.ready[*at])
    }
    /// Changes what a ready member tells the provider of its base's place and
    /// its depth, once they are known again (`publish/unsettled.rs`).
    pub(super) fn remeasure(&mut self, id: ObjectId, change: impl FnOnce(&mut Member)) {
        let Some(location) = self.location(id) else {
            return;
        };
        let Some(&pack) = self.packs.get(&location.pack_id) else {
            return;
        };
        if let Some((_, member)) = self.ready[pack]
            .members
            .iter_mut()
            .find(|(row, _)| row.object_id == id)
        {
            change(member);
        }
    }
    /// Takes `id` out of the ready pack that names it; its record stays in
    /// the pack's body, unnamed.
    pub(super) fn withdraw(&mut self, id: ObjectId) -> Option<Member> {
        let pack = *self.packs.get(&self.location(id)?.pack_id)?;
        let members = &mut self.ready[pack].members;
        let at = members.iter().position(|(row, _)| row.object_id == id)?;
        self.index.remove(&id);
        Some(members.remove(at).1)
    }
    /// Forgets the ready packs once registration took them.
    pub(crate) fn clear_ready(&mut self) {
        for sealed in std::mem::take(&mut self.ready) {
            for (location, _) in &sealed.members {
                self.index.remove(&location.object_id);
            }
        }
        self.packs.clear();
    }
    /// Rebuilds the index from the containers after a failed seal or flush.
    fn reindex(&mut self) {
        self.index.clear();
        self.packs.clear();
        for lane in PackLane::ALL {
            for member in &self.groups[lane.index()].members {
                self.index.insert(
                    member.id,
                    Slot::Pending {
                        lane,
                        queued: false,
                        length: member.length,
                    },
                );
            }
            for framed in &self.queued[lane.index()].groups {
                for member in &framed.members {
                    self.index.insert(
                        member.id,
                        Slot::Pending {
                            lane,
                            queued: true,
                            length: member.length,
                        },
                    );
                }
            }
        }
        for (at, sealed) in self.ready.iter().enumerate() {
            self.packs.insert(sealed.pack.info().pack_id, at);
            for (location, _) in &sealed.members {
                self.index
                    .insert(location.object_id, Slot::Ready(*location));
            }
        }
    }
    fn checked<T>(&mut self, result: StorageResult<T>) -> StorageResult<T> {
        if result.is_err() {
            self.reindex();
        }
        result
    }
    pub(crate) fn seal(
        &mut self,
        lane: PackLane,
        codec: &mut CompressionWorkspace,
        next: &mut i64,
        end: i64,
    ) -> StorageResult<()> {
        let sealed = self.seal_lane(lane, codec, next, end);
        self.checked(sealed)
    }
    fn seal_lane(
        &mut self,
        lane: PackLane,
        codec: &mut CompressionWorkspace,
        next: &mut i64,
        end: i64,
    ) -> StorageResult<()> {
        if self.groups[lane.index()].records.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.groups[lane.index()]);
        let started = std::time::Instant::now();
        let group = build_group(lane, &pending.records, Some(codec));
        self.group_ns += started.elapsed().as_nanos() as u64;
        let group = group?;
        let bytes = group.body_size(lane)?;
        let rows = pending.members.len();
        let queueable = matches!(
            lane,
            PackLane::Ordinary | PackLane::Chunk | PackLane::WholeFile
        ) && bytes <= PACK_LIMIT
            && rows <= PACK_QUEUE_ROW_LIMIT;
        // Independent lanes share the original single queue's byte/row budget.
        // Charge each live lane's framing too; a lane switch need not seal the
        // preceding partially filled pack or allocate a larger buffering window.
        let charged: usize = self
            .queued
            .iter()
            .filter_map(|queue| {
                queue
                    .lane
                    .map(|lane| queue.bytes + layout::body_area_offset(lane))
            })
            .sum();
        let framing = if self.queued[lane.index()].lane.is_none() {
            layout::body_area_offset(lane)
        } else {
            0
        };
        let queued_rows: usize = self.queued.iter().map(|queue| queue.rows).sum();
        if !queueable
            || charged.saturating_add(bytes).saturating_add(framing) > PACK_LIMIT
            || queued_rows.saturating_add(rows) > PACK_QUEUE_ROW_LIMIT
        {
            self.flush(next, end)?;
        }
        for member in &pending.members {
            self.index.insert(
                member.id,
                Slot::Pending {
                    lane,
                    queued: true,
                    length: member.length,
                },
            );
        }
        let queue = &mut self.queued[lane.index()];
        queue.lane = Some(lane);
        queue.bytes += bytes;
        queue.rows += rows;
        queue.groups.push(Framed {
            group,
            members: pending.members,
        });
        if !queueable {
            self.flush(next, end)?;
        }
        Ok(())
    }
    /// The lanes holding one of `ids` in their open group (`queued` false)
    /// or their queue (`queued` true). Sealing or flushing one lane moves no
    /// other lane's members, so the answer stays right lane after lane.
    fn lanes(&self, ids: &[ObjectId], queued: bool) -> [bool; 4] {
        let mut lanes = [false; 4];
        self.lookups.set(self.lookups.get() + 1);
        self.steps.set(self.steps.get() + ids.len() as u64);
        for id in ids {
            if let Some(Slot::Pending {
                lane, queued: q, ..
            }) = self.index.get(id)
            {
                if *q == queued {
                    lanes[lane.index()] = true;
                }
            }
        }
        lanes
    }
    pub(crate) fn seal_pending(
        &mut self,
        ids: &[ObjectId],
        codec: &mut CompressionWorkspace,
        next: &mut i64,
        end: i64,
    ) -> StorageResult<usize> {
        let mut forced = 0;
        let open = self.lanes(ids, false);
        for lane in PackLane::ALL {
            if open[lane.index()] {
                self.seal(lane, codec, next, end)?;
                forced += 1;
            }
        }
        self.flush_if_contains(ids, next, end)?;
        Ok(forced)
    }
    pub(crate) fn flush_if_contains(
        &mut self,
        ids: &[ObjectId],
        next: &mut i64,
        end: i64,
    ) -> StorageResult<()> {
        let queued = self.lanes(ids, true);
        for lane in PackLane::ALL {
            if queued[lane.index()] {
                let flushed = self.flush_lane(lane, next, end);
                self.checked(flushed)?;
            }
        }
        Ok(())
    }
    pub(crate) fn flush(&mut self, next: &mut i64, end: i64) -> StorageResult<()> {
        for lane in PackLane::ALL {
            let flushed = self.flush_lane(lane, next, end);
            self.checked(flushed)?;
        }
        Ok(())
    }
    pub(crate) fn finish_pack_bound(&self) -> usize {
        self.groups
            .iter()
            .filter(|group| !group.records.is_empty())
            .count()
            + self
                .queued
                .iter()
                // Live queues share PACK_LIMIT bytes including each lane's
                // directory. Every directory-sized subset therefore fits the
                // byte bound; only the fixed group-count limit splits it.
                // Unsealed groups can still force a flush, so retain one ID
                // per nonempty unsealed group above this queued-pack bound.
                .map(|queue| {
                    queue.lane.map_or(0, |lane| {
                        queue.groups.len().div_ceil(lane.group_count_limit())
                    })
                })
                .sum::<usize>()
    }
    fn flush_lane(&mut self, lane: PackLane, next: &mut i64, end: i64) -> StorageResult<()> {
        let queue = std::mem::take(&mut self.queued[lane.index()]);
        if queue.lane.is_none() {
            return Ok(());
        }
        let mut groups = Vec::new();
        let mut members = Vec::new();
        let mut length = layout::body_area_offset(lane);
        for framed in queue.groups {
            if !groups.is_empty()
                && !layout::append_fits(lane, length, groups.len(), &framed.group)?
            {
                self.place(
                    lane,
                    std::mem::take(&mut groups),
                    std::mem::take(&mut members),
                    next,
                    end,
                )?;
                length = layout::body_area_offset(lane);
            }
            length += framed.group.body_size(lane)?;
            groups.push(framed.group);
            members.push(framed.members);
        }
        self.place(lane, groups, members, next, end)
    }
    fn place(
        &mut self,
        lane: PackLane,
        groups: Vec<EncodedGroup>,
        member_groups: Vec<Vec<Member>>,
        next: &mut i64,
        end: i64,
    ) -> StorageResult<()> {
        if *next <= 0 || *next >= end {
            return Err(StorageError::Integrity("pack reservation exhausted"));
        }
        let pack_id = *next;
        *next = next
            .checked_add(1)
            .ok_or(StorageError::Integrity("pack id overflow"))?;
        let body = assemble_consuming(lane, groups)?;
        // The one SHA-256 of these bytes; Persistence trusts it.
        let pack = PublishedPack::seal(
            pack_id,
            PackDomain::for_lane(lane),
            std::sync::Arc::new(body),
        );
        let mut members = Vec::new();
        for (group_number, group) in member_groups.into_iter().enumerate() {
            for (record_number, member) in group.into_iter().enumerate() {
                let location = ObjectLocation {
                    object_id: member.id,
                    role: member.role,
                    canonical_length: member.length,
                    pack_id,
                    group_number,
                    record_number,
                    base: member.base,
                };
                self.index.insert(member.id, Slot::Ready(location));
                members.push((location, member));
            }
        }
        self.packs.insert(pack_id, self.ready.len());
        self.ready.push(Sealed { pack, members });
        Ok(())
    }
}
