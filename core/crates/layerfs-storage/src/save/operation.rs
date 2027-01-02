//! Save lifetime, one producer and explicit terminal failures.
use super::{prepare::resolved::Resolved, state::State, WriteOutcome};
use crate::{
    error::{StorageError, StorageResult},
    pack::layout::PackLane,
    policy::{
        IMPORT_BATCH_BYTES, IMPORT_BATCH_OBJECTS, IMPORT_DEFERRED_BYTES, IMPORT_OWN_PACK_BYTES,
        IMPORT_PENDING_BASE_BYTES,
    },
    storage::Storage,
};
use layerfs_content::{
    ContentError, ContentResult, FinalizedConsumer, FinalizedObject, ObjectRole,
};
use std::cell::{Cell, RefCell};

/// One bounded producer. Published reference-closed batches survive later failure.
pub struct Save<'a> {
    pub(super) state: RefCell<State<'a>>,
    pub(super) terminal: Cell<bool>,
    pub(super) join_metadata_reads: bool,
    pub(super) captured: Cell<bool>,
    failure: RefCell<Option<StorageError>>,
    finished: Cell<bool>,
    work_start: super::SaveWork,
}
impl<'a> Save<'a> {
    pub(crate) fn new(storage: &'a Storage) -> StorageResult<Self> {
        let work_start = storage.work.snapshot().total;
        let _work = storage.work.span(super::Stage::Begin);
        // The bodies and values earlier Saves on this handle published stay
        // (bounded) for this Save's reads (#768).
        let state = State::new(storage)?;
        // The rows its publications win are kept for its own demands (#414).
        storage.source.open_window();
        // The caches hold no record of an earlier Save that lost: a finished
        // one looked its losers up again, any other cleared them (#1439).
        storage.source.own_met.set(false);
        Ok(Self {
            work_start,
            state: RefCell::new(state),
            terminal: Cell::new(false),
            join_metadata_reads: false,
            captured: Cell::new(false),
            failure: RefCell::new(None),
            finished: Cell::new(false),
        })
    }
    /// Combines authoritative metadata locates and body reads where the
    /// provider supports it. Used by the captured Commit producer.
    pub fn joining_metadata_reads(mut self) -> Self {
        self.join_metadata_reads = true;
        self
    }
    /// Publishes every batch of this Save through the provider's fenced
    /// flight where it is eligible (`PackPersistence::publish_captured_tail`:
    /// one message on PostgreSQL, with the ordinary publication's outcome
    /// and custody), and as an ordinary publication otherwise. Payloads are
    /// not kept, as for any non-captured Save. Used by an import
    /// ([`Self::for_import`]), a merge and a publication.
    pub fn publishing_in_flights(self) -> Self {
        self.state.borrow_mut().flights = true;
        self
    }
    /// The settings of a project import's Saves: publishes in flights (#818
    /// I3c), and, where a read is a round trip, takes the larger bounds of
    /// [`crate::policy::IMPORT_BATCH_OBJECTS`] and what follows it there
    /// (layerfs-project#544). They cost memory and save round trips, so an
    /// import into a local database has a Commit's. The similarity search and
    /// every object's id are those of any Save. Called before the Save's first
    /// object.
    pub fn for_import(self) -> Self {
        {
            let mut state = self.state.borrow_mut();
            // An accepted object is pending until a later one drains its wave.
            debug_assert!(state.pending.is_empty(), "for_import after an object");
            let source = &state.storage.source;
            if source.metadata.batched_chain_reads() {
                source.limit_own_packs(IMPORT_OWN_PACK_BYTES);
                state
                    .pending
                    .limit(IMPORT_BATCH_OBJECTS, IMPORT_BATCH_BYTES);
                state.stored_full = Resolved::new(IMPORT_PENDING_BASE_BYTES);
                state.deferred.limit(IMPORT_DEFERRED_BYTES);
            }
        }
        self.publishing_in_flights()
    }
    /// Accepts a finalized object, preparing the preceding bounded wave as needed.
    pub fn accept(&self, object: FinalizedObject) -> StorageResult<()> {
        self.accept_output(object, false)
    }
    fn accept_output(&self, object: FinalizedObject, captured: bool) -> StorageResult<()> {
        if self.terminal.get() {
            return Err(StorageError::Aborted);
        }
        let result = (|| {
            let mut state = self.state.borrow_mut();
            let storage = state.storage;
            let _published = storage.source.serving_published();
            let _paired = storage.source.pairing_inode_values(
                captured
                    && self.join_metadata_reads
                    && storage.source.metadata.batched_chain_reads(),
            );
            if matches!(
                object.role(),
                ObjectRole::InodeLeaf | ObjectRole::InodeBranch
            ) && storage.carries_pages()
            {
                let lent = state.pool.memo_bytes();
                let pages = &mut state.resolved;
                pages.keep(object.id(), object.canonical(), lent, false);
            }
            if let Some(objects) = state.pending.push(object)? {
                state.captured_output = captured;
                if captured && storage.source.metadata.batched_chain_reads() {
                    state.packs.retain_requested_whole_file_groups();
                }
                let (canonical, stored) =
                    (state.outcome.canonical_bytes, state.outcome.stored_bytes);
                let written = state.wave(objects);
                state.captured_output = false;
                written?;
                let (canonical, stored) = (
                    state.outcome.canonical_bytes - canonical,
                    state.outcome.stored_bytes - stored,
                );
                state.pending.follow(canonical, stored);
            }
            Ok(())
        })();
        if result.is_err() {
            self.terminal.set(true);
        }
        result
    }
    /// C1 handoff consumer sharing this save's same-operation provider.
    pub fn sink(&self) -> SaveSink<'_, 'a> {
        SaveSink {
            save: self,
            captured: false,
        }
    }
    /// Accepts output from the captured Commit producer before history work.
    pub fn captured_sink(&self) -> SaveSink<'_, 'a> {
        self.captured.set(true);
        SaveSink {
            save: self,
            captured: true,
        }
    }
    /// Seals and registers the remaining reference-closed output once.
    pub fn finish(self) -> StorageResult<WriteOutcome> {
        let held = self.seal(false)?;
        if held.is_some() {
            return Err(StorageError::Integrity("held finish batch"));
        }
        Ok(self.complete())
    }
    /// [`Self::finish`], except that the last publication is prepared and
    /// not sent: the tail carries it for its caller to publish in a
    /// transaction of its own (a fused Commit, #768), or to publish as
    /// `finish` would ([`PreparedTail::publish`]). Earlier batches that
    /// reached a publication bound are published here, as `finish` would.
    /// While the tail lives, every read of the handle (readers continuing
    /// this Save, [`crate::Storage::reader_after_save`], included) sees the
    /// held batch's locations, pack bodies and values whole, from the batch
    /// itself (`read/held.rs`), not from the bounded caches.
    pub fn finish_prepared(self) -> StorageResult<PreparedTail<'a>> {
        let held = self.seal(true)?;
        Ok(PreparedTail {
            save: Some(self),
            held,
            handed_out: std::cell::Cell::new(false),
        })
    }
    /// Seals the remaining output and registers it; with `hold`, the last
    /// batch is returned instead of published.
    fn seal(&self, hold: bool) -> StorageResult<Option<super::publish::register::Held>> {
        if let Some(error) = self.failure.borrow_mut().take() {
            return Err(error);
        }
        if self.terminal.get() {
            return Err(StorageError::Aborted);
        }
        let mut state = self.state.borrow_mut();
        let storage = state.storage;
        let _published = storage.source.serving_published();
        let _paired = storage.source.pairing_inode_values(
            self.captured.get()
                && self.join_metadata_reads
                && storage.source.metadata.batched_chain_reads(),
        );
        let objects = state.pending.drain_finish_tail();
        // The last wave is published below, with the sealed tail. Objects
        // held for a base of this Save (#810) are selected before it, after
        // one publication of those bases.
        state.prepare(objects)?;
        if !state.deferred.is_empty() {
            state.publish_wave()?;
        }
        let closing = state.storage.work.span(super::Stage::FinishClose);
        state.finishing = true;
        if state.packer.unfinished() {
            let required = state.packer.finish_pack_bound();
            state.reserve_packs(required)?;
        }
        for lane in PackLane::ALL {
            let State {
                packer,
                compression,
                next_pack,
                pack_end,
                ..
            } = &mut *state;
            packer.seal(lane, compression, next_pack, *pack_end)?;
        }
        {
            let State {
                packer,
                next_pack,
                pack_end,
                ..
            } = &mut *state;
            packer.flush(next_pack, *pack_end)?;
        }
        state.flush_signatures()?;
        drop(closing);
        let held = state.register_ready(hold)?;
        // Nothing stays in flight past the finish: its caller may take the
        // lane next, which the peer's publication would wait for.
        state.land()?;
        // An idle handle holds only its own connection (#342): this Save's
        // peers close; no other Save's are touched.
        state.peers.fill(None);
        // This Save reads no more: a Commit's next reads may use its pages,
        // the reader that continues it and the next Save its packs.
        let State {
            resolved,
            pool,
            packs,
            groups,
            ..
        } = &mut *state;
        storage.carry(resolved, pool);
        storage.leave_reads(std::mem::take(packs), std::mem::take(groups));
        Ok(held)
    }
    /// After every batch was acknowledged: the unused pack ids and the kept
    /// ordinal prefix stay with the handle (#768).
    fn complete(&self) -> WriteOutcome {
        let mut state = self.state.borrow_mut();
        state.keep_rest();
        state.outcome.pool = state.pool_stats;
        state.outcome.delta = state.delta;
        state.profile.group_ns += state.packer.group_ns;
        let locates = state
            .storage
            .source
            .locate_sites()
            .since(state.locates_start);
        let waits = state.storage.source.port_waits().since(state.waits_start);
        let (window_hits, window_peak_bytes) = state.storage.source.close_window(true);
        let (ring_hits, ring_filled, ring_peak_bytes) = state.storage.source.close_ring();
        let own = state.storage.source.close_own_packs();
        let (lookups, steps) = (state.packer.lookups.get(), state.packer.steps.get());
        let object_bound_waves = state.pending.object_bound_waves;
        let byte_bound_waves = state.pending.byte_bound_waves;
        let finish_tail_waves = state.pending.finish_tail_waves;
        let index = &mut state.profile.index;
        index.locates = locates;
        index.waits = waits;
        index.packer_lookups += lookups;
        index.packer_steps += steps;
        index.window_hits += window_hits;
        index.window_peak_bytes = window_peak_bytes;
        index.ring_hits += ring_hits;
        index.ring_filled += ring_filled;
        index.ring_peak_bytes = ring_peak_bytes;
        index.own = own;
        index.object_bound_waves = object_bound_waves;
        index.byte_bound_waves = byte_bound_waves;
        index.finish_tail_waves = finish_tail_waves;
        state.storage.work.close(self.work_start, state.profile);
        self.finished.set(true);
        state.outcome
    }
    /// Takes the original error retained by a C1 sink before abandoning a save.
    pub fn take_failure(&self) -> Option<StorageError> {
        self.failure.borrow_mut().take()
    }
    pub(super) fn remember_failure(&self, error: StorageError) {
        let mut first = self.failure.borrow_mut();
        if first.is_none() {
            *first = Some(error);
        }
    }
    /// Actual delta-selection outcomes for this producer.
    pub fn delta_counters(&self) -> crate::encoding::delta::select::DeltaCounters {
        self.state.borrow().delta
    }
    /// Actual dependency reconstruction work for this producer.
    pub fn chain_counters(&self) -> crate::encoding::delta::read::ChainCounters {
        self.state.borrow().chain_total
    }
    /// Actual pooled reconstruction work of this producer's reads and bases.
    pub fn pooled_read_counters(&self) -> crate::encoding::pool::PoolReadCounters {
        self.state.borrow().pool.counters()
    }
    /// Bytes charged by this Save's bounded memo of the values it assigned.
    pub fn pooled_index_bytes(&self) -> usize {
        self.state.borrow().value_memo.len() * 12
    }
    /// Canonical bytes waiting in the bounded producer batch, and in the
    /// objects held for a base this Save has not published yet.
    pub fn pending_canonical_bytes(&self) -> u64 {
        let state = self.state.borrow();
        state.pending.canonical_bytes() + state.deferred.canonical_bytes()
    }
}
impl Drop for Save<'_> {
    fn drop(&mut self) {
        if !self.finished.get() {
            let state = self.state.get_mut();
            state.candidates.invalidate();
            // Waves still in flight end first. Only an unknown outcome makes
            // the writes uncertain: a refused wave (one cancelled after an
            // earlier wave failed, too) wrote nothing.
            while let Some(mut flight) = state.in_flight.pop_front() {
                if flight.wait() == Err(crate::port::PersistenceError::Uncertain) {
                    state.write_uncertain = true;
                }
                state.storage.source.release_held_one(flight.key);
            }
            state.peers.fill(None);
            // A Save that failed, refused or never finished keeps no
            // published bodies or values for the next (#768). Unless one of
            // its writes ended uncertain, its unused ids (from the first it
            // did not assign) go back to the handle: its next Save uses them,
            // or its owner returns the ordinals before an orderly drop.
            state.storage.kept.set(state.unused_rest());
            state.storage.source.forget_published();
            drop(state.storage.take_carried());
            state.storage.forget_reads();
            state.storage.source.close_window(false);
            state.storage.source.close_ring();
            state.storage.source.close_own_packs();
        }
    }
}
/// A finished Save's last publication, prepared and not yet sent
/// ([`Save::finish_prepared`]). Exactly one of [`Self::acknowledged`] (its
/// caller published [`Self::publication`] in its own transaction, nothing
/// lost) and [`Self::publish`] (publish it now, as `finish` does) completes
/// the Save. Dropped without either, the Save did not finish: its held
/// locations and the handle's published bodies are forgotten. Its unused
/// ids go to the handle when its publication was never handed out, or after
/// [`Self::refused`]; once handed out, a drop is an unknown outcome and they
/// are lost.
pub struct PreparedTail<'a> {
    save: Option<Save<'a>>,
    held: Option<super::publish::register::Held>,
    /// [`Self::publication`] was handed to a caller that may have sent it.
    handed_out: std::cell::Cell<bool>,
}
impl PreparedTail<'_> {
    /// The publication still to send: `None` when everything was already
    /// published (or nothing was new).
    pub fn publication(&self) -> Option<&crate::port::Publication> {
        self.handed_out.set(self.held.is_some());
        self.held.as_ref().map(|held| &held.batch)
    }
    /// The Save's outcome once [`Self::publication`] is acknowledged with
    /// nothing lost, without completing it: the counts a Commit records.
    pub fn prospective(&self) -> WriteOutcome {
        let Some(save) = self.save.as_ref() else {
            return WriteOutcome::default();
        };
        let state = save.state.borrow();
        let mut outcome = state.outcome;
        if let Some(held) = &self.held {
            super::publish::register::counted(
                &mut outcome,
                &held.batch,
                &held.members,
                &Default::default(),
            );
        }
        outcome.pool = state.pool_stats;
        outcome.delta = state.delta;
        outcome
    }
    /// The caller's transaction published [`Self::publication`] exactly,
    /// every location inserted (none lost), and committed: the Save
    /// completes as an acknowledged `finish`.
    pub fn acknowledged(mut self) -> StorageResult<WriteOutcome> {
        if let (Some(save), Some(held)) = (self.save.as_ref(), self.held.as_ref()) {
            let mut state = save.state.borrow_mut();
            // The Store has the batch now, its ordinal release included.
            state.unapplied_release = None;
            state.storage.source.release_held();
            state.storage.source.note(|c| c.publish += 1);
            state.settle(&held.batch, &held.members, &[], None)?;
        }
        self.held = None;
        let save = self.save.take().ok_or(StorageError::Aborted)?;
        Ok(save.complete())
    }
    /// Publishes [`Self::publication`] on its own, as `finish` does (lost
    /// locations compared with their winners), and completes the Save.
    pub fn publish(self) -> StorageResult<WriteOutcome> {
        self.publish_with(false)
    }
    /// Publishes a captured Commit's held tail before recording overflow
    /// bindings. The selected transport preserves the ordinary Save outcome.
    pub fn publish_captured_overflow(self) -> StorageResult<WriteOutcome> {
        self.publish_with(true)
    }
    fn publish_with(mut self, overflow: bool) -> StorageResult<WriteOutcome> {
        // Sent here: this Save's own write decides whether a failure is
        // uncertain (`State::written`); a caller that was handed the
        // publication had nothing applied (`Fused::Overflow`, a race).
        self.handed_out.set(false);
        if let (Some(save), Some(held)) = (self.save.as_ref(), self.held.as_mut()) {
            let mut state = save.state.borrow_mut();
            let storage = state.storage;
            let _published = storage.source.serving_published();
            state.acknowledge_with(
                &mut held.batch,
                &held.members,
                overflow && save.captured.get(),
                Some(held.key),
            )?;
        }
        self.held = None;
        let save = self.save.take().ok_or(StorageError::Aborted)?;
        Ok(save.complete())
    }
}
impl PreparedTail<'_> {
    /// The caller's transaction carrying [`Self::publication`] was refused
    /// definitely: it was rolled back and none of it applied, its ordinal
    /// release included. The Save does not finish (as when the tail is
    /// dropped), but its unused pack ids and ordinals, from the first ones
    /// it did not assign up to its reserved ends, go to the handle's kept
    /// block, so the handle's next Save uses them or its owner returns the
    /// ordinals ([`crate::Storage::release_kept_ordinals`]). The ids the
    /// refused publication assigned are below them and never reused. Never
    /// call it after an unknown outcome: dropping the tail loses the block.
    pub fn refused(self) {
        self.handed_out.set(false);
    }
}
impl Drop for PreparedTail<'_> {
    fn drop(&mut self) {
        let Some(save) = self.save.as_ref() else {
            return;
        };
        let mut state = save.state.borrow_mut();
        // Not acknowledged: the held locations were never the Store's.
        if let Some(held) = self.held.as_ref() {
            let ids: Vec<_> = held.batch.objects.iter().map(|row| row.object_id).collect();
            state.storage.source.release_held();
            state.storage.source.invalidate(&ids);
        }
        // Handed out and neither acknowledged nor refused: whether the
        // caller's transaction applied it is unknown, so the Save (dropped
        // next) keeps no id for the handle.
        if self.handed_out.get() {
            state.write_uncertain = true;
        }
    }
}
/// C1's consumer adapter; the original typed storage error is retained for finish.
pub struct SaveSink<'s, 'a> {
    save: &'s Save<'a>,
    captured: bool,
}
impl FinalizedConsumer for SaveSink<'_, '_> {
    fn accept(&mut self, object: FinalizedObject) -> ContentResult<()> {
        self.save
            .accept_output(object, self.captured)
            .map_err(|error| {
                self.save.remember_failure(error);
                ContentError::OutputRejected
            })
    }
}
