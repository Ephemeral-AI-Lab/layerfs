//! The one trial of an object against a base: which base it runs against,
//! what that base's chain costs, and the base's bytes, rebuilt here or left
//! to another thread (#433).
use super::{
    chain_root::chain_root,
    full::EncodedRecord,
    read::{accumulate, BodyCaches, ChainBases, ChainCounters, ChainRecords, Resolver},
    select::{probe, ChainCost, DeltaCounters, SelectInput},
};
use crate::{
    encoding::{codec::DecompressionWorkspace, limits},
    error::{StorageError, StorageResult},
    policy::StorageCapacities,
    save::SaveProfile,
};
use layerfs_content::{ObjectId, ObjectRole};
use std::{borrow::Cow, sync::Arc, time::Instant};

/// The base one trial runs against, once it is acquired and fits the budgets.
pub(crate) struct TrialBase {
    /// The base, which re-basing may have moved to the chain's root.
    pub(crate) id: ObjectId,
    /// Its chain's depth and cost.
    pub(super) cost: ChainCost,
    /// Whether it is the re-based root (#89).
    pub(super) rebased: bool,
    /// Its canonical bytes, or the records they are rebuilt from.
    bytes: BaseBytes,
}

enum BaseBytes {
    /// Rebuilt and authenticated.
    Canonical(Vec<u8>),
    /// Read, and left to the thread that runs the trial.
    Stored(Arc<StoredBase>),
}

impl TrialBase {
    /// The base's stored records, when it was only read ([`chunk_trial`]).
    pub(crate) fn stored(&self) -> Option<&Arc<StoredBase>> {
        match &self.bytes {
            BaseBytes::Canonical(_) => None,
            BaseBytes::Stored(stored) => Some(stored),
        }
    }

    /// The base's canonical bytes for a trial of a `target`-byte object,
    /// rebuilt here unless they were. A base that does not rebuild is acquired
    /// again only when a stale hint may have located it, as a read of it would
    /// be (#758); `None` when a chain budget refuses what is found then.
    pub(super) fn canonical(
        &self,
        input: &mut SelectInput<'_>,
        target: u64,
    ) -> StorageResult<Option<Cow<'_, [u8]>>> {
        let stored = match &self.bytes {
            BaseBytes::Canonical(bytes) => return Ok(Some(Cow::Borrowed(bytes))),
            BaseBytes::Stored(stored) => stored,
        };
        match stored.canonical(input.capacities, input.decode) {
            Ok(bytes) => Ok(Some(Cow::Owned(bytes))),
            Err(error) if stored.records.stale_hint(input.connection, &error)? => {
                let depth_cap = input.capacities.delta_depth_for_role(ObjectRole::Chunk);
                let bytes = acquire(input, self.id);
                let bytes = held_to_count(input, depth_cap, bytes)?;
                Ok(bytes
                    .filter(|_| !over_budget(input, target))
                    .map(Cow::Owned))
            }
            Err(error) => Err(error),
        }
    }
}

/// A chunk base read from the Store and not decoded yet: whichever thread
/// runs a trial against it rebuilds and authenticates it.
pub(crate) struct StoredBase {
    id: ObjectId,
    records: ChainRecords,
    /// The work reading it took, for the chain budgets.
    chain: ChainCounters,
}

impl StoredBase {
    /// The base's canonical bytes, or why they could not be rebuilt.
    pub(crate) fn canonical(
        &self,
        capacities: &StorageCapacities,
        decode: &mut DecompressionWorkspace,
    ) -> StorageResult<Vec<u8>> {
        self.records.rebuild(capacities, decode)
    }
}

/// What selection found for a chunk before it was admitted
/// ([`chunk_trial`]): everything up to the trial itself.
pub(crate) enum ChunkTrial {
    /// The declared base is absent or ineligible.
    Ineligible,
    /// Refused by a chain budget; its refusal is not counted yet.
    Refused,
    /// The base to try.
    Base(TrialBase),
}

/// A chunk's trial prepared ahead of its admission.
pub(crate) struct AheadTrial {
    pub(crate) found: ChunkTrial,
    /// What finding it counted: selection adds it when it uses the trial.
    pub(crate) counts: DeltaCounters,
    /// The PREFIX record a worker encoded against its base, `None` when
    /// selection is to encode it.
    pub(crate) record: Option<EncodedRecord>,
}

/// Decides and reads the base of the one trial selection of a chunk of
/// `canonical` bytes runs against `offered`, its declared base, exactly as
/// selection does, except that decoding the base is left to the thread that
/// runs the trial ([`StoredBase`]). `last` is the base read before it: the
/// same one again is not read twice. The caller has checked
/// that the role takes deltas and that `LosingBases::certain` admits the
/// trial.
pub(crate) fn chunk_trial(
    input: &mut SelectInput<'_>,
    offered: ObjectId,
    canonical: u64,
    last: Option<&Arc<StoredBase>>,
) -> StorageResult<ChunkTrial> {
    if !probe(input, offered, ObjectRole::Chunk)? {
        return Ok(ChunkTrial::Ineligible);
    }
    let depth_cap = input.capacities.delta_depth_for_role(ObjectRole::Chunk);
    let ahead = Some(last);
    Ok(
        match acquire_trial(input, offered, canonical, depth_cap, ahead)? {
            Some(base) => ChunkTrial::Base(base),
            None => ChunkTrial::Refused,
        },
    )
}

/// Acquires the base of the one trial of a `canonical`-byte object against
/// candidate `offered`; `None` when a chain budget refuses it, which stores
/// FULL by policy.
///
/// Acquiring a base charges the work budgets for its whole chain, the base
/// included, and fails the Save when they are exceeded. A candidate whose chain
/// is at the depth cap or cannot take this object within them is replaced by its
/// chain root, judged from the stored sizes of its records before any of it is
/// reconstructed (#89). A FULL base that cannot fit them alone is refused from
/// its stored size, before reconstruction/authentication, and stores FULL.
///
/// `ahead` is `Some` for a trial prepared ahead of admission, whose base is
/// read and not decoded, with the base read before it ([`chunk_trial`]).
pub(super) fn acquire_trial(
    input: &mut SelectInput<'_>,
    offered: ObjectId,
    canonical: u64,
    depth_cap: u8,
    ahead: Option<Option<&Arc<StoredBase>>>,
) -> StorageResult<Option<TrialBase>> {
    let cost = chain_cost(input, offered)?;
    let Some((id, cost, rebased)) = trial_base(input, offered, cost, canonical, depth_cap)? else {
        return Ok(None);
    };
    if cost.canonical > input.capacities.chain_canonical_limit
        || cost.encoded > input.capacities.chain_encoded_limit
    {
        return Ok(None);
    }
    // Exactly one trial: the acquired base is read once, authenticated, and used
    // for one prefix frame. Nothing here retries with another candidate; a
    // re-based selection never acquired the candidate it replaced.
    let stored = ahead.and_then(|last| read_stored(input, id, last).transpose());
    let bytes = match stored {
        Some(stored) => held_to_count(input, depth_cap, stored)?.map(BaseBytes::Stored),
        None => {
            let bytes = acquire(input, id);
            held_to_count(input, depth_cap, bytes)?.map(BaseBytes::Canonical)
        }
    };
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    // A dependency that could not be reconstructed is never created: the chain
    // budget covers the base chain *and* the dependent. Refusing here stores FULL
    // by policy, so no stored object depends on bytes a later read could not
    // reconstruct. A base whose own chain fits is judged only after it was
    // authenticated.
    let refused = over_budget(input, canonical);
    let base = TrialBase {
        id,
        cost,
        rebased,
        bytes,
    };
    if refused {
        base.canonical(input, canonical)?;
        return Ok(None);
    }
    Ok(Some(base))
}

/// `read`, the read of the base just made, unless it found the base past a
/// chain budget or at the depth cap: `None`. The base was counted below the cap, or it would
/// not be the base. That count came from a table; the depth of the read never
/// does (#1477), and a base read ahead of admission is held to it as well.
fn held_to_count<T>(
    input: &mut SelectInput<'_>,
    depth_cap: u8,
    read: StorageResult<T>,
) -> StorageResult<Option<T>> {
    let deep = match &read {
        Ok(_) => input.chain.max_depth >= u64::from(depth_cap),
        Err(StorageError::Integrity(reason)) => *reason == limits::PAYLOAD_DEPTH,
        Err(_) => false,
    };
    if deep && input.connection.recounts() {
        input.counters.counted_short = input.counters.counted_short.saturating_add(1);
        return Ok(None);
    }
    limits::within(read)
}

/// Whether the chain just read and a `target`-byte object on it are more than
/// one read may rebuild.
fn over_budget(input: &SelectInput<'_>, target: u64) -> bool {
    input.chain.canonical_bytes.saturating_add(target) > input.capacities.chain_canonical_limit
        || input.chain.encoded_bytes.saturating_add(target) > input.capacities.chain_encoded_limit
}

/// Reads `id`'s stored chain for another thread to decode, unless it is
/// `last`, which is shared. `None` when a stale hint may have located it: the
/// caller acquires it. Any other failure is the Save's: nothing is read again.
fn read_stored(
    input: &mut SelectInput<'_>,
    id: ObjectId,
    last: Option<&Arc<StoredBase>>,
) -> StorageResult<Option<Arc<StoredBase>>> {
    if let Some(last) = last.filter(|last| last.id == id) {
        *input.chain = last.chain;
        return Ok(Some(Arc::clone(last)));
    }
    let started = Instant::now();
    let records = with_resolver(input, |resolver| resolver.dependency_records(id));
    SaveProfile::charge(&mut input.profile.resolve.acquire_ns, started);
    let Some(records) = records? else {
        return Ok(None);
    };
    accumulate(input.chain_total, *input.chain);
    Ok(Some(Arc::new(StoredBase {
        id,
        records,
        chain: *input.chain,
    })))
}

/// Depth and work cost of a stored candidate's chain, from its records' sizes.
pub(super) fn chain_cost(input: &mut SelectInput<'_>, id: ObjectId) -> StorageResult<ChainCost> {
    let mut bases = ChainBases::new(input.packs);
    let started = Instant::now();
    let cost = input.depths.cost_of(
        input.connection,
        input.decode,
        id,
        |connection, workspace, location| bases.edge(connection, workspace, location),
    );
    SaveProfile::charge(&mut input.profile.resolve.cost_ns, started);
    cost?.ok_or(StorageError::Integrity("selected base is not stored"))
}

/// The base the one trial runs against, its chain cost, and whether it is the
/// re-based root (#89).
///
/// The candidate itself when its chain is below the role's depth cap and can take
/// a `target`-byte object within both work budgets; otherwise the FULL root of
/// that chain, flagged `true`. The budget test is the one acquisition applies afterwards, made
/// here from the chain's stored sizes, so a candidate that will not fit is never
/// reconstructed. A FULL candidate is its own root and is returned as it is, for
/// the budget checks to decide. `None` stores FULL by policy: a root this Save's
/// view does not see below the cap, or that waits in its own open group, which
/// only a concurrent winner can cause.
fn trial_base(
    input: &mut SelectInput<'_>,
    id: ObjectId,
    cost: ChainCost,
    target: u64,
    depth_cap: u8,
) -> StorageResult<Option<(ObjectId, ChainCost, bool)>> {
    let capped = cost.depth >= depth_cap;
    if capped {
        input.counters.depth_capped = input.counters.depth_capped.saturating_add(1);
    }
    let fits = cost.canonical.saturating_add(target) <= input.capacities.chain_canonical_limit
        && cost.encoded.saturating_add(target) <= input.capacities.chain_encoded_limit;
    if cost.depth == 0 || (fits && !capped) {
        return Ok(Some((id, cost, false)));
    }
    let started = Instant::now();
    let root = chain_root(input.connection, input.packs, input.decode, id);
    SaveProfile::charge(&mut input.profile.resolve.cost_ns, started);
    let Some(root) = limits::within(root)?.flatten().map(|root| root.object_id) else {
        return Ok(None);
    };
    let root_cost = chain_cost(input, root)?;
    if root_cost.depth >= depth_cap {
        return Ok(None);
    }
    input.counters.rebased = input.counters.rebased.saturating_add(1);
    Ok(Some((root, root_cost, true)))
}

fn acquire(input: &mut SelectInput<'_>, id: ObjectId) -> StorageResult<Vec<u8>> {
    let started = Instant::now();
    let value = with_resolver(input, |resolver| resolver.resolve_dependency(id))?.0;
    accumulate(input.chain_total, *input.chain);
    SaveProfile::charge(&mut input.profile.resolve.acquire_ns, started);
    Ok(value)
}

/// Runs `resolve` over the operation's own caches, with a decoded-group
/// cache of its own; `input.chain` then holds the work it did.
fn with_resolver<R>(
    input: &mut SelectInput<'_>,
    resolve: impl FnOnce(&mut Resolver<'_>) -> StorageResult<R>,
) -> StorageResult<R> {
    let mut groups = crate::encoding::GroupCache::new();
    let mut resolver = Resolver::new(
        input.connection,
        i64::MAX,
        input.capacities,
        BodyCaches {
            packs: input.packs,
            pool: input.pool,
        },
        &mut groups,
        input.decode,
        input.chain,
    );
    resolve(&mut resolver)
}
