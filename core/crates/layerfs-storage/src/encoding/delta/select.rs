//! Candidate eligibility, one prefix trial and complete-cost selection.
//!
//! A missing object starts from a prepared compressed FULL alternative. A PREFIX
//! trial happens only when exactly one eligible candidate is acquired under the
//! role's depth, work and memory policy, and the selection compares the complete
//! framed record cost including the base identity. A candidate that is absent or
//! ineligible selects FULL by policy.
//!
//! A candidate whose chain is at the role's depth cap, or would exceed a work
//! budget with the new object on it (judged from the chain's stored sizes), is
//! replaced by the FULL root of that chain (#89): the one trial runs against the
//! root, so a chain that outgrows its limits restarts at depth one instead of
//! storing FULL again. Only the base changes; every stored record is the PREFIX
//! form a reader already accepts, under the same budgets. A base that is itself
//! FULL and still does not fit stores FULL: alone, judged from its stored size
//! before reconstruction, or with the new object on it, judged once it is
//! acquired and authenticated. A codec, allocation or read failure is returned as
//! a failure and never becomes an alternative representation.
//!
//! A re-based trial keeps its PREFIX only when the record is at most half the
//! object's FULL record ([`rebased_delta_kept`], #758): the root delta is the one
//! record of a chain whose base can be any number of versions older than its
//! target, so without a limit it grows as the object drifts, and every read of
//! the chain pays it. Past half, the FULL repays its extra stored bytes within
//! one read and starts a new chain. A trial against the named candidate, even a
//! FULL one, is one version's change and is not limited.
//!
//! A chunk offered a base that its last trials in this Save all lost against,
//! or won by less than 1/8 of the FULL record, is stored FULL without a trial,
//! with retries at doubling gaps ([`LosingBases`]): an incompressible append
//! pays a few trials, not one per chunk. So is a chunk of a file whose last
//! trials all stored FULL, whatever their bases: new bytes written at many
//! places of a file are each offered the chunk they replace, and pay a few
//! reads and trials, not one per place. A trial that stored a PREFIX, however
//! small its saving, ends the file's run: old bytes that help keep their
//! deltas (rule D).

use std::collections::BTreeMap;

use crate::location::Source;

use layerfs_content::{ObjectId, ObjectRole};

use crate::encoding::codec::{CompressionWorkspace, DecompressionWorkspace};
use crate::encoding::delta::candidates::{signature, Candidates};
use crate::encoding::delta::full::{encode_full, encode_prefix, raw_payload, EncodedRecord};
use crate::encoding::delta::losing::{LosingBases, LOSING_BASE_MIN_SAVING};
use crate::encoding::delta::read::{ChainBases, ChainCounters, ChainEdge};
use crate::encoding::delta::trial::{acquire_trial, chain_cost, AheadTrial, ChunkTrial};
use crate::encoding::limits;
use crate::error::{StorageError, StorageResult};
use crate::location::ObjectLocation;
use crate::pack::layout::PackLane;
use crate::policy::StorageCapacities;
use crate::save::SaveProfile;
use layerfs_content::MAXIMUM_DELTA_MAX_DEPTH;
use std::time::Instant;

/// Live entries of the per-save chain-depth cache.
const DEPTH_CACHE_ENTRIES: usize = 4_096;

/// What selection chose. A delta whose base then lost to another writer may be
/// stored again FULL (`save/publish/unsettled.rs`): these counts keep the
/// choice, the Save's outcome (`full_records`, `prefix_records`) and the third
/// of `IndexProfile::unsettled` say what was stored.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DeltaCounters {
    /// Objects whose FULL alternative was prepared.
    pub prepared_full: u64,
    /// PREFIX trials attempted.
    pub trials: u64,
    /// Objects stored as a PREFIX record.
    pub prefix_selected: u64,
    /// Trials that lost the cost comparison and stored FULL.
    pub full_losses: u64,
    /// Objects for which no candidate was supplied or found.
    pub no_candidate: u64,
    /// Supplied or cached candidates that were absent from storage.
    pub absent_candidates: u64,
    /// Candidates present but ineligible under the depth or role policy.
    pub ineligible_candidates: u64,
    /// Candidates refused because the resulting chain would exceed its budget.
    pub work_exceeded: u64,
    /// Candidates whose chain already reached the role's depth cap. Their chain
    /// root is the base instead (`rebased`).
    pub depth_capped: u64,
    /// Candidates replaced by the FULL root of their chain, because that chain
    /// reached the depth cap or would exceed a work budget with the new object on
    /// it (#89). The one trial runs against the root.
    pub rebased: u64,
    /// Re-based trials the half-FULL rule turned into FULL ([`rebased_delta_kept`]):
    /// the PREFIX record was shorter than the FULL record, so it would have been
    /// stored, but longer than half of it. A re-based PREFIX that is not shorter
    /// loses the comparison anyway and is not counted here. Each firing also
    /// counts in `full_losses`. `BranchCounters::rebased_full` counts the same
    /// for program pages.
    pub rebased_full: u64,
    /// Chunk candidates not tried because this Save's trials against the same
    /// base, or in the same file, kept losing ([`LosingBases`]); each stored
    /// FULL without a trial.
    pub losing_skipped: u64,
    /// Bases this Save counted below the cap and whose own read found them at
    /// the cap or past it (#1477): nobody could read a delta on one, so none is
    /// tried and the object is stored FULL. The count was wrong; nothing is
    /// known to make it so, and this is 0. Each also counts in `work_exceeded`,
    /// where alone a base over a byte budget counts.
    pub counted_short: u64,
    /// Whole-file objects stored, by chain depth (FULL is 0).
    pub whole_file_depths: DepthHistogram,
    /// Chunk objects stored, by chain depth (FULL is 0).
    pub chunk_depths: DepthHistogram,
    /// Inode-table branch selection, apart from the payload counts above.
    pub branch: super::program_page::BranchCounters,
    /// Directory leaf and branch selection (#92), apart from the payload counts.
    pub directory: super::program_page::BranchCounters,
    /// Extent leaf and branch selection (#92), apart from the payload counts.
    pub extent: super::program_page::BranchCounters,
}

/// Stored objects by dependency-chain depth: slot `d` counts depth `d`, and the
/// last slot counts every depth at or above it.
pub type DepthHistogram = [u64; DEPTH_SLOTS];
/// Slots of a [`DepthHistogram`].
pub const DEPTH_SLOTS: usize = 32;

impl DeltaCounters {
    /// Adds `other` to these counts.
    pub fn accumulate(&mut self, other: &Self) {
        for (total, value) in [
            (&mut self.prepared_full, other.prepared_full),
            (&mut self.trials, other.trials),
            (&mut self.prefix_selected, other.prefix_selected),
            (&mut self.full_losses, other.full_losses),
            (&mut self.no_candidate, other.no_candidate),
            (&mut self.absent_candidates, other.absent_candidates),
            (&mut self.ineligible_candidates, other.ineligible_candidates),
            (&mut self.work_exceeded, other.work_exceeded),
            (&mut self.depth_capped, other.depth_capped),
            (&mut self.rebased, other.rebased),
            (&mut self.rebased_full, other.rebased_full),
            (&mut self.losing_skipped, other.losing_skipped),
            (&mut self.counted_short, other.counted_short),
        ] {
            *total = total.saturating_add(value);
        }
        add_depths(&mut self.whole_file_depths, &other.whole_file_depths);
        add_depths(&mut self.chunk_depths, &other.chunk_depths);
        self.branch.accumulate(&other.branch);
        self.directory.accumulate(&other.directory);
        self.extent.accumulate(&other.extent);
    }

    /// Counts one stored payload object of `role` at chain `depth`.
    fn note_depth(&mut self, role: ObjectRole, depth: u8) {
        let histogram = match role {
            ObjectRole::Chunk => &mut self.chunk_depths,
            _ => &mut self.whole_file_depths,
        };
        note_depth(histogram, depth);
    }
}

/// Counts one object at chain `depth` in `histogram`.
pub fn note_depth(histogram: &mut DepthHistogram, depth: u8) {
    let slot = usize::from(depth).min(DEPTH_SLOTS - 1);
    histogram[slot] = histogram[slot].saturating_add(1);
}

/// Adds `other` to `total`, slot by slot.
pub fn add_depths(total: &mut DepthHistogram, other: &DepthHistogram) {
    for (total, value) in total.iter_mut().zip(other) {
        *total = total.saturating_add(*value);
    }
}

/// Depth and work cost of one object's dependency chain.
///
/// `canonical` and `encoded` are exactly what a read of that object charges its
/// chain budgets: the object itself and every dependency, so a producer can refuse
/// to create a dependency a later read could not reconstruct.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChainCost {
    /// Dependency edges below this object.
    pub depth: u8,
    /// Canonical bytes of this object and its dependencies.
    pub canonical: u64,
    /// Stored record bytes of this object and its dependencies. A pooled metadata
    /// chain reports none here: its reader keeps its own account.
    pub encoded: u64,
}

/// Bounded per-save cache of dependency depths and chain costs.
#[derive(Debug, Default)]
pub struct DepthCache {
    costs: BTreeMap<ObjectId, ChainCost>,
}

impl DepthCache {
    /// Empty cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Live entries held.
    pub fn len(&self) -> usize {
        self.costs.len()
    }

    /// True when no cost is cached yet.
    pub fn is_empty(&self) -> bool {
        self.costs.is_empty()
    }

    /// True when `id`'s cost is cached.
    pub fn knows(&self, id: ObjectId) -> bool {
        self.costs.contains_key(&id)
    }

    /// Depth of `id` in its dependency chain, or `None` when it is not stored.
    pub fn depth_of<F>(
        &mut self,
        connection: &dyn Source,
        workspace: &mut DecompressionWorkspace,
        id: ObjectId,
        base_of: F,
    ) -> StorageResult<Option<u8>>
    where
        F: FnMut(
            &dyn Source,
            &mut DecompressionWorkspace,
            &ObjectLocation,
        ) -> StorageResult<ChainEdge>,
    {
        Ok(self
            .cost_of(connection, workspace, id, base_of)?
            .map(|cost| cost.depth))
    }

    /// Depth and work cost of `id`'s chain, or `None` when it is not stored.
    ///
    /// The walk is iterative and bounded by the profile maximum. A longer
    /// chain is refused (`limits::COUNT_DEPTH`), also where a cached count ends it.
    pub fn cost_of<F>(
        &mut self,
        connection: &dyn Source,
        workspace: &mut DecompressionWorkspace,
        id: ObjectId,
        mut base_of: F,
    ) -> StorageResult<Option<ChainCost>>
    where
        F: FnMut(
            &dyn Source,
            &mut DecompressionWorkspace,
            &ObjectLocation,
        ) -> StorageResult<ChainEdge>,
    {
        // Each element's identity, canonical length and stored record width, and
        // whether its cost may be kept under its identity.
        let mut path: Vec<(ObjectId, u64, u64, bool)> = Vec::new();
        let mut current = id;
        // Whether the walk stopped on an **already cached** cost rather than on
        // the chain root. The cached entry is not pushed onto `path`, but the
        // edge from the first walked element to it is real, and the arithmetic
        // below has to count it.
        let mut cached_edge = 0_u8;
        let mut child: Option<ObjectLocation> = None;
        let cost = loop {
            if path.iter().any(|(id, ..)| *id == current) {
                return Err(StorageError::Integrity("dependency cycle"));
            }
            // A cached cost may be that of this Save's own record; this walk
            // goes on through another writer's of it, whose cost is not kept:
            // until this Save's is stored, the identity means that one (#1439).
            let crossed = child.is_some_and(|child| connection.crosses(&child, current));
            if let Some(cost) = self.costs.get(&current).copied().filter(|_| !crossed) {
                cached_edge = 1;
                break cost;
            }
            let location = match &child {
                None => connection.location(current, i64::MAX)?,
                Some(child) => connection.chain_base(child, current, i64::MAX)?,
            };
            let Some(location) = location else {
                return Ok(None);
            };
            path.push((current, location.canonical_length as u64, 0, !crossed));
            child = Some(location);
            // A chain of depth `d` has `d + 1` records, and the deepest supported
            // chain is exactly `MAXIMUM_DELTA_MAX_DEPTH` deep: the walk bound has to
            // admit that record, or the deepest chain a policy accepts could not be
            // used as a base at all.
            if path.len() > usize::from(MAXIMUM_DELTA_MAX_DEPTH) + 1 {
                return Err(StorageError::Integrity(limits::COUNT_DEPTH));
            }
            let edge = base_of(connection, workspace, &location)?;
            if let Some(last) = path.last_mut() {
                last.2 = edge.width;
            }
            match edge.base {
                Some(base) => current = base,
                None => {
                    break ChainCost {
                        depth: 0,
                        canonical: 0,
                        encoded: 0,
                    }
                }
            }
        };
        // The walk stopped either at the chain root (`cost` zero, which is already
        // the root's own depth) or at an already known cost (that object's depth).
        // Recording walks back up the path, so the deepest element keeps the depth
        // it actually has and each ancestor below it adds exactly one edge.
        //
        // `cached_edge` is that edge, and leaving it out recorded **every level of
        // a cache-hit walk one edge short**. The consequence was not a cosmetic
        // one: a producer that respected `whole_file_delta_max_depth` could still
        // make the writer build a chain one edge deeper than the policy permits,
        // and the reader — which refuses exactly edges greater than the cap —
        // then refused the Store's own output. Measured on the retained-history
        // lane: the faithful model aborts with `Integrity("dependency chain
        // depth")` at the default policy and again with the driver declaring no
        // base deeper than 8. The bounds were consistent; the measurement was not.
        let edges = path.len() + usize::from(cost.depth) + usize::from(cached_edge);
        if edges > usize::from(MAXIMUM_DELTA_MAX_DEPTH) + 1 {
            return Err(StorageError::Integrity(limits::COUNT_DEPTH));
        }
        let mut level = cost;
        let mut result = cost;
        for (position, (id, own, width, kept)) in path.iter().rev().enumerate() {
            let depth = cost
                .depth
                .saturating_add(cached_edge)
                .saturating_add(u8::try_from(position).unwrap_or(u8::MAX));
            level = ChainCost {
                depth,
                canonical: level.canonical.saturating_add(*own),
                encoded: level.encoded.saturating_add(*width),
            };
            if *kept {
                self.record(*id, level);
            }
            result = level;
        }
        Ok(Some(result))
    }

    /// Records the depth and chain cost of one identity.
    pub fn record(&mut self, id: ObjectId, cost: ChainCost) {
        if self.costs.len() >= DEPTH_CACHE_ENTRIES {
            // Bounded live capacity: the cache is dropped whole rather than grown.
            self.costs.clear();
        }
        self.costs.insert(id, cost);
    }
}

/// A re-based delta is kept only when its record is at most 1/`REBASED_DELTA_DIVISOR`
/// of the object's FULL record (#758).
///
/// The bound it keeps: the anchor of a re-based chain, its root plus the one delta
/// against it, costs a read at most the root's FULL plus half the target's FULL
/// (1.5 FULL records for equal sizes), instead of up to two. Storing the FULL
/// costs `full - delta` more bytes once and saves about `delta` on every later
/// read through that record, so it repays itself within one read exactly when
/// `delta > full / 2`. The fraction is fixed: it never depends on sizes, counts,
/// history or engine.
pub const REBASED_DELTA_DIVISOR: usize = 2;

/// True when a delta record of `delta` bytes against a re-based chain root is
/// kept over the FULL record of `full` bytes ([`REBASED_DELTA_DIVISOR`]). Both are
/// stored record lengths, the quantities the selection's own comparison uses.
pub fn rebased_delta_kept(delta: usize, full: usize) -> bool {
    delta.saturating_mul(REBASED_DELTA_DIVISOR) <= full
}

/// Everything one selection needs besides the object itself.
pub struct SelectInput<'a> {
    /// Bounded physical source for candidate lookup and base reconstruction.
    pub connection: &'a dyn Source,
    /// Accepted capacities: frames, depths and chain budgets.
    pub capacities: &'a StorageCapacities,
    /// Admitted-FULL winner cache.
    pub candidates: &'a mut Candidates,
    /// Bounded chain-depth cache.
    pub depths: &'a mut DepthCache,
    /// Chunk bases, and the file, whose trials keep losing in this Save.
    pub losing: &'a mut LosingBases,
    /// Pack bodies this operation already read, bounded by
    /// [`crate::policy::DEPENDENCY_PACK_CACHE_BYTES`] and released wholesale when
    /// the next body would cross it.
    pub packs: &'a mut crate::encoding::PackCache,
    /// The operation's pooled metadata reader.
    ///
    /// A selection of a non-pooled role never reaches the pooled branch, but the
    /// resolver it builds takes the reader from its caller rather than making one:
    /// a reader whose lifetime is one leaf cannot serve the next leaf, and the
    /// operation already owns one. See [`super::read::BodyCaches`].
    pub pool: &'a mut crate::encoding::pool::PoolReader,
    /// Decoded value-group cache reused across metadata delta checks in this Save.
    pub groups: &'a mut crate::encoding::GroupCache,
    /// Decode workspace for base reconstruction.
    pub decode: &'a mut DecompressionWorkspace,
    /// Work performed while acquiring the base just resolved.
    pub chain: &'a mut ChainCounters,
    /// Work performed while acquiring every base of this operation.
    ///
    /// A resolver reports one chain, so the operation's total is accumulated here
    /// as each acquisition completes; `chain` keeps the value of the chain just
    /// resolved, which is what the budget check below compares against.
    pub chain_total: &'a mut ChainCounters,
    /// The offered payload's own min-hash signature, when the caller computed it.
    ///
    /// The signature is a scan of the whole payload, so an operation that has to
    /// ask the winner cache a question *before* selection runs would otherwise pay
    /// for it twice. A caller that passes it here has already used it for exactly
    /// the same question; `None` means the selection computes it itself, which is
    /// what every caller that does not ask does.
    pub signature: Option<[u64; 8]>,
    /// The payload's FULL record when the caller already prepared it with
    /// [`prepare_full`]; `None` means the selection prepares it.
    pub full: Option<EncodedRecord>,
    /// Selection outcomes.
    pub counters: &'a mut DeltaCounters,
    /// Nanosecond cost split of the operation this selection belongs to.
    ///
    /// A disjoint field of the same input the walk and the acquisition reborrow,
    /// so a charge can be taken after a call returns even while another field of
    /// this struct is still lent to it.
    pub profile: &'a mut SaveProfile,
}

/// The FULL record of one payload object, charged to the profile once,
/// whether selection or its caller prepares it.
pub fn prepare_full(
    canonical: &[u8],
    role: ObjectRole,
    capacities: &StorageCapacities,
    encode: &mut CompressionWorkspace,
    profile: &mut SaveProfile,
) -> StorageResult<EncodedRecord> {
    let started = Instant::now();
    let full = encode_full(canonical, role, capacities, encode, profile);
    SaveProfile::charge(&mut profile.full_ns, started);
    let full = full?;
    note_stored(profile, &full);
    Ok(full)
}

/// Chooses the physical representation of one canonical object.
///
/// `advisory` is the caller's bounded, explicitly declared candidate list in
/// preference order. A `WHOLE_FILE` object considers that list first and falls
/// back to the winner cache only when no listed candidate is acquired. The cache
/// admits every FULL winner and every PREFIX winner whose base it proposed from
/// an earlier Save (#88).
/// A `CHUNK` object considers the first eligible listed candidate and never the
/// cache: its correspondence is already known by the caller.
///
/// `id` is the canonical bytes' identity, which the caller already holds on the
/// finalized object it is admitting. Deriving it here instead would re-hash the
/// whole canonical object - up to a megabyte - once for every cache update on the
/// path, which is work the save has already paid exactly once.
pub fn select(
    input: &mut SelectInput<'_>,
    id: ObjectId,
    canonical: &[u8],
    role: ObjectRole,
    advisory: &[ObjectId],
    encode: &mut CompressionWorkspace,
) -> StorageResult<EncodedRecord> {
    select_after_trial(input, id, canonical, role, advisory, encode, false, None)
}

/// Uses a known losing ring trial when no declared predecessor is acquired,
/// and `ahead`, what was prepared for a chunk before its admission
/// (`chunk_trial`), in place of doing it here.
#[allow(clippy::too_many_arguments)]
pub(crate) fn select_after_trial(
    input: &mut SelectInput<'_>,
    id: ObjectId,
    canonical: &[u8],
    role: ObjectRole,
    advisory: &[ObjectId],
    encode: &mut CompressionWorkspace,
    ring_lost: bool,
    ahead: Option<AheadTrial>,
) -> StorageResult<EncodedRecord> {
    select_after_trial_with_retention(
        input,
        id,
        canonical,
        role,
        advisory,
        encode,
        ring_lost,
        ahead,
        super::retention::MetadataDeltaMode::KeepAll,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn select_after_trial_with_retention(
    input: &mut SelectInput<'_>,
    id: ObjectId,
    canonical: &[u8],
    role: ObjectRole,
    advisory: &[ObjectId],
    encode: &mut CompressionWorkspace,
    ring_lost: bool,
    ahead: Option<AheadTrial>,
    retention_mode: super::retention::MetadataDeltaMode,
    retention: Option<&mut super::retention::RetentionTracker>,
) -> StorageResult<EncodedRecord> {
    if matches!(
        role,
        ObjectRole::ExtentLeaf
            | ObjectRole::ExtentBranch
            | ObjectRole::FileState
            | ObjectRole::DirectoryLeaf
            | ObjectRole::DirectoryBranch
            | ObjectRole::InodeBranch
            | ObjectRole::FilesystemRoot
            | ObjectRole::AttributeLeaf
            | ObjectRole::AttributeBranch
            | ObjectRole::Symlink
    ) {
        // Tree roles are ordinary framed bytes: they are stored whole inside their
        // group and never choose a payload delta base. The advisory predecessor a
        // page carries is a physical placement hint, except for a program page -
        // an inode-table branch (#360 item 3) or a directory or extent page (#92)
        // - which may take a COPY/INSERT program against it (`branch`); that
        // program never competes with payload deltas, whose counts above it does
        // not touch.
        if role == ObjectRole::FileState {
            input.losing.end_file();
        }
        // A record encoded ahead was counted when its caller took it.
        let record = match input.full.take() {
            Some(record) => record,
            None => {
                let started = Instant::now();
                let record = encode_full(canonical, role, input.capacities, encode, input.profile);
                SaveProfile::charge(&mut input.profile.full_ns, started);
                let record = record?;
                note_stored(input.profile, &record);
                record
            }
        };
        if crate::encoding::pool::program_page::is_program_role(role) {
            if retention_mode == super::retention::MetadataDeltaMode::AlwaysFull
                && super::retention::MetadataDeltaMode::is_reference_bearing_delta_role(role)
            {
                super::program_page::note_full(input, role);
                return Ok(record);
            }
            return super::program_page::select(
                input, id, role, canonical, advisory, record, retention,
            );
        }
        return Ok(record);
    }
    if role == ObjectRole::InodeLeaf {
        // A pooled leaf has its own grammar, its own lane and its own reader; the
        // owner admits it through `select_pooled` before this function is reached.
        // Reaching here is a caller error, not a representation to choose.
        return Err(StorageError::Integrity("pooled metadata leaf selection"));
    }
    // The payload's own signature, computed at most once for this object: the
    // caller may have computed it to ask the winner cache a question before this
    // selection ran, and the cache is exactly what consumes it here.
    let prehashed = input.signature;
    let full = match input.full.take() {
        Some(full) => full,
        None => prepare_full(canonical, role, input.capacities, encode, input.profile)?,
    };
    input.counters.prepared_full = input.counters.prepared_full.saturating_add(1);
    let lane = full.lane;
    let depth_cap = input.capacities.delta_depth_for_role(role);
    if depth_cap == 0 {
        if lane == PackLane::WholeFile {
            let raw = raw_payload(canonical, role)?;
            let sig = prehashed.unwrap_or_else(|| signature(raw));
            input.candidates.ensure_loaded(input.connection)?;
            input.candidates.insert(id, sig);
        }
        input.counters.note_depth(role, 0);
        return Ok(full);
    }
    let raw = raw_payload(canonical, role)?;
    // The ring's proposal and the payload's signature when the similarity ring
    // proposed the candidate: such an object that wins as PREFIX may join the
    // ring itself (#88).
    let mut from_ring: Option<(ObjectId, [u64; 8])> = None;
    let mut candidate = match role {
        // The caller already knows the correspondence, so exactly the first
        // supplied candidate is considered - but only after the same eligibility
        // decision the whole-file lane applies. An absent or ineligible one
        // selects FULL by policy; it is never acquired and never fails the save.
        ObjectRole::Chunk => match advisory.first().copied() {
            // A base this Save's trials keep losing against, or one offered
            // in a file whose trials keep losing, is skipped before anything
            // of it is located or read (`LosingBases`).
            Some(id) if !input.losing.admits(id) => {
                input.counters.losing_skipped = input.counters.losing_skipped.saturating_add(1);
                input.profile.index.trials_skipped += u64::from(ahead.is_some());
                input.counters.note_depth(role, 0);
                return Ok(full);
            }
            Some(id) => match &ahead {
                // Probed when its trial was prepared.
                Some(ahead) if matches!(ahead.found, ChunkTrial::Ineligible) => {
                    input.counters.accumulate(&ahead.counts);
                    None
                }
                Some(_) => Some(id),
                None => probe(input, id, role)?.then_some(id),
            },
            None => None,
        },
        _ => match acquisition(input, role, advisory)? {
            Some(id) => Some(id),
            // A payload no PREFIX record can beat asks the ring nothing: the
            // answer is FULL, as a trial would find (`prefix_cannot_win`).
            None if super::record::prefix_cannot_win(lane, full.record.len()) => None,
            // The caller's trial against the ring's proposal lost: the answer
            // is FULL, as the same trial here would find.
            None if ring_lost => {
                input.counters.trials = input.counters.trials.saturating_add(1);
                input.counters.full_losses = input.counters.full_losses.saturating_add(1);
                let sig = prehashed.unwrap_or_else(|| signature(raw));
                input.candidates.ensure_loaded(input.connection)?;
                input.candidates.insert(id, sig);
                input.counters.note_depth(role, 0);
                return Ok(full);
            }
            None => {
                let sig = prehashed.unwrap_or_else(|| signature(raw));
                input.candidates.ensure_loaded(input.connection)?;
                let found = input.candidates.propose(id, &sig);
                match found {
                    Some(id) => match probe(input, id, role)? {
                        true => {
                            from_ring = Some((id, sig));
                            Some(id)
                        }
                        false => None,
                    },
                    None => None,
                }
            }
        },
    };
    // Another writer may have stored this very object since it was located, and
    // built the proposed one on it: that chain's walk then found it. A record
    // here would be on itself, and is lost to the stored one anyway. A declared
    // base can be such a one too: the other writer's index named this object
    // as the base of it, or of one below it.
    if let Some(base) = candidate {
        if chain_cost(input, base)?.depth > 0 && input.connection.located(id) {
            (candidate, from_ring) = (None, None);
        }
    }
    let Some(base_id) = candidate else {
        input.counters.no_candidate = input.counters.no_candidate.saturating_add(1);
        if lane == PackLane::WholeFile {
            let sig = prehashed.unwrap_or_else(|| signature(raw));
            input.candidates.ensure_loaded(input.connection)?;
            input.candidates.insert(id, sig);
        }
        input.counters.note_depth(role, 0);
        return Ok(full);
    };
    // A chunk's trial outcome is noted against the base it was offered, which
    // re-basing may replace (`LosingBases`).
    let offered = (role == ObjectRole::Chunk).then_some(base_id);
    let length = canonical.len() as u64;
    let (trial, tried) = match ahead {
        Some(ahead) => {
            input.counters.accumulate(&ahead.counts);
            match ahead.found {
                ChunkTrial::Base(base) => (Some(base), ahead.record),
                _ => (None, None),
            }
        }
        None => {
            let trial = acquire_trial(input, base_id, length, depth_cap, None)?;
            (trial, None)
        }
    };
    let Some(base) = trial else {
        return refused_by_budget(input, id, role, raw, prehashed, full);
    };
    let mut prefix = match tried {
        Some(prefix) => prefix,
        None => {
            let Some(base_canonical) = base.canonical(input, length)? else {
                return refused_by_budget(input, id, role, raw, prehashed, full);
            };
            let base_raw = raw_payload(&base_canonical, role)?;
            let started = Instant::now();
            let prefix = encode_prefix(
                canonical,
                role,
                base.id,
                base_raw,
                input.capacities,
                encode,
                input.profile,
            );
            SaveProfile::charge(&mut input.profile.delta_ns, started);
            prefix?
        }
    };
    input.counters.trials = input.counters.trials.saturating_add(1);
    // A re-based PREFIX over half the FULL record stores FULL (#758): it would
    // anchor the chain, and every read of it, to a delta that grows with drift.
    // Only a PREFIX that would otherwise win counts as the rule's firing.
    let shorter = prefix.record.len() < full.record.len();
    let over_root_fraction =
        shorter && base.rebased && !rebased_delta_kept(prefix.record.len(), full.record.len());
    if over_root_fraction {
        input.counters.rebased_full = input.counters.rebased_full.saturating_add(1);
    }
    let won = shorter && !over_root_fraction;
    if let Some(offered) = offered {
        // A win that saves less than 1/LOSING_BASE_MIN_SAVING of the FULL
        // record is still stored, and ends the file's losing run; only the
        // per-base memo counts it as a loss, as the base build did. A PREFIX
        // not stored counts as a loss for both.
        let saving = full.record.len().saturating_sub(prefix.record.len());
        let large_win = won && saving * LOSING_BASE_MIN_SAVING >= full.record.len();
        input.losing.note(offered, won, large_win);
    }
    if won {
        let depth = base.cost.depth.saturating_add(1);
        prefix.depth = depth;
        input.depths.record(
            id,
            ChainCost {
                depth,
                canonical: base.cost.canonical.saturating_add(canonical.len() as u64),
                encoded: base
                    .cost
                    .encoded
                    .saturating_add(prefix.charged_width() as u64),
            },
        );
        input.counters.note_depth(role, depth);
        input.counters.prefix_selected = input.counters.prefix_selected.saturating_add(1);
        if let (Some((proposal, sig)), PackLane::WholeFile) = (from_ring, lane) {
            // A PREFIX winner the ring proposed a base for joins the ring when
            // that proposal came from an earlier Save, so the next version at a
            // new path finds this one rather than the first (#88). Proposals of
            // this Save's own objects (an Init of similar files) admit nothing: a
            // pending PREFIX winner would otherwise be proposed and sealed early,
            // and the ring would fill with intermediate versions. A winner this
            // Save admits is never proposed back to it (`Candidates::propose`).
            // An object whose declared base was used never enters the ring.
            input.candidates.ensure_loaded(input.connection)?;
            if input.candidates.admitted_before_save(proposal) {
                input.candidates.admit(id, sig, proposal);
            }
        }
        Ok(prefix)
    } else {
        input.counters.full_losses = input.counters.full_losses.saturating_add(1);
        if lane == PackLane::WholeFile {
            let sig = prehashed.unwrap_or_else(|| signature(raw));
            input.candidates.ensure_loaded(input.connection)?;
            input.candidates.insert(id, sig);
        }
        input.counters.note_depth(role, 0);
        Ok(full)
    }
}

/// Counts a candidate refused for its chain budget and stores `full` by policy.
fn refused_by_budget(
    input: &mut SelectInput<'_>,
    id: ObjectId,
    role: ObjectRole,
    raw: &[u8],
    prehashed: Option<[u64; 8]>,
    full: EncodedRecord,
) -> StorageResult<EncodedRecord> {
    input.counters.work_exceeded = input.counters.work_exceeded.saturating_add(1);
    if full.lane == PackLane::WholeFile {
        let sig = prehashed.unwrap_or_else(|| signature(raw));
        input.candidates.ensure_loaded(input.connection)?;
        input.candidates.insert(id, sig);
    }
    input.counters.note_depth(role, 0);
    Ok(full)
}

/// Counts one record the encoder stored verbatim, read from its own tag.
///
/// The count is taken where the record is made rather than inside the encoder, so
/// the encoder needs no counter: the tag is part of the record, and a reader
/// dispatches on exactly this byte. Every record reaches here exactly once - the
/// tree-role branch, the FULL branch, and the PREFIX branch, where a stored record
/// is impossible by construction.
fn note_stored(profile: &mut SaveProfile, record: &EncodedRecord) {
    if record.is_stored() {
        profile.stored_records = profile.stored_records.saturating_add(1);
    }
}

/// Decides one supplied candidate: present and of this role.
///
/// Every rejected candidate is counted, whether it was absent or present but
/// ineligible; neither ever becomes a failure of the operation. A candidate at
/// the depth cap is eligible: selection re-bases it onto its chain root (#89).
pub(super) fn probe(
    input: &mut SelectInput<'_>,
    id: ObjectId,
    role: ObjectRole,
) -> StorageResult<bool> {
    if eligible(input, id, role)? {
        return Ok(true);
    }
    input.counters.ineligible_candidates = input.counters.ineligible_candidates.saturating_add(1);
    Ok(false)
}

/// True when selection of a `role` object would acquire one of `advisory`,
/// its declared candidates, with the same probes it runs. A whole-file object
/// that acquires one never asks the similarity ring. The probes count their
/// refusals in `input.counters`.
pub fn acquires(
    input: &mut SelectInput<'_>,
    role: ObjectRole,
    advisory: &[ObjectId],
) -> StorageResult<bool> {
    Ok(acquisition(input, role, advisory)?.is_some())
}

fn acquisition(
    input: &mut SelectInput<'_>,
    role: ObjectRole,
    advisory: &[ObjectId],
) -> StorageResult<Option<ObjectId>> {
    for id in advisory {
        if probe(input, *id, role)? {
            return Ok(Some(*id));
        }
    }
    Ok(None)
}

fn eligible(input: &mut SelectInput<'_>, id: ObjectId, role: ObjectRole) -> StorageResult<bool> {
    let Some(location) = input.connection.location(id, i64::MAX)? else {
        input.counters.absent_candidates = input.counters.absent_candidates.saturating_add(1);
        return Ok(false);
    };
    if location.role != role {
        return Ok(false);
    }
    let mut bases = ChainBases::new(input.packs);
    let started = Instant::now();
    let depth = input.depths.depth_of(
        input.connection,
        input.decode,
        id,
        |connection, workspace, location| bases.edge(connection, workspace, location),
    );
    SaveProfile::charge(&mut input.profile.resolve.eligible_ns, started);
    let counted = match limits::within(depth)? {
        Some(Some(_)) => return Ok(true),
        Some(None) => &mut input.counters.absent_candidates,
        None => &mut input.counters.depth_capped,
    };
    *counted = counted.saturating_add(1);
    Ok(false)
}
