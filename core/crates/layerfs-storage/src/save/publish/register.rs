//! Reference closure, acknowledged upload and bounded atomic registration.
use super::super::state::State;
use crate::{
    error::{StorageError, StorageResult},
    location::{ObjectLocation, Source},
    policy::{BATCH_OBJECT_LIMIT, READ_OBJECT_LIMIT},
    port::{BasePlace, PackPersistence, PersistenceError, Publication, Published, PublishedPack},
    save::select::counters::LocateSite,
};
use layerfs_content::ObjectId;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Captured publications a Save keeps in flight at once, each on a
/// publication peer of its own (#342): four connections reached the
/// measured upload ceiling of the Store path (129 MB/s; eight, 131 MB/s).
/// The PostgreSQL Store caps a writer session's publication peers at the
/// same four (`PUBLICATION_PEERS`), for all its Saves together: past them a
/// Save publishes on the writer.
pub(crate) const IN_FLIGHT: usize = 4;

impl State<'_> {
    fn pack_cost(&self, pack: &PublishedPack) -> StorageResult<(usize, u64)> {
        let cost = self.storage.source.metadata.publication_pack_cost(pack)?;
        let body = pack.body().len() as u64;
        if cost.0 == 0
            || cost.0 > crate::policy::GROUP_COUNT_LIMIT + 1
            || cost.1 < body
            || cost.1 > body + 56 + 32 * crate::policy::GROUP_COUNT_LIMIT as u64
        {
            return Err(StorageError::Integrity("publication pack cost"));
        }
        Ok(cost)
    }
    /// Registers every ready pack. With `hold`, the last batch is not
    /// published: it is returned, and its locations, metadata bodies and
    /// values are kept as published ones are, so this handle's reads see
    /// them while its caller carries the batch in a transaction of its own
    /// ([`super::PreparedTail`], #768). An empty last batch is not held.
    pub(crate) fn register_ready(&mut self, hold: bool) -> StorageResult<Option<Held>> {
        let _work = self.storage.work.span(super::super::Stage::Publication);
        let storage = self.storage;
        let _site = storage.source.locate_site(LocateSite::Register);
        // Every reference to an unframed member forces its owning lane to seal.
        // Repeating this bounded closure walk discovers prerequisites of those seals;
        // it never repeats an engine operation. A pass leaves none of the ids
        // it names pending, so the next looks only at the packs it sealed.
        let mut walked = 0;
        // A record stored again on the way out (`settle_bases`) sealed one
        // more pack: its members' references are looked at too.
        loop {
            let needed: Vec<_> = self.packer.ready()[walked..]
                .iter()
                .flat_map(|p| &p.members)
                .flat_map(|(_, m)| m.references.iter().copied())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let before = self.packer.ready().len();
            walked = before;
            let forced = self.packer.seal_pending(
                &needed,
                &mut self.compression,
                &mut self.next_pack,
                self.pack_end,
            )?;
            self.storage
                .source
                .note(|c| c.forced_seals += forced as u64);
            if self.packer.ready().len() == before && !self.settle_bases()? {
                break;
            }
        }
        self.read_back()?;
        // Sealed packs own the reference lists until registration. Only
        // the location, base and depth need to travel with a publication.
        let wave = || self.packer.ready().iter().flat_map(|p| &p.members);
        let members: Members = wave()
            .map(|(l, m)| (l.object_id, (*l, m.measured, m.depth)))
            .collect();
        let mut external: Vec<_> = wave()
            .flat_map(|(_, m)| m.references.iter().copied())
            .filter(|id| !members.contains_key(id))
            .collect();
        external.sort_unstable();
        external.dedup();
        // Located and checked a cache's worth at a time, so each check finds
        // its id still located rather than locating it alone again.
        for slice in external.chunks(READ_OBJECT_LIMIT) {
            self.storage.source.locate(slice)?;
            for id in slice.iter().copied() {
                if self.storage.source.location(id, i64::MAX)?.is_none() {
                    let parent = wave()
                        .filter(|(_, m)| m.references.contains(&id))
                        .map(|(l, _)| l.object_id)
                        .min()
                        .ok_or(StorageError::Integrity("closure parent"))?;
                    return Err(StorageError::MissingDependency {
                        object: parent,
                        reference: id,
                    });
                }
            }
        }
        let mut counts = BTreeMap::new();
        let mut dependents = BTreeMap::<ObjectId, Vec<ObjectId>>::new();
        let mut frontier = BTreeSet::new();
        for (location, member) in wave() {
            let id = location.object_id;
            let mut count = 0usize;
            for reference in &member.references {
                if members.contains_key(reference) {
                    dependents.entry(*reference).or_default().push(id);
                    count += 1;
                }
            }
            if count == 0 {
                frontier.insert(id);
            } else {
                counts.insert(id, count);
            }
        }
        let mut order = Vec::with_capacity(members.len());
        while let Some(id) = frontier.pop_first() {
            order.push(id);
            if let Some(children) = dependents.remove(&id) {
                for child in children {
                    let count = counts
                        .get_mut(&child)
                        .ok_or(StorageError::Integrity("closure count"))?;
                    *count -= 1;
                    if *count == 0 {
                        frontier.insert(child);
                    }
                }
            }
        }
        if order.len() != members.len() {
            return Err(StorageError::Integrity("registration reference cycle"));
        }
        // A pack and its ring rows can land in different batches. Each flight
        // needs the whole wave's map when it settles.
        let members = Arc::new(members);
        let limits = self.storage.capacities();
        let mut batch = Publication::default();
        let mut canonical_bytes = 0_u64;
        let mut physical_bytes = 0_u64;
        let mut pack_rows = 0usize;
        let mut packs = BTreeSet::new();
        // Every value this Save assigned so far is published before any leaf
        // that may name it: in this batch or in one acknowledged before it.
        for (ordinal, value) in std::mem::take(&mut self.values) {
            if batch.inode_values.len() + 1 > limits.transaction_rows as usize {
                self.acknowledge(&mut batch, &members)?;
                batch = Publication::default();
            }
            batch
                .inode_values
                .push(crate::location::InodeValueRow { ordinal, value });
        }
        for id in order {
            let (location, measured, depth) = &members[&id];
            let sealed = self
                .packer
                .sealed(location.pack_id)
                .ok_or(StorageError::Integrity("registered pack missing"))?;
            let added_pack = !packs.contains(&location.pack_id);
            let (added_rows, body_bytes) = if added_pack {
                self.pack_cost(&sealed.pack)?
            } else {
                (0, 0)
            };
            let canonical_cost = location.canonical_length as u64;
            // Values alone can fill a batch: finish publishes its last wave's
            // values with the sealed tail (#768).
            if (!batch.objects.is_empty()
                || !batch.packs.is_empty()
                || !batch.inode_values.is_empty())
                && (canonical_bytes.saturating_add(canonical_cost) > limits.transaction_bytes
                    || physical_bytes.saturating_add(body_bytes)
                        > limits.transaction_physical_bytes
                    || batch.objects.len() + pack_rows + batch.inode_values.len() + added_rows + 1
                        > limits.transaction_rows as usize)
            {
                self.acknowledge(&mut batch, &members)?;
                batch = Publication::default();
                canonical_bytes = 0;
                physical_bytes = 0;
                pack_rows = 0;
            }
            if added_pack {
                let sealed = self
                    .packer
                    .sealed(location.pack_id)
                    .ok_or(StorageError::Integrity("registered pack missing"))?;
                batch.packs.push(sealed.pack.clone());
                packs.insert(location.pack_id);
                pack_rows += added_rows;
            }
            canonical_bytes += canonical_cost;
            physical_bytes += body_bytes;
            batch.objects.push(*location);
            batch.bases.push(*measured);
            batch.depths.push(*depth);
        }
        // A ring row a wave in flight carries commits with that wave (or the
        // Save fails with it): it is not sent again.
        let flying: BTreeSet<(usize, u64)> = self
            .in_flight
            .iter()
            .flat_map(|flight| {
                flight
                    .batch
                    .signatures
                    .iter()
                    .map(|row| (row.slot, row.stamp))
            })
            .collect();
        let pending_signatures: Vec<_> = self
            .signatures
            .borrow()
            .values()
            .copied()
            .filter(|row| !flying.contains(&(row.slot, row.stamp)))
            .collect();
        for row in pending_signatures {
            if !members.contains_key(&row.object_id) && self.packer.pending(row.object_id) {
                continue;
            }
            if !members.contains_key(&row.object_id)
                && self
                    .storage
                    .source
                    .location(row.object_id, i64::MAX)?
                    .is_none()
            {
                return Err(StorageError::Integrity("signature names absent object"));
            }
            if batch.objects.len() + pack_rows + batch.inode_values.len() + batch.signatures.len()
                >= limits.transaction_rows as usize
            {
                self.acknowledge(&mut batch, &members)?;
                batch = Publication::default();
                pack_rows = 0;
            }
            batch.signatures.push(row);
        }
        // A keeping handle keeps the first KEPT_ORDINALS unused ordinals for
        // its next Save (#768, `IdBlock`); the tail past them, or on any
        // other handle every unused ordinal, is released, which rewinds the
        // Store's counter when nothing was reserved after it.
        let keep = match self.storage.keeps_ordinals {
            true => crate::policy::KEPT_ORDINALS as u64,
            false => 0,
        };
        let kept_end = self.next_ordinal.saturating_add(keep);
        if self.finishing && kept_end < self.ordinal_end {
            // The release is a row of the publication too.
            if batch.objects.len() + pack_rows + batch.inode_values.len() + batch.signatures.len()
                >= limits.transaction_rows as usize
            {
                self.acknowledge(&mut batch, &members)?;
                batch = Publication::default();
            }
            batch.release_ordinals = Some((
                u32::try_from(kept_end)
                    .map_err(|_| StorageError::Integrity("unused ordinal tail"))?,
                usize::try_from(self.ordinal_end - kept_end)
                    .map_err(|_| StorageError::Integrity("unused ordinal count"))?,
            ));
            // Whether or not the rewind applies, only the kept prefix stays
            // this handle's: a tail that was not rewound is lost, as before.
            // Until the release is acknowledged the block still ends there.
            self.unapplied_release = batch.release_ordinals;
            self.ordinal_end = kept_end;
        }
        let mut held = None;
        if !batch.objects.is_empty()
            || !batch.signatures.is_empty()
            || !batch.packs.is_empty()
            || !batch.inode_values.is_empty()
            || batch.release_ordinals.is_some()
        {
            if hold {
                // The tail is published after every wave in flight landed.
                self.land()?;
                // Served whole to this handle's reads until it is published
                // or dropped (`read/held.rs`): the Store does not have it.
                let sealed = self
                    .packer
                    .ready()
                    .iter()
                    .map(|ready| (ready.pack.info().pack_id, ready.pack.info()))
                    .collect();
                let key = self.storage.source.hold(&batch, &sealed)?;
                held = Some(Held {
                    batch,
                    members,
                    key,
                });
            } else {
                self.acknowledge(&mut batch, &members)?;
            }
        }
        self.packer.clear_ready();
        // Ordinary dependency bodies name sealed immutable packs. Publication
        // changes locator winners, not these bytes; keep bounded bodies across
        // waves. The private pooled tail still releases its own cache on append.
        Ok(held)
    }
    pub(super) fn acknowledge(
        &mut self,
        batch: &mut Publication,
        members: &Arc<Members>,
    ) -> StorageResult<()> {
        self.acknowledge_with(batch, members, false, None)
    }
    pub(crate) fn acknowledge_with(
        &mut self,
        batch: &mut Publication,
        members: &Arc<Members>,
        captured_tail: bool,
        held: Option<u64>,
    ) -> StorageResult<()> {
        self.storage.source.note(|c| c.publish += 1);
        // A captured wave publishes on a publication peer while the Save
        // prepares the next ones, up to IN_FLIGHT at once, each its own
        // transaction (#342). Each commits only after the wave sent before
        // it committed (`publish_captured_after`), so the Store commits them
        // in this order, as one session would: every committed object's
        // references and base are committed first. The tail, an ordinal
        // release and every other Save land everything first and publish
        // here.
        if self.captured_output && !captured_tail && batch.release_ordinals.is_none() {
            while self.in_flight.len() >= IN_FLIGHT {
                self.land_oldest()?;
            }
            let slot = (0..IN_FLIGHT)
                .find(|slot| self.in_flight.iter().all(|flight| flight.slot != *slot))
                .ok_or(StorageError::Integrity("publication slot"))?;
            // This Save's own peer for the slot, opened on first use. None
            // free (another Save holds them) or none at all: publish here.
            let peer = match self.peers[slot].clone() {
                Some(peer) => Some(peer),
                None => {
                    let opened = self.storage.source.metadata.publication_peer();
                    let opened = self.written(opened)?;
                    self.peers[slot].clone_from(&opened);
                    opened
                }
            };
            if let Some(peer) = peer {
                return self.send(std::mem::take(batch), Arc::clone(members), peer, slot);
            }
        }
        self.land()?;
        let result = {
            let _work = self.storage.work.span(super::super::Stage::Metadata);
            let provider = &self.storage.source.metadata;
            if captured_tail || (self.flights && !self.captured_output) {
                provider.publish_captured_tail(batch)
            } else if self.captured_output {
                provider.publish_captured(batch)
            } else {
                provider.publish(batch)
            }
        };
        let result = self.written(result)?;
        if batch.release_ordinals.is_some() {
            self.unapplied_release = None;
        }
        self.settle(batch, members, &result.lost, held)
    }
    /// Sends `batch` on `peer` and returns at once. Until it lands, the
    /// batch is held (`read/held.rs`), so this handle's reads find its
    /// locations, bodies and values as the Store will have them.
    fn send(
        &mut self,
        batch: Publication,
        members: Arc<Members>,
        peer: Arc<dyn PackPersistence>,
        slot: usize,
    ) -> StorageResult<()> {
        let sealed = self
            .packer
            .ready()
            .iter()
            .map(|ready| (ready.pack.info().pack_id, ready.pack.info()))
            .collect();
        let key = self.storage.source.hold(&batch, &sealed)?;
        let sent = batch.clone();
        // This wave commits after the one sent before it; the next, after it.
        let (done, next) = std::sync::mpsc::channel();
        let after = self.wave_chain.replace(next);
        let reply = std::thread::Builder::new()
            .name("layerfs-save-publish".to_owned())
            .spawn(move || {
                let started = std::time::Instant::now();
                let published = peer.publish_captured_after(&sent, after);
                let wall_ns = started.elapsed().as_nanos() as u64;
                let _ = done.send(published.is_ok());
                published.map(|row| (row, wall_ns))
            });
        let reply = match reply {
            Ok(reply) => reply,
            Err(_) => {
                self.storage.source.release_held_one(key);
                return Err(StorageError::Integrity("publication thread"));
            }
        };
        self.in_flight.push_back(InFlight {
            reply: Some(reply),
            batch,
            members,
            slot,
            key,
        });
        Ok(())
    }
    /// Waits for every wave in flight, oldest first, and settles each.
    pub(crate) fn land(&mut self) -> StorageResult<()> {
        while !self.in_flight.is_empty() {
            self.land_oldest()?;
        }
        // Nothing in flight: the next wave waits for none.
        self.wave_chain = None;
        Ok(())
    }
    /// Waits for the oldest wave in flight and settles it as an
    /// acknowledged publication.
    pub(super) fn land_oldest(&mut self) -> StorageResult<()> {
        let Some(mut flight) = self.in_flight.pop_front() else {
            return Ok(());
        };
        let result = {
            let _work = self.storage.work.span(super::super::Stage::Metadata);
            flight.wait()
        };
        // A failed or uncertain flight is never counted as published. One that
        // landed is held until its own records were read (`settle`).
        let result = match result {
            Ok((row, wall_ns)) => {
                let row = self.written(Ok(row))?;
                self.profile.off_thread.publish_ns =
                    self.profile.off_thread.publish_ns.saturating_add(wall_ns);
                self.profile.off_thread.published =
                    self.profile.off_thread.published.saturating_add(1);
                row
            }
            Err(error) => {
                self.storage.source.release_held_one(flight.key);
                self.written(Err(error))?
            }
        };
        let held = Some(flight.key);
        self.settle(&flight.batch, &flight.members, &result.lost, held)
    }
    /// What an acknowledged publication of `batch` leaves: `lost` (ids a
    /// location of which was already stored) compared with the winners, the
    /// rest kept as this Save's, and the outcome counted. `held` is the key
    /// `batch` is still held under: let go once this Save's own records of
    /// the lost ids were read from it. Read later, one could be a winner on a
    /// base of this Save's, whose body may have other ordinals (#1439).
    pub(crate) fn settle(
        &mut self,
        batch: &Publication,
        members: &Members,
        lost_ids: &[ObjectId],
        held: Option<u64>,
    ) -> StorageResult<()> {
        // What was decided on a loser may still be packed (`backstop.rs`), or
        // be packed and not sent (`unsettled.rs`).
        if !lost_ids.is_empty() {
            self.storage.source.own_met.set(true);
            self.unsettled.losses += 1;
        }
        self.storage.source.note(|c| {
            c.pack_write_bytes += batch
                .packs
                .iter()
                .map(|pack| pack.body().len() as u64)
                .sum::<u64>();
            c.pooled_groups += batch.inode_values.len() as u64;
        });
        let carried: BTreeSet<ObjectId> = batch.objects.iter().map(|row| row.object_id).collect();
        let mut lost = BTreeSet::new();
        for id in lost_ids {
            if !carried.contains(id) || !lost.insert(*id) {
                if let Some(key) = held {
                    self.storage.source.release_held_one(key);
                }
                return Err(StorageError::Integrity("registration lost identities"));
            }
        }
        if !lost.is_empty() {
            let storage = self.storage;
            let _site = storage.source.locate_site(LocateSite::Lost);
            self.depths = crate::encoding::delta::select::DepthCache::new();
            // What was prepared ahead may have been judged through a copy that
            // just lost: nothing of it outlives this.
            self.profile.index.trials_unused += self.trials.forget(self.ahead.as_deref());
            // In the order this Save stored them: its own copies are read one by
            // one, each pack once.
            let mut ids: Vec<_> = lost.iter().copied().collect();
            ids.sort_unstable_by_key(|id| {
                let at = &members[id].0;
                (at.pack_id, at.group_number, at.record_number)
            });
            // This Save's own copies, while the wave that carried them is held,
            // read from their own records and not from the chain memo.
            let memo = self.pool.take_memo();
            // The values of many leaves are looked up together.
            let expected: StorageResult<Vec<_>> = (0..ids.len())
                .map(|at| {
                    let end = ids.len().min(at + BATCH_OBJECT_LIMIT);
                    self.resolve_demand(ids[at], &ids[at..end])
                })
                .collect();
            self.pool.restore_memo(memo);
            self.resolved.trim(self.pool.memo_bytes());
            // A leaf prepared ahead may stand on one of them.
            self.pool.forget_prepared();
            if let Some(key) = held {
                self.storage.source.release_held_one(key);
            }
            self.storage.source.invalidate(&ids);
            let expected = expected?;
            // The winners are read as this Save reads (#758): no chain member
            // is bound, so the Save's later walks see authoritative locators.
            // One read answers so many ids, and a publication may lose more
            // (#544). Each part is checked before the next is read, and is so
            // small that its chains, at the default depth limit of 16, about
            // fill the locator cache: past it each base is located alone.
            const PART: usize = BATCH_OBJECT_LIMIT / 2;
            for (ids, expected) in ids.chunks(PART).zip(expected.chunks(PART)) {
                let actual = {
                    let _save = self.storage.source.save_reads();
                    self.storage.reader()?.read_objects(ids)?
                };
                // Long chains may have pushed them out of the cache.
                self.storage.source.locate(ids)?;
                for ((id, expected), actual) in ids.iter().zip(expected).zip(&actual) {
                    let winner = self
                        .storage
                        .source
                        .location(*id, i64::MAX)?
                        .ok_or(StorageError::ObjectMissing(*id))?;
                    if actual != expected || winner.role != members[id].0.role {
                        return Err(StorageError::Collision(*id));
                    }
                }
            }
        }
        if let Some(key) = held {
            self.storage.source.release_held_one(key);
        }
        // The FULL files this Save admitted to the ring, and their packs:
        // those its ring rows name and, as a wave split over several
        // publications carries its rows in the last, those rows still to
        // be published name (#1382). A pack goes with its first member, so
        // its others may come in a later part: its ring members are found
        // among all of the wave's. Without them, an earlier part's FULL
        // files are located alone and their packs read back when proposed
        // as bases.
        let mut ringed = BTreeSet::new();
        let mut ring_packs = BTreeSet::new();
        {
            let pending = self.signatures.borrow();
            for row in batch.signatures.iter().chain(pending.values()) {
                let id = row.object_id;
                if carried.contains(&id) {
                    ringed.insert(id);
                }
                if let Some((location, ..)) = members.get(&id) {
                    if location.base.is_none() && !lost.contains(&id) {
                        ring_packs.insert(location.pack_id);
                    }
                }
            }
        }
        let source = &self.storage.source;
        let keep_payloads = self.captured_output && source.metadata.batched_chain_reads();
        source.published(batch, &lost, keep_payloads, &ring_packs)?;
        source.keep_ring_winners(batch, &lost, &ringed);
        counted(&mut self.outcome, batch, members, &lost);
        // A wave settles after later waves were prepared, which may have put
        // a newer row in the same slot: that one is still to be published.
        let mut signatures = self.signatures.borrow_mut();
        for row in &batch.signatures {
            if signatures
                .get(&row.slot)
                .is_some_and(|kept| kept.stamp == row.stamp)
            {
                signatures.remove(&row.slot);
            }
        }
        Ok(())
    }
}

/// Location, base place and depth (zero for a FULL record).
pub(super) type Members = BTreeMap<ObjectId, (ObjectLocation, Option<BasePlace>, u8)>;

/// A captured wave sent on the publication peer, not yet acknowledged.
pub(crate) struct InFlight {
    reply: Option<std::thread::JoinHandle<Result<(Published, u64), PersistenceError>>>,
    batch: Publication,
    members: Arc<Members>,
    /// The publication peer it was sent on, and its held key.
    slot: usize,
    pub(crate) key: u64,
}
impl InFlight {
    /// The publication's outcome; unknown if its thread ended without one.
    pub(crate) fn wait(&mut self) -> Result<(Published, u64), PersistenceError> {
        match self.reply.take().map(std::thread::JoinHandle::join) {
            Some(Ok(result)) => result,
            _ => Err(PersistenceError::Uncertain),
        }
    }
}
impl Drop for InFlight {
    /// A Save never leaves its publication running behind it.
    fn drop(&mut self) {
        let _ = self.wait();
    }
}

/// A sealed batch held from publication, and its members.
pub(crate) struct Held {
    pub(crate) batch: Publication,
    pub(crate) members: Arc<Members>,
    pub(crate) key: u64,
}

/// Adds one acknowledged publication of `batch`, `lost` reused, to `outcome`.
pub(crate) fn counted(
    outcome: &mut super::super::WriteOutcome,
    batch: &Publication,
    members: &Members,
    lost: &BTreeSet<ObjectId>,
) {
    for row in &batch.objects {
        if lost.contains(&row.object_id) {
            outcome.reused += 1;
        } else {
            outcome.inserted += 1;
            outcome.canonical_bytes += row.canonical_length as u64;
            if members
                .get(&row.object_id)
                .is_some_and(|member| member.2 > 0)
            {
                outcome.prefix_records += 1;
            } else {
                outcome.full_records += 1;
            }
        }
    }
    outcome.metadata_bytes += batch
        .packs
        .iter()
        .filter(|pack| pack.info().domain == crate::location::PackDomain::Metadata)
        .map(|pack| pack.info().length as u64)
        .sum::<u64>();
    outcome.packs += batch.packs.len() as u64;
    outcome.stored_bytes += batch
        .packs
        .iter()
        .map(|pack| pack.info().length as u64)
        .sum::<u64>();
}
