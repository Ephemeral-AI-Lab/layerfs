//! The last check of every delta record, whoever chose it (#1439). Selection
//! keeps records nobody could read from being chosen; this check does not
//! trust it. A record that fails refuses the Save, and a refused Commit loses
//! nothing. Made again it meets the winners as stored bases and succeeds.
//!
//! Before it is packed, its base must be stored: no unsent and no in-flight
//! record of it is this Save's. A stored base keeps its chain for ever. A
//! base that is not is noted instead, except a leaf's, and lands before the
//! record is sent (`unsettled.rs`).
//!
//! Before its pack is sent, the reader itself reads it back, from the very
//! bytes to be sent and on the chain the Store has, and compares the
//! identity. So whatever makes a reader refuse a record or misread it (depth,
//! bytes, roles, a leaf's ordinals) is asked by the code that asks it later,
//! not by a second copy of it. This is done once another writer was found to
//! have stored an object of this Save, by a lost registration or on a chain:
//! until then this Save's view of every chain is the Store's. A loss can be
//! learned later in the call that sends a batch, when an older wave lands, or an
//! earlier part of the same call is published, after this check: that batch, or its
//! rest, is not read back. It needs no check: each of
//! its deltas was chosen on a base stored by then, whose chain stays as it is,
//! and a chain that crosses an object of this Save counts as a meeting when it
//! is walked, before the choice. One writer alone
//! never reads back. It may wait for a base of its own to land, and a Save of
//! more objects than the locations it keeps (`SAVE_PUBLISHED_LOCATORS`) may
//! then send a few more statements (`tests/save/one_writer.rs`). It also asks
//! once for the ids below the bases of a page, where they have lists.
//!
//! Selection counts a chain, from the stored records and their own places,
//! never from an ancestor list: a list can name other records than the
//! chain's. A page or leaf rebuilt before on this handle, by an earlier Save
//! too, gives the count it was rebuilt with (`encoding/pool/memo.rs`). The depth
//! it counted goes with each record, and PostgreSQL refuses the batch where one
//! is past the Store's own cap, or where the base is not stored where the Save
//! found it when it packed the record (`publish_rows.sql`). It does not count
//! the chain again. A Save with one writer never reads back: there selection
//! compares the count of a file, chunk or leaf with the read of its base, also
//! of one that is noted, and stores the object whole where that is too deep
//! (`counted_short`, #1477). A page's count is that read.
use super::super::{prepare::source::WaveSource, state::State};
use crate::{
    encoding::{
        delta::read::{BodyCaches, ChainCounters, Resolver},
        pool::PoolReader,
        GroupCache,
    },
    error::{StorageError, StorageResult},
    location::Source,
    pack::layout::PackLane,
    port::BasePlace,
};
use layerfs_content::ObjectId;

/// The refusal of a delta whose base this Save has not stored yet.
pub(crate) const BASE_NOT_STORED: &str = "delta base not stored yet";

/// The refusal of a record the reader answered with `error`: its reason is
/// kept, a failed call to the Store is passed on.
pub(super) fn unreadable(error: StorageError) -> StorageError {
    match error {
        cause @ StorageError::Integrity(_) => StorageError::Unreadable {
            cause: Box::new(cause),
        },
        error => error,
    }
}

impl State<'_> {
    /// For tests only (`StorageHandle::set_lands_late`): stores all this Save
    /// made between a choice and its check, as where a decision is kept across
    /// a landing.
    fn land_late(&mut self) -> StorageResult<()> {
        let (nth, checks) = self.storage.source.lands_late.get();
        self.storage.source.lands_late.set((nth, checks + 1));
        if nth > 0 && checks % nth == 0 {
            for lane in PackLane::ALL {
                self.packer.seal(
                    lane,
                    &mut self.compression,
                    &mut self.next_pack,
                    self.pack_end,
                )?;
            }
            self.packer.flush(&mut self.next_pack, self.pack_end)?;
            self.register_ready(false)?;
            self.land()?;
        }
        Ok(())
    }
    /// Whether this Save made a record of `id` that is unsent or in flight.
    pub(crate) fn unstored(&self, id: ObjectId) -> bool {
        self.packer.holds(id) || self.storage.source.held_has(&id)
    }
    /// Refuses a record on `base` while this Save has not stored that base.
    pub(crate) fn check_base(&mut self, base: ObjectId) -> StorageResult<()> {
        self.land_late()?;
        match self.unstored(base) {
            true => Err(StorageError::Integrity(BASE_NOT_STORED)),
            false => Ok(()),
        }
    }
    /// Where `base` is stored now, for the provider to compare. To be asked
    /// once the base is settled ([`Self::check_base`]): its row is final then.
    /// Nothing lands between the choice and this but in tests; a landing that
    /// lost the base there would have it read back, not chosen again.
    pub(crate) fn base_place(&self, base: ObjectId) -> StorageResult<Option<BasePlace>> {
        let stored = || self.storage.source.location(base, i64::MAX);
        let own = self.packer.location(base);
        let at = own.map_or_else(stored, |own| Ok(Some(own)))?;
        Ok(at.map(|at| (at.pack_id, at.group_number, at.record_number)))
    }
    /// Reads back every delta record of the ready packs, before they are sent.
    /// No place comes from an ancestor list here, though a reader of this
    /// handle may have bound some since the last wave: `prepare` forgets them
    /// (`begin_demand(false)`), and it always runs before the last batch is
    /// sealed, because `PendingBatch::push` keeps the newest object back.
    pub(super) fn read_back(&mut self) -> StorageResult<()> {
        if !self.storage.source.own_met.get() {
            return Ok(());
        }
        self.as_stored(Self::read_back_ready)
    }
    /// Runs `read` with every stored chain seen as the Store has it, whatever
    /// a test switched off for selection.
    pub(super) fn as_stored<T>(&mut self, read: impl FnOnce(&mut Self) -> T) -> T {
        let settles = self.storage.source.save_settles.replace(true);
        let answer = read(self);
        self.storage.source.save_settles.set(settles);
        answer
    }
    fn read_back_ready(&mut self) -> StorageResult<()> {
        let capacities = self.storage.capacities();
        let view = WaveSource {
            fetch: &self.storage.source,
            packer: &self.packer,
            signatures: &self.signatures,
            values: &self.values,
        };
        // Nothing this Save rebuilt before answers for a chain here.
        let (mut pool, mut groups) = (PoolReader::new(), GroupCache::new());
        for (location, member) in self.packer.ready().iter().flat_map(|pack| &pack.members) {
            if member.base.is_none() {
                continue;
            }
            let read = Resolver::new(
                &view,
                i64::MAX,
                &capacities,
                BodyCaches {
                    packs: &mut self.packs,
                    pool: &mut pool,
                },
                &mut groups,
                &mut self.decode,
                &mut ChainCounters::default(),
            )
            .resolve(location.object_id);
            self.storage.source.note(|c| c.read_back += 1);
            read.map_err(unreadable)?;
        }
        Ok(())
    }
}
