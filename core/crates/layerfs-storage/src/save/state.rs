//! One producer's bounded pending, framing and reconstruction state.
use super::publish::seal::Packer;
use crate::{
    encoding::{
        delta::{
            candidates::Candidates,
            losing::LosingBases,
            read::ChainCounters,
            select::{DeltaCounters, DepthCache},
        },
        pool::PoolReader,
        regions::RegionPool,
        CompressionWorkspace, DecompressionWorkspace, GroupCache,
    },
    error::StorageResult,
    location::SignatureRow,
    policy::{SAVE_DEFERRED_BYTES, SAVE_PENDING_BASE_BYTES},
    save::{
        prepare::{deferred::Deferred, resolved::Resolved},
        PendingBatch, SaveProfile,
    },
    storage::{Carried, Storage},
};
use layerfs_content::inode_leaf::INODE_VALUE_BYTES;
use std::{
    cell::{RefCell, RefMut},
    collections::BTreeMap,
    ops::{Deref, DerefMut},
};

/// Encode and decode regions of finished Saves, kept for the next Save
/// (F-043), as many as concurrent Saves need ([`RegionPool`]).
pub(super) static IDLE_ENCODE: RegionPool = RegionPool::new();
pub(super) static IDLE_DECODE: RegionPool = RegionPool::new();

/// A codec workspace built in a plain region.
pub(super) trait Region: Sized {
    fn fresh() -> StorageResult<Self>;
    fn in_region(region: Vec<u64>) -> StorageResult<Self>;
    fn into_region(self) -> Option<Vec<u64>>;
}
impl Region for CompressionWorkspace {
    fn fresh() -> StorageResult<Self> {
        Self::new()
    }
    fn in_region(region: Vec<u64>) -> StorageResult<Self> {
        Self::in_region(region)
    }
    fn into_region(self) -> Option<Vec<u64>> {
        Some(self.into_region())
    }
}
impl Region for DecompressionWorkspace {
    fn fresh() -> StorageResult<Self> {
        Self::new()
    }
    fn in_region(region: Vec<u64>) -> StorageResult<Self> {
        Self::in_region(region)
    }
    fn into_region(self) -> Option<Vec<u64>> {
        self.into_region()
    }
}

/// A Save's workspace; its region returns to `idle` when dropped.
pub(super) struct Kept<W: Region> {
    workspace: Option<W>,
    idle: &'static RegionPool,
}
impl<W: Region> Kept<W> {
    pub(super) fn new(idle: &'static RegionPool) -> StorageResult<Self> {
        let region = idle.borrow();
        // Made before the workspace, so a failed build still ends the borrow.
        let mut kept = Self {
            workspace: None,
            idle,
        };
        kept.workspace = Some(match region {
            Some(region) => W::in_region(region)?,
            None => W::fresh()?,
        });
        Ok(kept)
    }
}
impl<W: Region> Deref for Kept<W> {
    type Target = W;
    fn deref(&self) -> &W {
        self.workspace.as_ref().expect("workspace until drop")
    }
}
impl<W: Region> DerefMut for Kept<W> {
    fn deref_mut(&mut self) -> &mut W {
        self.workspace.as_mut().expect("workspace until drop")
    }
}
impl<W: Region> Drop for Kept<W> {
    fn drop(&mut self) {
        self.idle
            .give_back(self.workspace.take().and_then(W::into_region));
    }
}

/// Acknowledged admission and physical-selection counts; diagnostics, not timing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WriteOutcome {
    /// New object locators acknowledged by registration.
    pub inserted: u64,
    /// Exact canonical reuses, including first-wins races.
    pub reused: u64,
    /// New objects selected as FULL.
    pub full_records: u64,
    /// New objects selected as PREFIX.
    pub prefix_records: u64,
    /// Complete immutable packs acknowledged by registration.
    pub packs: u64,
    /// Canonical bytes of new acknowledged objects.
    pub canonical_bytes: u64,
    /// Complete newly published pack bodies, including first-wins race leftovers.
    pub stored_bytes: u64,
    /// Complete newly published metadata-domain pack bytes.
    pub metadata_bytes: u64,
    /// Actual pooled selection and value assignment counts, including race trials.
    pub pool: crate::save::PoolCounters,
    /// Actual payload delta selection counts and stored depths.
    pub delta: DeltaCounters,
}

pub(super) struct State<'a> {
    pub(super) storage: &'a Storage,
    pub(super) pending: PendingBatch,
    pub(super) candidates: RefMut<'a, Candidates>,
    pub(super) signatures: RefCell<BTreeMap<usize, SignatureRow>>,
    pub(super) packer: Packer,
    pub(super) compression: Kept<CompressionWorkspace>,
    pub(super) decode: Kept<DecompressionWorkspace>,
    pub(super) groups: GroupCache,
    pub(super) packs: crate::encoding::PackCache,
    pub(super) pool: PoolReader,
    /// Canonical bytes this Save resolved, within a byte bound.
    pub(super) resolved: Resolved,
    /// Canonical bytes of whole-file objects this Save stored FULL, within
    /// [`crate::policy::SAVE_PENDING_BASE_BYTES`]: the bases the
    /// similarity ring may propose before they are published (#810).
    pub(super) stored_full: Resolved,
    /// Whole-file objects waiting for this Save to publish their delta base.
    pub(super) deferred: Deferred,
    /// Unsent records whose delta base is in a wave in flight.
    pub(super) unsettled: super::publish::unsettled::Unsettled,
    /// Values this Save assigned and has not published yet, by ordinal.
    pub(super) values: BTreeMap<u32, [u8; INODE_VALUE_BYTES]>,
    /// Fingerprint of each value this Save assigned and the ordinal it got.
    /// A candidate filter only: full value bytes decide equality.
    pub(super) value_memo: BTreeMap<u64, u32>,
    pub(super) pool_stats: crate::save::PoolCounters,
    pub(super) next_ordinal: u64,
    pub(super) ordinal_end: u64,
    /// Set by `Save::finish`: the last publication releases the ordinal
    /// tail past the prefix the handle keeps.
    pub(super) finishing: bool,
    pub(super) captured_output: bool,
    /// Every publication of this Save goes through the provider's fenced
    /// flight where it is eligible, with the ordinary publication's custody
    /// (`Save::publishing_in_flights`, #818 I3c). Keeps no payloads.
    pub(super) flights: bool,
    pub(super) depths: DepthCache,
    pub(super) losing: LosingBases,
    pub(super) chain: ChainCounters,
    pub(super) chain_total: ChainCounters,
    pub(super) delta: DeltaCounters,
    pub(super) profile: SaveProfile,
    /// The handle's locates by site when this Save began (#414).
    pub(super) locates_start: crate::save::LocateSites,
    /// The handle's Store waits when this Save began (#414).
    pub(super) waits_start: crate::save::PortWaits,
    pub(super) outcome: WriteOutcome,
    pub(super) next_pack: i64,
    pub(super) pack_end: i64,
    /// The ordinal release attached to a publication not acknowledged yet:
    /// its end is the block's while the release has not applied.
    pub(super) unapplied_release: Option<(u32, usize)>,
    /// A write of this Save (a reservation or a publication) ended with an
    /// unknown outcome: an unfinished Save then keeps no id for the handle.
    pub(super) write_uncertain: bool,
    /// The captured wave sent on the publication peer and not yet
    /// acknowledged (#342); its batch is held for this handle's reads.
    pub(super) in_flight: std::collections::VecDeque<super::publish::register::InFlight>,
    /// Answers once the last wave sent on a peer ended, whether it
    /// committed: the next wave commits only after it (#342).
    pub(super) wave_chain: Option<std::sync::mpsc::Receiver<bool>>,
    /// This Save's publication peers, one per in-flight slot, opened on
    /// first use and owned by this Save alone (#342): dropped, they close.
    pub(super) peers: Vec<Option<std::sync::Arc<dyn crate::port::PackPersistence>>>,
    /// The current membership slice's FULL records, encoded by workers
    /// while it is admitted (`prepare/ahead.rs`, #342).
    pub(super) ahead: Option<std::sync::Arc<super::prepare::ahead::Shared>>,
    /// The current page's chunk trials prepared ahead (`prepare/trials.rs`).
    pub(super) trials: super::prepare::trials::Trials,
    /// Experimental chunk content-similarity mode (#310).
    pub(super) chunk_sim_mode: crate::encoding::delta::chunk_index::ChunkSimilarityMode,
    /// Borrowed in-memory independent-chunk ring (allocated only when mode != Off).
    pub(super) chunk_index: RefMut<'a, Option<crate::encoding::delta::chunk_index::ChunkIndex>>,
}
impl<'a> State<'a> {
    pub(super) fn new(storage: &'a Storage) -> StorageResult<Self> {
        // The candidate ring loads at its first use, not here (#352 record
        // 034, S1-b; `Candidates::ensure_loaded`).
        let mut held = storage
            .candidates
            .try_borrow_mut()
            .map_err(|_| crate::StorageError::Integrity("one save per storage handle"))?;
        let ring = match held.take() {
            Some(ring) => ring,
            None => Candidates::new()?,
        };
        let mut candidates = RefMut::map(held, |held| held.insert(ring));
        candidates.begin_save();
        let chunk_sim_mode = storage.policy().chunk_similarity_mode();
        let mut chunk_index = storage
            .chunk_index
            .try_borrow_mut()
            .map_err(|_| crate::StorageError::Integrity("one save per storage handle"))?;
        if chunk_sim_mode != crate::encoding::delta::chunk_index::ChunkSimilarityMode::Off {
            match chunk_index.as_mut() {
                None => {
                    *chunk_index = Some(
                        crate::encoding::delta::chunk_index::ChunkIndex::with_mode(chunk_sim_mode),
                    );
                }
                Some(ring) if ring.mode() != chunk_sim_mode => ring.reset(chunk_sim_mode),
                Some(_) => {}
            }
        }
        let Carried {
            pages: resolved,
            pool,
        } = storage.take_carried();
        let (packs, groups) = storage.reads.take();
        let mut state = Self {
            storage,
            pending: PendingBatch::new(storage.capacities()),
            candidates,
            chunk_sim_mode,
            chunk_index,
            signatures: RefCell::new(BTreeMap::new()),
            packer: Packer::new(),
            compression: Kept::new(&IDLE_ENCODE)?,
            decode: Kept::new(&IDLE_DECODE)?,
            groups,
            packs,
            pool,
            resolved,
            stored_full: Resolved::new(SAVE_PENDING_BASE_BYTES),
            deferred: Deferred::new(SAVE_DEFERRED_BYTES),
            unsettled: Default::default(),
            values: BTreeMap::new(),
            value_memo: BTreeMap::new(),
            pool_stats: crate::save::PoolCounters::default(),
            next_ordinal: 0,
            ordinal_end: 0,
            finishing: false,
            captured_output: false,
            flights: false,
            depths: DepthCache::new(),
            losing: LosingBases::new(),
            chain: ChainCounters::default(),
            chain_total: ChainCounters::default(),
            delta: DeltaCounters::default(),
            profile: SaveProfile::default(),
            locates_start: storage.source.locate_sites(),
            waits_start: storage.source.port_waits(),
            outcome: WriteOutcome::default(),
            unapplied_release: None,
            write_uncertain: false,
            in_flight: std::collections::VecDeque::new(),
            wave_chain: None,
            peers: vec![None; super::publish::register::IN_FLIGHT],
            ahead: None,
            trials: Default::default(),
            next_pack: 0,
            pack_end: 0,
        };
        state.reserve_initial()?;
        Ok(state)
    }
}
