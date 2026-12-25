//! Records whose delta base is in a wave still in flight (#414).
//!
//! A captured wave is sent and not waited for. Objects selected after it may
//! take one of its objects as their delta base, judged from the record this
//! Save sent. When that object wins first-wins registration, as it does
//! unless another writer stores the same bytes at the same time, that record
//! is the stored one and nothing differs. When it loses, the dependent still
//! decodes (a base is named by the hash of its bytes, whichever record holds
//! them), but the winner's chain may be deeper or cost more, and a reader
//! refuses a chain over its budgets.
//!
//! So such a record is noted here, and before the wave that carries it is
//! sent, the waves up to its base's land. A base that lost is then checked as
//! a reader would: a dependent a reader would refuse is stored again FULL,
//! which needs no base (another base could have carried a delta still: a race
//! may store more bytes than one writer); its first record stays in its pack,
//! unnamed, as a lost object's does. So is one whose base lost to a record
//! another writer built on this very object: that writer stored the object
//! too. The direct base is enough to note: below a base another writer stored,
//! every element is read as stored (`Source::chain_base`). A base that won may
//! itself rest on one that lost, so once any object of this Save lost, the
//! reader reads every noted record before it is sent (`backstop.rs`).
//!
//! A noted record can be read, and be a base, before it is sent: once it is
//! sealed, by `Save::read_objects` and by selection. So after a wave that lost
//! something it is checked there too ([`State::check_noted`]). An open or
//! queued record has no place yet: it is no base, and a read seals it first.
//! No landing can come between that check and what it is for: a landing is
//! part of a send, after which nothing sealed is left, or it is a leaf's wait
//! (`store_first`), and a leaf's chain holds stored leaves only. A record of
//! the packer never rests on another: a base there is sent when it is chosen.
//!
//! An inode leaf is not noted: its program copies from the base's stored
//! body, whose ordinals differ from writer to writer, so where a program would
//! win its base lands first (`select/pooled.rs`).
use super::{
    super::state::State,
    backstop::{unreadable, BASE_NOT_STORED},
    seal::Member,
};
use crate::{
    encoding::{
        delta::{
            read::{BodyCaches, ChainCounters, Resolver},
            select::{prepare_full, DepthCache},
        },
        pool::PoolReader,
        GroupCache,
    },
    error::{StorageError, StorageResult},
    location::Source,
    policy::StorageCapacities,
    save::prepare::source::WaveSource,
};
use layerfs_content::ObjectId;
use std::collections::BTreeMap;

/// Unsent records by object, never more than the packer's members, and what
/// their check goes by.
#[derive(Default)]
pub(crate) struct Unsettled {
    notes: BTreeMap<ObjectId, Note>,
    /// Waves of this Save that lost an object.
    pub(super) losses: u64,
    /// `losses` and the next pack's number when the sealed records were last
    /// looked through: with both the same, none is new to a loss.
    looked: (u64, i64),
}
/// What one unsent record rests on.
struct Note {
    /// The object that was in flight when the record was chosen.
    base: ObjectId,
    /// [`Unsettled::losses`] when the chain below was last known: when it was
    /// chosen, or read as a reader reads it.
    known: u64,
    /// Whether it was read so.
    read: bool,
}

impl State<'_> {
    /// The place in the send order of the wave in flight that carries `id`.
    fn flight_of(&self, id: ObjectId) -> Option<usize> {
        let source = &self.storage.source;
        self.in_flight
            .iter()
            .position(|flight| source.held_by(flight.key, id))
    }
    /// Lands the waves in flight up to the last that carries one of `ids`.
    pub(crate) fn land_carriers(&mut self, ids: &[ObjectId]) -> StorageResult<()> {
        let Some(last) = ids.iter().filter_map(|id| self.flight_of(*id)).max() else {
            return Ok(());
        };
        for _ in 0..=last {
            self.land_oldest()?;
        }
        Ok(())
    }
    /// Whether selection waits for `id`, which this Save has not stored yet.
    pub(crate) fn unsettled(&self, id: ObjectId) -> bool {
        self.storage.source.save_settles() && self.unstored(id)
    }
    /// Has `id`, which this Save made, stored: sends it if it was not sent,
    /// and lands the waves in flight up to its own. After it the locators and
    /// chain costs of `id` are those of the record that won.
    pub(crate) fn store_first(&mut self, id: ObjectId) -> StorageResult<()> {
        if self.packer.holds(id) {
            self.packer.seal_pending(
                &[id],
                &mut self.compression,
                &mut self.next_pack,
                self.pack_end,
            )?;
            self.register_ready(false)?;
        }
        self.land_carriers(&[id])?;
        // Asked again, so that no caller can wait for it for ever. No Save is
        // known to come here: only a prepared tail stays unstored after the
        // two steps, and it has the Save (`PreparedTail`).
        match self.unstored(id) {
            true => Err(StorageError::Integrity(BASE_NOT_STORED)),
            false => Ok(()),
        }
    }
    /// Notes that `object` was selected on `base`, which is in flight, or in
    /// the packer and sent next.
    pub(crate) fn note_base(&mut self, object: ObjectId, base: ObjectId) {
        let note = Note {
            base,
            known: self.unsettled.losses,
            read: false,
        };
        self.unsettled.notes.insert(object, note);
        self.profile.index.unsettled[0] += 1;
    }
    /// Before the packer's sealed records can be read or be a base, and with
    /// `ids`, before those are read: checks each noted one a wave lost
    /// something after, and stores it again FULL if a reader would refuse it.
    /// Sends nothing and waits for nothing. A record is read once for such a
    /// wave at most, and while nothing is lost none is.
    pub(crate) fn check_noted(&mut self, ids: &[ObjectId]) -> StorageResult<()> {
        let losses = self.unsettled.losses;
        if losses == 0 {
            return Ok(());
        }
        let due = |state: &Self, id: &ObjectId| {
            let note = state.unsettled.notes.get(id);
            note.is_some_and(|note| note.known < losses)
        };
        let open: Vec<_> = ids.iter().copied().filter(|id| due(self, id)).collect();
        if open.iter().any(|id| self.packer.pending(*id)) {
            let required = self.packer.finish_pack_bound();
            self.reserve_packs(required)?;
            self.packer.seal_pending(
                &open,
                &mut self.compression,
                &mut self.next_pack,
                self.pack_end,
            )?;
        }
        // What is stored again seals its lane, and so more of them, perhaps:
        // the next round sees them.
        while self.unsettled.looked != (losses, self.next_pack) {
            self.unsettled.looked = (losses, self.next_pack);
            let noted = self.unsettled.notes.keys().copied();
            let sealed: Vec<_> = noted
                .filter(|id| due(self, id) && self.packer.location(*id).is_some())
                .collect();
            let mut whole = Vec::new();
            for id in sealed {
                self.profile.index.unsettled[1] += 1;
                if self.restore(id)? {
                    self.unsettled.notes.remove(&id);
                    whole.push(id);
                } else if let Some(note) = self.unsettled.notes.get_mut(&id) {
                    (note.known, note.read) = (losses, true);
                }
            }
            self.seal_restored(&whole)?;
        }
        Ok(())
    }
    /// Before the ready packs are sent: lands the bases their records name
    /// and stores again FULL each record a reader would refuse on the stored
    /// chain of its base. True when it did, which sealed another pack: with
    /// it perhaps records that waited, whose references and bases are then
    /// still to be looked at.
    pub(super) fn settle_bases(&mut self) -> StorageResult<bool> {
        if self.unsettled.notes.is_empty() {
            return Ok(false);
        }
        let mut sending = Vec::new();
        for (location, _) in self.packer.ready().iter().flat_map(|pack| &pack.members) {
            if let Some(note) = self.unsettled.notes.get(&location.object_id) {
                sending.push((location.object_id, note.base));
            }
        }
        let bases: Vec<ObjectId> = sending.iter().map(|(_, base)| *base).collect();
        self.land_carriers(&bases)?;
        // Where each base is stored now: the provider compares the place a
        // record names with the base's row, and the base may have landed
        // elsewhere than the Save found it while it was in flight.
        for (id, base) in &sending {
            let measured = self.base_place(*base)?;
            self.packer
                .remeasure(*id, |member| member.measured = measured);
        }
        let mut whole = Vec::new();
        for (id, base) in sending {
            if self.unstored(base) {
                return Err(StorageError::Integrity(BASE_NOT_STORED));
            }
            let note = self.unsettled.notes.remove(&id);
            let read = note.is_some_and(|note| note.read && note.known == self.unsettled.losses);
            if self.storage.source.own_met.get() && !read {
                self.profile.index.unsettled[1] += 1;
                if self.restore(id)? {
                    whole.push(id);
                }
            }
        }
        self.seal_restored(&whole)?;
        Ok(!whole.is_empty())
    }
    /// Seals the records stored again in one pass, which share their groups.
    fn seal_restored(&mut self, whole: &[ObjectId]) -> StorageResult<()> {
        if whole.is_empty() {
            return Ok(());
        }
        let required = self.packer.finish_pack_bound();
        self.reserve_packs(required)?;
        self.packer.seal_pending(
            whole,
            &mut self.compression,
            &mut self.next_pack,
            self.pack_end,
        )?;
        Ok(())
    }
    /// Stores `id`, in a ready pack, again FULL if a reader would refuse it,
    /// in a group still to be sealed ([`Self::seal_restored`]); false when it
    /// reads as it is, at the depth it is then sent with.
    fn restore(&mut self, id: ObjectId) -> StorageResult<bool> {
        let capacities = self.storage.capacities();
        match self.as_stored(|state| state.read_within(id, &capacities)) {
            Ok((_, depth)) => {
                self.packer.remeasure(id, |member| member.depth = depth);
                return Ok(false);
            }
            Err(StorageError::Integrity(_)) => {}
            Err(error) => return Err(error),
        }
        // Refused for a budget, a chain through itself, or damage: only its
        // bytes tell. The winner of its base reads within the budgets, so this
        // record on it is at most one level and one object past them.
        let mut wider = capacities;
        for depth in [
            &mut wider.whole_file_delta_max_depth,
            &mut wider.chunk_delta_max_depth,
            &mut wider.metadata_delta_max_depth,
        ] {
            *depth = depth.saturating_add(1);
        }
        for limit in [
            &mut wider.chain_canonical_limit,
            &mut wider.chain_encoded_limit,
            &mut wider.metadata_chain_canonical_limit,
            &mut wider.metadata_chain_encoded_limit,
        ] {
            *limit = limit.saturating_mul(2);
        }
        let canonical = match self.as_stored(|state| state.read_within(id, &wider)) {
            Ok((canonical, _)) => canonical,
            // Another writer stored this object and built the winner of its
            // base on it: the walk comes back to where it began.
            Err(error @ StorageError::Integrity(_)) => match self.stored_elsewhere(id)? {
                Some(canonical) => canonical,
                None => return Err(unreadable(error)),
            },
            Err(error) => return Err(error),
        };
        let required = self.packer.finish_pack_bound() + 2;
        self.reserve_packs(required)?;
        let member = self
            .packer
            .withdraw(id)
            .ok_or(StorageError::Integrity("refused record is not sealed"))?;
        // What was judged on the record withdrawn: trials prepared ahead, and
        // the chain costs that finding one kept before this check.
        self.profile.index.trials_unused += self.trials.forget(self.ahead.as_deref());
        self.depths = DepthCache::new();
        let record = prepare_full(
            &canonical,
            member.role,
            &capacities,
            &mut self.compression,
            &mut self.profile,
        )?;
        self.append(
            record,
            Member {
                base: None,
                measured: None,
                depth: 0,
                ..member
            },
        )?;
        self.profile.index.unsettled[2] += 1;
        Ok(true)
    }
    /// The canonical bytes of `id`, which this Save has not sent, from the
    /// record another writer stored; `None` when there is none.
    fn stored_elsewhere(&self, id: ObjectId) -> StorageResult<Option<Vec<u8>>> {
        let source = &self.storage.source;
        if source.base_location(id, i64::MAX)?.is_none() {
            return Ok(None);
        }
        let _save = source.save_reads();
        Ok(self.storage.reader()?.read_objects(&[id])?.pop())
    }
    /// The canonical bytes of `id`, a record of the packer whose base another
    /// writer stored, as a reader with `capacities` rebuilds them, from no
    /// cache that would skip its chain, and the depth of that chain.
    fn read_within(
        &mut self,
        id: ObjectId,
        capacities: &StorageCapacities,
    ) -> StorageResult<(Vec<u8>, u8)> {
        let view = WaveSource {
            fetch: &self.storage.source,
            packer: &self.packer,
            signatures: &self.signatures,
            values: &self.values,
        };
        let mut chain = ChainCounters::default();
        let (canonical, _) = Resolver::new(
            &view,
            i64::MAX,
            capacities,
            BodyCaches {
                packs: &mut self.packs,
                pool: &mut PoolReader::new(),
            },
            &mut GroupCache::new(),
            &mut self.decode,
            &mut chain,
        )
        .resolve(id)?;
        let depth = u8::try_from(chain.max_depth)
            .map_err(|_| StorageError::Integrity("delta chain depth"))?;
        Ok((canonical, depth))
    }
}
