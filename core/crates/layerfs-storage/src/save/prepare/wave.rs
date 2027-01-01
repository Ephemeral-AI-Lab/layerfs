//! Membership, exact reuse and one preparation wave.
use super::{super::state::State, source::WaveSource};
use crate::{
    encoding::{
        delta::read::{BodyCaches, Resolver},
        limits,
        pool::program_page::is_program_role,
    },
    error::{StorageError, StorageResult},
    location::{ObjectLocation, Source},
    policy::READ_OBJECT_LIMIT,
    save::select::counters::LocateSite,
};
use layerfs_content::{FinalizedObject, ObjectId, ObjectRole};
use std::collections::{BTreeMap, BTreeSet};
impl State<'_> {
    pub(crate) fn reserve_packs(&mut self, required: usize) -> StorageResult<()> {
        if required as i64 <= self.pack_end.saturating_sub(self.next_pack) {
            return Ok(());
        }
        let _work = self.storage.work.span(super::super::Stage::PackReserve);
        self.storage.source.note(|c| {
            c.reserve += 1;
            c.reservation_refills += 1;
        });
        let count = required.max(self.storage.reservations.packs);
        let reserved = self.storage.source.metadata.reserve(crate::port::Reserve {
            packs: count,
            ordinals: 0,
        });
        let reserved = self.written(reserved)?;
        if reserved.first_pack_id <= 0 {
            return Err(StorageError::Integrity("pack reservation"));
        }
        self.next_pack = reserved.first_pack_id;
        self.pack_end = self
            .next_pack
            .checked_add(
                i64::try_from(count)
                    .map_err(|_| StorageError::Integrity("pack allocation count"))?,
            )
            .ok_or(StorageError::Integrity("pack allocation overflow"))?;
        Ok(())
    }
    pub(crate) fn wave(&mut self, objects: Vec<FinalizedObject>) -> StorageResult<()> {
        if objects.is_empty() {
            return Ok(());
        }
        self.prepare(objects)?;
        self.publish_wave()
    }

    /// Publishes ready packs and the bases needed to place held objects.
    pub(crate) fn publish_wave(&mut self) -> StorageResult<()> {
        let flush = self.storage.work.span(super::super::Stage::Flush);
        // Keep the existing bounded partial queues until pressure, dependency
        // closure or finish requires them. Ready packs still publish this wave,
        // with the bases the held objects wait for (#810).
        self.seal_deferred_bases()?;
        self.flush_signatures()?;
        drop(flush);
        self.register_ready(false)?;
        // A captured wave is only sent above. Held objects are selected
        // against the representation of their bases this Save sent, and
        // checked before they are sent themselves (`publish/unsettled.rs`).
        self.readmit_deferred()
    }
    /// Seals the lanes that hold the bases of the held objects, so the next
    /// publication publishes them (`save/deferred.rs`).
    fn seal_deferred_bases(&mut self) -> StorageResult<()> {
        if self.deferred.is_empty() {
            return Ok(());
        }
        let bases = self.deferred.bases();
        let required = self.packer.finish_pack_bound();
        self.reserve_packs(required)?;
        self.packer.seal_pending(
            &bases,
            &mut self.compression,
            &mut self.next_pack,
            self.pack_end,
        )?;
        Ok(())
    }
    /// Selects every held object, once a publication carried its base:
    /// located together first, then each admitted as `admit` would.
    fn readmit_deferred(&mut self) -> StorageResult<()> {
        if self.deferred.is_empty() {
            return Ok(());
        }
        let held = self.deferred.take();
        let ids: BTreeSet<ObjectId> = held
            .iter()
            .flat_map(|(object, base)| [object.id(), *base])
            .collect();
        let ids: Vec<ObjectId> = ids.into_iter().collect();
        {
            let storage = self.storage;
            let _site = storage.source.locate_site(LocateSite::Readmit);
            for slice in ids.chunks(READ_OBJECT_LIMIT / 2) {
                self.storage.source.locate(slice)?;
            }
        }
        for (object, base) in &held {
            self.place(object, Some(*base))?;
        }
        Ok(())
    }
    /// One wave's membership, exact reuse and selection, without publishing
    /// it: `Save::finish` publishes its last wave with the sealed tail, in
    /// one publication rather than two (#768).
    pub(crate) fn prepare(&mut self, objects: Vec<FinalizedObject>) -> StorageResult<()> {
        if objects.is_empty() {
            return Ok(());
        }
        // Shared with the encode workers, which may still hold a slice of
        // it after admission leaves (`ahead.rs`).
        let objects: std::sync::Arc<[FinalizedObject]> = objects.into();
        self.storage.source.begin_demand(false);
        let mut prepared = BTreeMap::<ObjectId, usize>::new();
        let mut start = 0;
        while start < objects.len() {
            // Membership is located a slice at a time, each slice's ids within
            // the locator cache, so admission still finds every reference
            // located: a wave of mapping pages can name far more payloads than
            // the cache holds, and one demand for all of them would evict most
            // before their pages are admitted, each then located alone.
            let membership = self.storage.work.span(super::super::Stage::Membership);
            let (end, ids) = demand(&objects, start, &self.wanted(&objects[start..]));
            // The slice is cut as before; the ids this Save holds itself are
            // answered from memory, not located (#414).
            let named = ids.len();
            let ids: Vec<ObjectId> = ids
                .into_iter()
                .filter(|id| !self.packer.holds(*id) && !self.deferred.holds(*id))
                .collect();
            self.profile.index.membership_own += (named - ids.len()) as u64;
            self.profile.index.membership_located += ids.len() as u64;
            self.locate_members(&ids)?;
            drop(membership);
            // Exact reuse and representation selection walk and authenticate
            // their own required chains. Consume those inputs with the object
            // demand: a wave-wide physical prewalk can exceed retention and
            // evict them before admission, or acquire candidates selection
            // never needs. When the provider batches chains (#758), the
            // objects are admitted a page at a time: one group read holds
            // their bases' chains, consumed before the next.
            // Workers encode the slice's FULL records while it is admitted
            // (`ahead.rs`), and try its next chunks against their bases
            // (`trials.rs`).
            let admitted = self.with_encode_ahead(&objects, start..end, |state| {
                let mut index = start;
                while index < end {
                    let admission = state.storage.work.span(super::super::Stage::Admission);
                    let bases = state.wanted_bases(&objects[index..end]);
                    let source = &state.storage.source;
                    let next = match source.page_ahead(&bases, &mut state.packs)? {
                        0 => end,
                        covered => index + covered,
                    };
                    let mut page = &bases[..next - index];
                    state.locate_bases(&objects[index..next], page)?;
                    while index < next {
                        state.read_base_groups(page)?;
                        state.prepare_bases(&objects[index..next], page)?;
                        state.prepare_trials(&objects, index, page)?;
                        let losing = state.losing.file_keeps_losing();
                        state.admit(&objects, index, &mut prepared)?;
                        // Selection read bases into the chain memo.
                        state.resolved.trim(state.pool.memo_bytes());
                        let file_ended = objects[index].role() == ObjectRole::FileState;
                        index += 1;
                        page = &page[1..];
                        if losing != state.losing.file_keeps_losing() && !file_ended {
                            // The file began to lose or to win: the bases
                            // wanted from here on are others.
                            if losing {
                                let wanted = state.wanted(&objects[index..end]);
                                let bases = predecessors(&objects[index..end], &wanted);
                                state.locate_members(&bases.collect::<Vec<_>>())?;
                            }
                            break;
                        }
                    }
                    state.fail_ahead()?;
                    let unused = state.trials.restart(index, state.ahead.as_deref());
                    state.profile.index.trials_unused += unused;
                    drop(admission);
                }
                Ok(())
            });
            // However the slice ended: its page is read for no other.
            self.storage.source.drop_page_ahead();
            admitted?;
            start = end;
        }
        Ok(())
    }
    /// Locates ids a wave names, together.
    fn locate_members(&self, ids: &[ObjectId]) -> StorageResult<()> {
        let source = &self.storage.source;
        let _site = source.locate_site(LocateSite::Membership);
        source.locate(ids)
    }
    /// Which of `objects`, admitted next, are to have their bases located and
    /// read: not one that is stored itself (an exact reuse reads none), as far
    /// as it was located, nor a chunk whose offer the losing memo is to skip.
    fn wanted(&self, objects: &[FinalizedObject]) -> Vec<bool> {
        let fetch = &self.storage.source;
        let mut forecast = self.losing.forecast();
        let wanted = objects.iter().map(|object| {
            if object.role() == ObjectRole::FileState {
                forecast.end_file();
            }
            let offered = object.predecessors().ids().next().is_some()
                && fetch.located(std::iter::once(object.id())).is_empty();
            offered && (object.role() != ObjectRole::Chunk || forecast.tries())
        });
        wanted.collect()
    }
    /// The stored bases, none of them private to the Save, of each of
    /// `objects` that wants them (`Self::wanted`).
    fn wanted_bases(&self, objects: &[FinalizedObject]) -> Vec<Vec<ObjectLocation>> {
        let fetch = &self.storage.source;
        let bases = objects.iter().zip(self.wanted(objects));
        bases
            .map(|(object, wanted)| match wanted {
                true => {
                    let ids = object.predecessors().ids();
                    fetch.located(ids.filter(|id| self.packer.location(*id).is_none()))
                }
                false => Vec::new(),
            })
            .collect()
    }
    /// Before the object of `bases[0]` is admitted: when its payload base is
    /// not held yet, reads the groups that it and the objects after it name in
    /// that base's pack, in one read. The edits of a file name its chunks in
    /// the order the packs hold them, and a read of one group walks the pack's
    /// stored bytes from the start.
    pub(super) fn read_base_groups(&mut self, bases: &[Vec<ObjectLocation>]) -> StorageResult<()> {
        let payload = |bases: &Vec<ObjectLocation>| {
            let base = bases.first().copied()?;
            matches!(base.role, ObjectRole::Chunk | ObjectRole::WholeFile).then_some(base)
        };
        let Some(first) = bases.first().and_then(payload) else {
            return Ok(());
        };
        if self.packs.held(first.pack_id, first.group_number).is_some() {
            return Ok(());
        }
        let groups: BTreeSet<usize> = bases
            .iter()
            .filter_map(payload)
            .filter(|base| base.pack_id == first.pack_id)
            .map(|base| base.group_number)
            .collect();
        if groups.len() < 2 {
            return Ok(());
        }
        let view = WaveSource {
            fetch: &self.storage.source,
            packer: &self.packer,
            signatures: &self.signatures,
            values: &self.values,
        };
        let groups: Vec<usize> = groups.into_iter().collect();
        self.packs.acquire_groups(&view, first.pack_id, &groups)?;
        Ok(())
    }
    /// Admits `objects[index]`: a duplicate in the wave, an exact reuse or a
    /// new object offered for selection.
    fn admit(
        &mut self,
        objects: &[FinalizedObject],
        index: usize,
        prepared: &mut BTreeMap<ObjectId, usize>,
    ) -> StorageResult<()> {
        let object = &objects[index];
        if let Some(prior) = prepared.get(&object.id()).copied() {
            if objects[prior].canonical() != object.canonical()
                || objects[prior].role() != object.role()
            {
                return Err(StorageError::Collision(object.id()));
            }
            self.outcome.reused += 1;
            return Ok(());
        }
        prepared.insert(object.id(), index);
        // A held object is this Save's, as a pending one is (#810).
        if let Some(held) = self.deferred.canonical(object.id()) {
            if held != object.canonical() {
                return Err(StorageError::Collision(object.id()));
            }
            self.outcome.reused += 1;
            return Ok(());
        }
        // Keep the allocation block, but check the operation that can consume
        // IDs rather than replacing a tail for an entire hypothetical wave.
        self.place(object, None)
    }
    /// Places `object`, not seen before in its wave: an exact reuse, or a new
    /// object offered for selection (with `base`, a held one: `offer`).
    fn place(&mut self, object: &FinalizedObject, base: Option<ObjectId>) -> StorageResult<()> {
        if self.packer.pending(object.id()) {
            let required = self.packer.finish_pack_bound();
            self.reserve_packs(required)?;
            self.packer.seal_pending(
                &[object.id()],
                &mut self.compression,
                &mut self.next_pack,
                self.pack_end,
            )?;
        }
        let view = WaveSource {
            fetch: &self.storage.source,
            packer: &self.packer,
            signatures: &self.signatures,
            values: &self.values,
        };
        let reused = {
            let storage = self.storage;
            let _site = storage.source.locate_site(LocateSite::Admission);
            view.location(object.id(), i64::MAX)?
        };
        if let Some(location) = reused {
            // Exact reuse trusts the content address (owner, 2026-10-19;
            // #352 record 034 A-1): the id is the hash of the canonical
            // bytes, so a stored object with this id, role and length is
            // not read back. A role or length mismatch is still refused
            // here. A corrupt stored copy fails later, at its first read,
            // where every read authenticates bytes against the id.
            if location.role != object.role() || location.canonical_length != object.canonical_len()
            {
                return Err(StorageError::Collision(object.id()));
            }
            if let Some(tracker) = self.retention.as_deref_mut() {
                tracker.note_emitted(object.role(), object.references());
            }
            self.outcome.reused += 1;
        } else {
            // A held root has no pack yet. Place it before admitting a
            // dependent or selecting against it as a declared predecessor.
            if !self.deferred.is_empty()
                && object
                    .references()
                    .iter()
                    .copied()
                    .chain(object.predecessors().ids())
                    .any(|id| self.deferred.holds(id))
            {
                self.publish_wave()?;
            }
            // One new object group plus every currently unfinished group/queue.
            let required = self.packer.finish_pack_bound() + 1;
            self.reserve_packs(required)?;
            self.offer(object, base)?;
        }
        Ok(())
    }
    /// Locates the chains selection may walk for `objects`, below each stored
    /// base that came with a list, in one call (#758). A list says where a
    /// base was when it was made, not which record of it is stored: another
    /// writer's can be, with a chain of its own (#1439). So the bytes at those
    /// places, which the page has read, only name the ids; the places the
    /// walks use are the rows'. A list that leads elsewhere costs its walk a
    /// locate per level, as a base without one does.
    fn locate_bases(
        &mut self,
        objects: &[FinalizedObject],
        bases: &[Vec<ObjectLocation>],
    ) -> StorageResult<()> {
        let fetch = &self.storage.source;
        let mut seen = BTreeSet::new();
        let chained: Vec<ObjectLocation> = objects
            .iter()
            .zip(bases)
            .filter_map(|(object, stored)| self.walked_base(object, stored))
            .filter(|base| seen.insert(base.object_id))
            .collect();
        let ids = fetch.chain_ids(&chained, &self.packs, &self.groups, &mut self.decode);
        match ids.is_empty() {
            true => Ok(()),
            false => fetch.locate(&ids),
        }
    }
    /// The stored base whose chain selection may walk for `object`, among
    /// `stored` (its stored predecessors, none private, in order). Wider than
    /// selection: `object` may still turn out private to this Save or repeated
    /// in the wave (never selected), and an ordinary role whose selection walks
    /// no base has one too. A program page's is its first advisory predecessor
    /// when stored with the page's role (`encoding::delta::program_page`); any
    /// other object's is its first stored predecessor that this Save does not
    /// hold, of an ordinary role, unless the Save already knows its depth. An
    /// inode leaf is none: its chain is located with the other leaves'
    /// (`prepare_bases`).
    fn walked_base(
        &self,
        object: &FinalizedObject,
        stored: &[ObjectLocation],
    ) -> Option<ObjectLocation> {
        // Another writer's record of an object that waits here is no base, and a
        // stale hint would have it looked up again, as this Save's.
        let mut bases = stored.iter().copied();
        let base = bases.find(|base| !self.packer.holds(base.object_id))?;
        if is_program_role(object.role()) {
            let first = object.predecessors().ids().next()?;
            return (base.object_id == first && base.role == object.role()).then_some(base);
        }
        (base.role != ObjectRole::InodeLeaf
            && !is_program_role(base.role)
            && !self.depths.knows(base.object_id))
        .then_some(base)
    }
    pub(crate) fn flush_signatures(&mut self) -> StorageResult<()> {
        let view = WaveSource {
            fetch: &self.storage.source,
            packer: &self.packer,
            signatures: &self.signatures,
            values: &self.values,
        };
        self.candidates.flush(&view)?;
        Ok(())
    }
    /// Before `objects[0]` is admitted: when it is an inode leaf whose stored
    /// base (`bases[0]`, its located predecessors) is not rebuilt ahead yet,
    /// rebuilds ahead the stored bases of it and of the inode leaves after it
    /// in `objects`, with their values in one lookup a window at a time
    /// ([`Self::prepare_leaves`]): selection (`pooled_bases`) then reads each
    /// base without a lookup of its own (#810 F4). Reads only; selection reads
    /// and checks the same bytes either way.
    fn prepare_bases(
        &mut self,
        objects: &[FinalizedObject],
        bases: &[Vec<ObjectLocation>],
    ) -> StorageResult<()> {
        let leaf = |object: &FinalizedObject| object.role() == ObjectRole::InodeLeaf;
        match (
            objects.first(),
            bases.first().and_then(|bases| bases.first()),
        ) {
            (Some(object), Some(base))
                if leaf(object) && !self.pool.is_prepared(&base.object_id) =>
            {
                let ahead: Vec<ObjectId> = objects
                    .iter()
                    .zip(bases)
                    .filter(|(object, _)| leaf(object))
                    .flat_map(|(_, bases)| bases.iter().map(|base| base.object_id))
                    .collect();
                self.prepare_leaves(&ahead, false)
            }
            _ => Ok(()),
        }
    }
    /// Before `ids` are read: rebuilds ahead the pooled inode leaves among
    /// them (when `resolving` their canonical bytes, those this Save has not
    /// resolved yet; selection reads the pooled bodies, which that cache does
    /// not keep) and looks up their stored values together, a bounded window at a time
    /// (`PoolReader::prepare_leaves`, as a Store reader's demand does, #95):
    /// one value lookup per window instead of one per leaf (#810 F4). Each
    /// leaf's own resolution still authenticates it.
    pub(super) fn prepare_leaves(
        &mut self,
        ids: &[ObjectId],
        resolving: bool,
    ) -> StorageResult<()> {
        let view = WaveSource {
            fetch: &self.storage.source,
            packer: &self.packer,
            signatures: &self.signatures,
            values: &self.values,
        };
        let mut leaves = Vec::new();
        for id in ids {
            if resolving && self.resolved.holds(*id) {
                continue;
            }
            // Only where it is known already: sealed here, or located in the
            // Store. A pending object is not looked up, so preparing asks
            // the Store nothing the demand itself would not.
            if let Some(location) = self.leaf_location(*id) {
                if !leaves.contains(&location) {
                    leaves.push(location);
                }
            }
        }
        if leaves.len() < 2 {
            return Ok(());
        }
        // A Save read has already located its stored chains in read_inner.
        // For selection, group the stored leaf bases here: a chain too long
        // for it is no failure, and no base either.
        if !resolving {
            let stored: Vec<ObjectLocation> = leaves
                .iter()
                .filter(|leaf| self.packer.location(leaf.object_id).is_none())
                .copied()
                .collect();
            if stored.len() > 1 {
                limits::within(crate::read::prefetch_chains(
                    &self.storage.source,
                    &stored,
                    &mut self.packs,
                    &mut self.decode,
                    &mut self.groups,
                ))?;
            }
        }
        let capacities = self.storage.capacities();
        self.pool.prepare_leaves(
            &view,
            &capacities,
            i64::MAX,
            &mut self.decode,
            &leaves,
            !resolving,
            Some(crate::encoding::pool::read::PooledCaches {
                encoded: &mut self.packs,
                decoded: &mut self.groups,
            }),
        )
    }
    fn leaf_location(&self, id: ObjectId) -> Option<ObjectLocation> {
        self.packer
            .location(id)
            .or_else(|| self.storage.source.located(std::iter::once(id)).pop())
            .filter(|location| location.role == ObjectRole::InodeLeaf)
    }

    /// Prepares the next value window as its first unresolved leaf is read.
    pub(crate) fn resolve_demand(
        &mut self,
        id: ObjectId,
        remaining: &[ObjectId],
    ) -> StorageResult<Vec<u8>> {
        if !self.resolved.holds(id)
            && !self.pool.is_prepared(&id)
            && self.leaf_location(id).is_some()
        {
            self.prepare_leaves(remaining, true)?;
        }
        self.resolve(id)
    }

    pub(crate) fn resolve(&mut self, id: ObjectId) -> StorageResult<Vec<u8>> {
        if let Some(value) = self.resolved.get(id) {
            return Ok(value);
        }
        let view = WaveSource {
            fetch: &self.storage.source,
            packer: &self.packer,
            signatures: &self.signatures,
            values: &self.values,
        };
        let capacities = self.storage.capacities();
        let value = Resolver::new(
            &view,
            i64::MAX,
            &capacities,
            BodyCaches {
                packs: &mut self.packs,
                pool: &mut self.pool,
            },
            &mut self.groups,
            &mut self.decode,
            &mut self.chain,
        )
        .resolve(id)
        .map(|v| v.0)?;
        let stored = view.settled(id);
        let lent = self.pool.memo_bytes();
        self.resolved.keep(id, &value, lent, stored);
        Ok(value)
    }
}

/// The predecessors of the `objects` that are `wanted`.
fn predecessors<'a>(
    objects: &'a [FinalizedObject],
    wanted: &'a [bool],
) -> impl Iterator<Item = ObjectId> + 'a {
    let objects = objects.iter().zip(wanted);
    let wanted = objects.filter_map(|(object, wanted)| wanted.then_some(object));
    wanted.flat_map(|object| object.predecessors().ids())
}

/// The end of the slice of `objects` from `start` whose ids, direct
/// references and `wanted` predecessors fit the locator cache together, and
/// those ids sorted. A slice holds at least one object, however many ids it
/// names. `wanted` begins with the object at `start`.
fn demand(objects: &[FinalizedObject], start: usize, wanted: &[bool]) -> (usize, Vec<ObjectId>) {
    let mut ids = BTreeSet::new();
    let mut end = start;
    for (at, object) in objects[start..].iter().enumerate() {
        let named = || {
            std::iter::once(object.id())
                .chain(object.references().iter().copied())
                .chain(predecessors(&objects[end..=end], &wanted[at..=at]))
        };
        let added = named().filter(|id| !ids.contains(id)).count();
        if end > start && ids.len() + added > READ_OBJECT_LIMIT {
            break;
        }
        ids.extend(named());
        end += 1;
    }
    (end, ids.into_iter().collect())
}
