//! Chunk delta trials of the objects just ahead of admission, run on the
//! encode workers (#433).
//!
//! A chunk that names a base costs the Save thread a base read and a second
//! compression. The compression decides nothing by itself, so it moves to the
//! workers: a few chunks before a chunk is admitted, the Save thread finds
//! and reads its base exactly as selection would ([`chunk_trial`]), a worker
//! decodes and authenticates that base and encodes the PREFIX record against
//! it, and selection takes that record instead of encoding it. Everything
//! selection decides, counts and stores stays on the Save thread, in admission
//! order. Chunks after one another that name one base share its read.
//!
//! A base a worker cannot rebuild is left to selection, which reports the
//! failure in the chunk's turn. A base that cannot be read fails the Save in
//! that turn too, unless selection then leaves the chunk out.
//!
//! What is prepared holds only while every publication of this Save lands as
//! sent. The base itself is stored, but a landing that loses any object can
//! change what this Save knows of a chain. So such a landing drops everything
//! prepared, stored records and encoded ones ([`Trials::forget`]), and a chunk
//! takes its trial only after the landings its own admission causes. It is then
//! judged at its admission, as without trials. So does a record of this Save
//! that waits to be sent and is stored again FULL (`publish/unsettled.rs`): no
//! landing tells of that, and such a record is checked only at an admission.
//! So a trial whose walk met an object this Save made and has not stored is not
//! kept at all. Only the failure of a read as a call outlasts all of this: it
//! ends the Save.
//!
//! Only a trial that is certain to be wanted is prepared: the chunk is new,
//! its base is stored, and no outcome still open can make the Save skip that
//! base or that file's offers ([`LosingBases::certain`]). Any other chunk is
//! tried at its admission, and so is every object of another role: a trial has
//! a chunk's payload grammar, never a pooled leaf's. Bases are read in the
//! order admission would read them, within the page of chains it has just read.
//! At most [`AHEAD_TRIALS`] are held at once: a chunk's base as stored and the
//! trial's record. A chain's records are bounded by two whole-file cutoffs, so
//! at the default cutoff of 128 KiB that is about 1.5 MiB together for bases
//! stored FULL and about 5 MiB for the longest chains, and about 32 MiB for
//! those at the largest cutoff, 1 MiB.
//!
//! [`LosingBases::certain`]: crate::encoding::delta::losing::LosingBases::certain
use super::{super::state::State, ahead::Shared, source::WaveSource};
use crate::{
    encoding::{
        codec::{CompressionWorkspace, DecompressionWorkspace},
        delta::{
            losing::Pending,
            select::{DeltaCounters, SelectInput},
            trial::{chunk_trial, AheadTrial, ChunkTrial, StoredBase},
        },
        encode_prefix, raw_payload, EncodedRecord,
    },
    error::{StorageError, StorageResult},
    location::ObjectLocation,
    read::call_failure,
    save::{select::counters::LocateSite, SaveProfile},
};
use layerfs_content::{FinalizedObject, ObjectId, ObjectRole};
use std::{collections::VecDeque, sync::Arc, time::Instant};

/// Trials held ahead of admission at once. Four workers encode a chunk in
/// about the time the Save thread admits one and reads one base.
const AHEAD_TRIALS: usize = 16;
/// Objects looked at ahead of admission for a trial to prepare.
const AHEAD_OBJECTS: usize = 64;

/// The PREFIX record, `None` when the base could not be rebuilt, and the
/// worker's wall for both.
pub(super) type Tried = StorageResult<(Option<EncodedRecord>, u64)>;

/// One trial for the workers: a chunk's stored base.
pub(super) struct Trial {
    base: ObjectId,
    stored: Arc<StoredBase>,
    /// For tests only.
    #[cfg(feature = "trial-fault")]
    gate: Option<crate::handle::TrialGate>,
}

impl Trial {
    /// Rebuilds the base and encodes slot `at`'s chunk against it, and whether
    /// that panicked, which is this trial's error. Without a workspace to
    /// decode in, the trial is left to selection.
    pub(super) fn run(
        &self,
        shared: &Shared,
        at: usize,
        encode: &mut CompressionWorkspace,
        decode: Option<&mut DecompressionWorkspace>,
    ) -> (Tried, bool) {
        let Some(decode) = decode else {
            return (Ok((None, 0)), false);
        };
        let object = shared.object(at);
        let started = Instant::now();
        let encoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            #[cfg(feature = "trial-fault")]
            if let Some(gate) = &self.gate {
                gate(object.id());
            }
            let Ok(base) = self.stored.canonical(&shared.capacities, decode) else {
                return Ok(None);
            };
            encode_prefix(
                object.canonical(),
                object.role(),
                self.base,
                raw_payload(&base, object.role())?,
                &shared.capacities,
                encode,
                // A PREFIX record is never probed: nothing is charged here.
                &mut SaveProfile::default(),
            )
            .map(Some)
        }));
        let panicked = encoded.is_err();
        let wall = started.elapsed().as_nanos() as u64;
        let encoded = encoded.unwrap_or(Err(StorageError::Integrity("encode worker")));
        (encoded.map(|record| (record, wall)), panicked)
    }
}

/// The trials prepared and not yet taken, in admission order.
#[derive(Default)]
pub(crate) struct Trials {
    /// The next object of the page to look at.
    next: usize,
    held: VecDeque<(ObjectId, StorageResult<Prepared>)>,
    /// The base read last, for a next trial that names it too.
    last: Option<Arc<StoredBase>>,
}

struct Prepared {
    found: ChunkTrial,
    /// What selection is to count for it, once it uses it.
    counts: DeltaCounters,
    /// The slot of the trial the workers were offered.
    slot: Option<usize>,
}

impl Trials {
    /// Forgets what a page left untaken, and starts at `next`. A read that
    /// failed as a call has ended the Save before this
    /// ([`State::fail_ahead`]); any other failure is met again at `next`.
    pub(super) fn restart(&mut self, next: usize, shared: Option<&Shared>) -> u64 {
        (self.next, self.last) = (next, None);
        self.leave(self.held.len(), shared)
    }

    /// Drops everything prepared and not yet taken, and says how many trials
    /// that was: each chunk is then judged at its admission. A worker still
    /// encoding one throws it away, and none is started. A read that failed as
    /// a call is not made again: its failure stays for its chunk.
    pub(crate) fn forget(&mut self, shared: Option<&Shared>) -> u64 {
        self.last = None;
        // Nothing is prepared after a failure, so it is the last one.
        let failed = matches!(self.held.back(), Some((_, Err(error))) if call_failure(error));
        let kept = failed.then(|| self.held.pop_back()).flatten();
        let left = self.leave(self.held.len(), shared);
        self.held.extend(kept);
        left
    }

    /// Lets go of the first `count` trials, and says how many that was.
    fn leave(&mut self, count: usize, shared: Option<&Shared>) -> u64 {
        for (_, prepared) in self.held.drain(..count) {
            let slot = prepared.ok().and_then(|prepared| prepared.slot);
            if let (Some(shared), Some(slot)) = (shared, slot) {
                shared.drop_trial(slot);
            }
        }
        count as u64
    }
}

/// Whether a trial is prepared for one object ahead of admission.
enum Wanted {
    /// Selection will try it: its slot and its base.
    Certain(usize, ObjectId),
    /// It depends on the trials before it.
    Open,
    /// Left to selection.
    Never,
}

impl State<'_> {
    /// Before `objects[at]` is admitted: prepares the certain chunk trials of
    /// it and the objects after it, up to the end of the page of chains read
    /// last. `page` holds their bases, that of `objects[at]` first.
    pub(super) fn prepare_trials(
        &mut self,
        objects: &[FinalizedObject],
        at: usize,
        page: &[Vec<ObjectLocation>],
    ) -> StorageResult<()> {
        let Some(shared) = self.ahead.clone() else {
            return Ok(());
        };
        let capacities = self.storage.capacities();
        if capacities.delta_depth_for_role(ObjectRole::Chunk) == 0 {
            return Ok(());
        }
        let end = at + page.len().min(AHEAD_OBJECTS);
        self.trials.next = self.trials.next.max(at);
        while self.trials.next < end && self.trials.held.len() < AHEAD_TRIALS {
            // Nothing more is read once a read failed: the Save is ending.
            if matches!(self.trials.held.back(), Some((_, Err(_)))) {
                return Ok(());
            }
            let next = self.trials.next;
            let (slot, offered) = match self.certain_trial(&shared, objects, at, next) {
                Wanted::Certain(slot, offered) => (slot, offered),
                Wanted::Never => {
                    self.trials.next += 1;
                    continue;
                }
                // Looked at again once one more outcome is known.
                Wanted::Open => return Ok(()),
            };
            self.trials.next += 1;
            // As its admission does: the bases of a pack are read together.
            self.read_base_groups(&page[next - at..])?;
            let object = &objects[next];
            let last = self.trials.last.clone();
            self.storage.source.unstored_met.set(false);
            let prepared = self.find_trial(object, offered, last.as_ref());
            // Judged on an object of this Save that waits to be stored, whose
            // record is checked only at an admission, and may then be stored
            // again: this chunk is judged at its own.
            let called = matches!(&prepared, Err(error) if call_failure(error));
            if self.storage.source.unstored_met.get() && !called {
                self.profile.index.trials_unused += 1;
                continue;
            }
            let prepared = prepared.map(|(found, counts)| {
                let stored = match &found {
                    ChunkTrial::Base(base) => base.stored().map(|stored| (base.id, stored)),
                    _ => None,
                };
                let slot = stored.and_then(|(base, stored)| {
                    if last.is_some_and(|last| Arc::ptr_eq(&last, stored)) {
                        self.profile.index.trial_bases_shared += 1;
                    }
                    self.trials.last = Some(Arc::clone(stored));
                    let stored = Arc::clone(stored);
                    let trial = Arc::new(Trial {
                        base,
                        stored,
                        #[cfg(feature = "trial-fault")]
                        gate: self.storage.trial_gate.borrow().clone(),
                    });
                    let offered = shared.offer_trial(slot, trial);
                    offered.then_some(slot)
                });
                Prepared {
                    found,
                    counts,
                    slot,
                }
            });
            // A failure is the chunk's own: it is met in its turn.
            self.trials.held.push_back((object.id(), prepared));
        }
        Ok(())
    }

    /// Before what was prepared is dropped, at the end of a page, early or not:
    /// a read that failed as a call ends the Save here, whatever became of the
    /// object it was for. The call was made, and is not made again.
    pub(super) fn fail_ahead(&mut self) -> StorageResult<()> {
        // Nothing is prepared after a failure, so it is the last one.
        match self.trials.held.back() {
            Some((_, Err(error))) if call_failure(error) => {}
            _ => return Ok(()),
        }
        let failed = self.trials.held.pop_back();
        failed.map_or(Ok(()), |(_, prepared)| prepared.map(drop))
    }

    /// Whether selection is certain to try `objects[next]`, whatever the
    /// objects from `at` on before it turn out to be.
    fn certain_trial(
        &self,
        shared: &Shared,
        objects: &[FinalizedObject],
        at: usize,
        next: usize,
    ) -> Wanted {
        let object = &objects[next];
        if object.role() != ObjectRole::Chunk {
            return Wanted::Never;
        }
        let named = object.predecessors().ids().next();
        let (Some(slot), Some(offered)) = (shared.slot(next, object.id()), named) else {
            return Wanted::Never;
        };
        // Stored and acknowledged, so nothing this Save still holds has to be
        // published first. A base in flight is selection's to judge.
        let source = &self.storage.source;
        if self.unstored(offered)
            || self.deferred.holds(offered)
            || source.located(std::iter::once(offered)).is_empty()
        {
            return Wanted::Never;
        }
        let mut open = Pending::default();
        for (place, earlier) in (at..).zip(&objects[at..next]) {
            match earlier.role() {
                // Selection ends the file, and never sees a file state that
                // is stored already or came before.
                ObjectRole::FileState => {
                    if shared.slot(place, earlier.id()).is_some() {
                        open.end_file();
                    }
                }
                ObjectRole::Chunk => {
                    if let Some(base) = earlier.predecessors().ids().next() {
                        open.offer(base == offered);
                    }
                }
                _ => {}
            }
        }
        if self.losing.certain(offered, open) {
            Wanted::Certain(slot, offered)
        } else if self.losing.certain(offered, open.lost_none()) {
            Wanted::Open
        } else {
            Wanted::Never
        }
    }

    /// What selection of `object` finds up to its trial against `offered`, and
    /// what it counts for that.
    fn find_trial(
        &mut self,
        object: &FinalizedObject,
        offered: ObjectId,
        last: Option<&Arc<StoredBase>>,
    ) -> StorageResult<(ChunkTrial, DeltaCounters)> {
        let storage = self.storage;
        let mut counts = DeltaCounters::default();
        let _site = storage.source.locate_site(LocateSite::Selection);
        let view = WaveSource {
            fetch: &storage.source,
            packer: &self.packer,
            signatures: &self.signatures,
            values: &self.values,
        };
        let capacities = storage.capacities();
        let mut input = SelectInput {
            connection: &view,
            capacities: &capacities,
            candidates: &mut self.candidates,
            depths: &mut self.depths,
            losing: &mut self.losing,
            packs: &mut self.packs,
            pool: &mut self.pool,
            groups: &mut self.groups,
            decode: &mut self.decode,
            chain: &mut self.chain,
            chain_total: &mut self.chain_total,
            signature: None,
            full: None,
            counters: &mut counts,
            profile: &mut self.profile,
        };
        let found = chunk_trial(&mut input, offered, object.canonical_len() as u64, last)?;
        Ok((found, counts))
    }

    /// The trial prepared for `object`, once its record is encoded; `None`
    /// when none was prepared. A trial no worker claimed, or one it gave back
    /// undone, is left to selection. The time the Save thread waits for a
    /// worker is charged as its trial. A base that could not be read is not
    /// asked for again: it fails the Save here, but for damage of one that
    /// selection leaves out untried.
    pub(crate) fn take_trial(
        &mut self,
        object: &FinalizedObject,
    ) -> StorageResult<Option<AheadTrial>> {
        let mut held = self.trials.held.iter();
        let Some(at) = held.position(|(held, _)| *held == object.id()) else {
            return Ok(None);
        };
        // Held in admission order: admission is past the ones before it.
        self.profile.index.trials_unused += self.trials.leave(at, self.ahead.as_deref());
        let Some((_, prepared)) = self.trials.held.pop_front() else {
            return Ok(None);
        };
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                let mut named = object.predecessors().ids().take(1);
                let tried = named.any(|base| self.losing.certain(base, Pending::default()));
                return match tried || call_failure(&error) {
                    true => Err(error),
                    false => Ok(None),
                };
            }
        };
        let mut trial = AheadTrial {
            found: prepared.found,
            counts: prepared.counts,
            record: None,
        };
        let (Some(shared), Some(slot)) = (self.ahead.as_ref(), prepared.slot) else {
            return Ok(Some(trial));
        };
        let started = Instant::now();
        let Some(tried) = shared.take_trial(slot) else {
            self.profile.index.trials_by_save += 1;
            return Ok(Some(trial));
        };
        SaveProfile::charge(&mut self.profile.delta_ns, started);
        let (record, wall) = tried?;
        match record {
            Some(_) => self.profile.index.trials_by_workers += 1,
            None => self.profile.index.trials_by_save += 1,
        }
        let encode_ns = &mut self.profile.off_thread.encode_ns;
        *encode_ns = encode_ns.saturating_add(wall);
        trial.record = record;
        Ok(Some(trial))
    }
}
