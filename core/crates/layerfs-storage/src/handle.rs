//! Engine-independent two-port handle and shared bounded physical indexes.

use crate::{
    encoding::{delta::candidates::Candidates, pool::PoolReader, GroupCache, PackCache},
    policy::SAVE_CHAIN_MEMO_BYTES,
    save::{prepare::resolved::Resolved, Save},
};
use crate::{
    error::StorageResult,
    policy::{StorageCapacities, StoragePolicy},
    port::PackPersistence,
    read::{Diagnostics, Fetch, Reader},
};
use std::{
    cell::{Cell, RefCell},
    sync::Arc,
};

/// C2's immutable-body path, independent of engines and history.
pub struct Storage {
    pub(crate) source: Fetch,
    pub(crate) work: crate::save::Work,
    policy: StoragePolicy,
    capacities: StorageCapacities,
    /// The signature ring, made at this handle's first Save: one that only
    /// reads has none.
    pub(crate) candidates: RefCell<Option<Candidates>>,
    /// In-memory independent-chunk similarity ring (#310); `None` when disabled.
    pub(crate) chunk_index: RefCell<Option<crate::encoding::delta::chunk_index::ChunkIndex>>,
    pub(crate) reservations: crate::ReservationBlocks,
    /// The unused pack ids and ordinals of the last Save that finished on
    /// this handle, which the next Save uses before it reserves (#768).
    pub(crate) kept: Cell<Option<crate::save::IdBlock>>,
    /// Whether a finished Save keeps [`crate::policy::KEPT_ORDINALS`] unused
    /// ordinals for the next one ([`Self::keeping_ordinals`]).
    pub(crate) keeps_ordinals: bool,
    /// What one Commit's Saves read, while it carries it from one Save to its
    /// reader and its next Save ([`Self::carrying_pages`]).
    pub(crate) carried: RefCell<Option<Carried>>,
    /// The packs and decoded groups the last finished Save read, for the
    /// reader that continues it and the next Save
    /// ([`crate::policy::KEPT_READ_BYTES`]).
    pub(crate) reads: RefCell<(PackCache, GroupCache)>,
    /// For tests only ([`Self::set_trial_gate`]).
    #[cfg(feature = "trial-fault")]
    pub(crate) trial_gate: RefCell<Option<TrialGate>>,
}
/// What an encode worker runs once it has claimed the trial of the chunk
/// named, before it works on it.
#[cfg(feature = "trial-fault")]
pub type TrialGate = Arc<dyn Fn(layerfs_content::ObjectId) + Send + Sync>;
/// The caches one finished Save hands on.
pub(crate) struct Carried {
    /// The canonical pages it resolved.
    pub(crate) pages: Resolved,
    /// Its pooled reader: stored values and authenticated chain elements.
    pub(crate) pool: PoolReader,
}
impl Carried {
    /// A Save's caches, empty.
    pub(crate) fn new() -> Self {
        Self {
            pages: Resolved::of_save(),
            pool: PoolReader::with_chain_memo(SAVE_CHAIN_MEMO_BYTES),
        }
    }
}
/// Carries resolved pages until it is dropped ([`Storage::carrying_pages`]).
#[must_use]
pub struct CarriedPages<'a>(&'a Storage);
impl Drop for CarriedPages<'_> {
    fn drop(&mut self) {
        self.0.carried.replace(None);
    }
}
impl Storage {
    /// Opens one handle with an acknowledged persisted policy. No service bootstrap.
    pub fn new(metadata: Arc<dyn PackPersistence>) -> StorageResult<Self> {
        Self::with_reservations(metadata, crate::ReservationBlocks::default())
    }
    /// Opens one producer handle with explicitly selected allocation windows.
    pub fn with_reservations(
        metadata: Arc<dyn PackPersistence>,
        reservations: crate::ReservationBlocks,
    ) -> StorageResult<Self> {
        let reservations = reservations.validate()?;
        let source = Fetch::new(metadata);
        source.note(|c| c.policy += 1);
        let policy = source.metadata.policy()?.validated()?;
        let capacities = StorageCapacities::from_policy(policy)?
            .with_publication_bytes(source.metadata.publication_bytes())?;
        source.capacities.set(Some(capacities));
        Ok(Self {
            source,
            work: crate::save::Work::default(),
            policy,
            capacities,
            candidates: RefCell::new(None),
            chunk_index: RefCell::new(None),
            reservations,
            kept: Cell::new(None),
            keeps_ordinals: false,
            carried: RefCell::new(None),
            reads: RefCell::default(),
            #[cfg(feature = "trial-fault")]
            trial_gate: RefCell::new(None),
        })
    }
    /// A handle whose finished Saves keep up to
    /// [`crate::policy::KEPT_ORDINALS`] unused ordinals for its next Save,
    /// so a small next Save reserves nothing (#768). For a handle its owner
    /// keeps between Saves; that owner returns them with
    /// [`Self::release_kept_ordinals`] before it drops the handle in order.
    /// Any other handle's finish releases every unused ordinal, as before
    /// #768. Unused pack ids are kept either way (never reused, no release).
    #[must_use]
    pub fn keeping_ordinals(mut self) -> Self {
        self.keeps_ordinals = true;
        self
    }
    /// Overrides the in-memory chunk delta similarity mode (#310) without
    /// altering the Store's persisted policy.
    #[must_use]
    pub fn with_chunk_similarity_mode(
        mut self,
        mode: crate::encoding::delta::chunk_index::ChunkSimilarityMode,
    ) -> Self {
        self.policy = self.policy.with_chunk_similarity_mode(mode);
        self
    }
    /// Saves of this handle spill the packs they drop from memory to
    /// `spills` (#414, [`crate::policy::SAVE_SPILL_BYTES`]) and read them
    /// back from there; without it they read them from the Store again.
    #[must_use]
    pub fn spilling_packs(mut self, spills: Arc<dyn crate::port::PackSpills>) -> Self {
        self.source.spills = Some(spills);
        self
    }
    /// A Workspace Commit's kept producer holds authoritative inode locators
    /// through repeated walks on a backend that batches remote chain reads.
    #[must_use]
    pub fn retaining_inode_locators(mut self) -> Self {
        self.source.retain_inode_locators();
        self
    }
    /// Shares with the Store's other readers that hold `places` where whole
    /// files lie (#412), so a file one of them located for its length is read
    /// by any other without a second locate. For the readers of one Store on
    /// a provider that names its generation
    /// (`PackPersistence::captured_locator_generation`); with any other the
    /// table stays unused.
    #[must_use]
    pub fn sharing_places(mut self, places: Arc<crate::read::SharedPlaces>) -> Self {
        self.source.places = Some(places);
        self
    }
    /// Returns the ordinals this handle kept from its last finished Save
    /// (#768): one publication of their release, which rewinds the Store's
    /// counter only while it still ends them (nothing was reserved after
    /// them), as a finish's release does. One attempt, never repeated: the
    /// ordinals leave the handle first, so a refused or uncertain release
    /// loses them and never reuses them. Nothing is sent when the handle
    /// keeps none (no finished Save, a Save open or dropped unfinished, or
    /// already returned). The kept pack ids stay with the handle.
    pub fn release_kept_ordinals(&self) -> StorageResult<()> {
        let Some(mut block) = self.kept.take() else {
            return Ok(());
        };
        let release = block.take_ordinals();
        self.kept.set(Some(block));
        let Some(range) = release else {
            return Ok(());
        };
        self.source.note(|c| c.publish += 1);
        self.source.metadata.publish(&crate::port::Publication {
            release_ordinals: Some(range),
            ..Default::default()
        })?;
        Ok(())
    }
    /// The end of the ordinals this handle keeps (one past the last), or
    /// `None` when it keeps none. Ordinal blocks are reserved in increasing
    /// order, so of several handles only the one whose kept ordinals end
    /// last can still end the Store's counter and be rewound by
    /// [`Self::release_kept_ordinals`].
    pub fn kept_ordinal_end(&self) -> Option<u64> {
        let block = self.kept.take();
        let end = block.as_ref().and_then(crate::save::IdBlock::ordinal_end);
        self.kept.set(block);
        end
    }
    /// Persisted, validated storage policy.
    pub const fn policy(&self) -> StoragePolicy {
        self.policy
    }
    /// Existing canonical, pack, wave and chain bounds under that policy.
    pub const fn capacities(&self) -> StorageCapacities {
        self.capacities
    }
    /// Begins one producer's bounded save. Separate handles may write concurrently.
    pub fn begin_save(&self) -> StorageResult<Save<'_>> {
        Save::new(self)
    }
    /// Creates an operation-owned authenticated reader with bounded caches.
    pub fn reader(&self) -> StorageResult<Reader<'_>> {
        Reader::new(self, false)
    }
    /// A reader that continues the latest Save's operation: besides its own
    /// bounded caches it may read the metadata pack bodies and inode values
    /// this handle's Saves published instead of fetching them back, and the
    /// pages a Commit carries ([`Self::carrying_pages`]). It starts with the
    /// packs that Save read, and hands them on ([`Reader::leave`]).
    /// Everything it returns is authenticated as by [`Self::reader`].
    pub fn reader_after_save(&self) -> StorageResult<Reader<'_>> {
        Reader::new(self, true)
    }
    /// Until the guard drops, a Save also keeps the inode pages it writes
    /// among those it resolved, and one that finishes hands them (at most
    /// [`crate::policy::SAVE_RESOLVED_CACHE_BYTES`]) to the readers that
    /// continue it and then to the next Save, which would read them from the
    /// Store again (#1409). A page written as a delta on a page the Save had
    /// yet to publish is not handed on: that one may have lost to another
    /// writer's copy, so a reader of the Commit that needs the page rebuilds it
    /// as it was stored, and fails if it cannot. The merge, the logical count
    /// and the binding hints of one Commit walk the same inode pages. The cache
    /// moves, so no second copy exists. It only answers reads, by identity: what
    /// a Save refers to is still proved against the Store. The next Save also
    /// gets the values and authenticated chain elements of the Save's pooled
    /// reader, so the page of another Commit written against one of these is
    /// rebuilt from it. A Save that does not finish drops everything. Until the guard
    /// drops, these caches (within a Save's own bounds) live on after the
    /// last Save, for the reads that follow it.
    pub fn carrying_pages(&self) -> CarriedPages<'_> {
        self.carried.replace(Some(Carried::new()));
        CarriedPages(self)
    }
    /// Whether a Commit carries pages ([`Self::carrying_pages`]).
    pub(crate) fn carries_pages(&self) -> bool {
        self.carried.borrow().is_some()
    }
    /// The caches the next Save starts with.
    pub(crate) fn take_carried(&self) -> Carried {
        let mut carried = self.carried.borrow_mut();
        (carried.as_mut()).map_or_else(Carried::new, |kept| std::mem::replace(kept, Carried::new()))
    }
    /// Keeps a finished Save's caches, when they are carried.
    pub(crate) fn carry(&self, pages: &mut Resolved, pool: &mut PoolReader) {
        if let Some(carried) = self.carried.borrow_mut().as_mut() {
            *carried = Carried {
                pages: pages.take_settled(),
                pool: std::mem::take(pool).handed_on(),
            };
        }
    }
    /// Keeps what a finished Save, or the reader that continued it, read of
    /// the Store's packs for the next of them on this handle, within
    /// [`crate::policy::KEPT_READ_BYTES`] each.
    pub(crate) fn leave_reads(&self, packs: PackCache, mut groups: GroupCache) {
        let limit = crate::policy::KEPT_READ_BYTES;
        let kept = groups.shrink(limit).and_then(|()| packs.handed_on(limit));
        self.reads
            .replace(kept.map_or_else(|_| Default::default(), |packs| (packs, groups)));
    }
    /// Drops the packs the last finished Save left to the next one: for an
    /// owner that keeps the handle at rest beside many others.
    pub fn forget_reads(&self) {
        self.reads.take();
    }
    /// Bounded recent and cumulative save-stage wall observations.
    pub fn save_work(&self) -> crate::save::SaveHistory {
        self.work.snapshot()
    }
    /// For tests and benches only: a stale delta-chain hint fails as
    /// `Integrity("delta chain hint")` instead of falling back to a
    /// level-by-level read, so a broken hint invariant fails a check (#758).
    pub fn set_strict_hints(&self, strict: bool) {
        self.source.strict_hints.set(strict);
    }
    /// For tests only: whether a Save stores a base of its own before it
    /// chooses a delta on it (the default). Off, only the check at
    /// publication keeps such a delta out of the Store (#1439).
    pub fn set_save_settles(&self, settles: bool) {
        self.source.save_settles.set(settles);
    }
    /// For tests only: before every `nth` check of a delta's base all the Save
    /// made is stored, as where a choice is kept across a landing (#1439); 0
    /// never.
    pub fn set_lands_late(&self, nth: u32) {
        self.source.lands_late.set((nth, 0));
    }
    /// Cumulative operation counts, labelled diagnostics; no timing claims.
    pub fn diagnostics(&self) -> Diagnostics {
        self.source.counters()
    }
    /// For tests only: `gate` runs on each encode worker that has claimed a
    /// chunk's trial, so a test can hold it there.
    #[cfg(feature = "trial-fault")]
    pub fn set_trial_gate(&self, gate: TrialGate) {
        self.trial_gate.replace(Some(gate));
    }
}
