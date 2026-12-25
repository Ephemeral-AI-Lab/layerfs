//! Pooled reconstruction: pooled leaf bodies and their stored inode values.
//!
//! Reading a pooled leaf is two bounded steps: rebuild its physical body from the
//! delta chain, then resolve the body's ordinals to their stored values with one
//! lookup. What authenticates both is the last step: the rebuilt canonical leaf,
//! which contains every value, must have the identity that was requested. A
//! wrong chain record or a wrong value row can therefore only fail the read; it
//! can never be returned. The chain charges a work allowance so a long history
//! cannot hide behind a shallow read.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use crate::location::Source;

use layerfs_content::inode_leaf::{
    decode_pooled_body, rebuild_leaf, INODE_VALUE_BYTES, MAXIMUM_LEAF_ROWS,
};
use layerfs_content::{ObjectId, ObjectRole, VerifiedObject};

use crate::encoding::codec::DecompressionWorkspace;
use crate::encoding::limits;
use crate::encoding::pool::memo::{ChainMemo, Element, Known};
use crate::encoding::pool::{delta, leaf, PoolReadCounters};
use crate::encoding::GroupCache;
use crate::error::{StorageError, StorageResult};
use crate::location::ObjectLocation;
use crate::pack::layout::{GroupCodec, PackLane};
use crate::policy::{StorageCapacities, METADATA_RECORD_LIMIT, POOLED_VALUE_CACHE_BYTES};

/// Existing owner caches borrowed together for immutable ordinary groups.
pub(crate) struct PooledCaches<'a> {
    pub(crate) encoded: &'a mut crate::encoding::PackCache,
    pub(crate) decoded: &'a mut GroupCache,
}

/// One wave's pooled reader: pack and stored-value caches plus work counters.
#[derive(Debug, Default)]
pub struct PoolReader {
    packs: crate::encoding::PackCache,
    /// Stored values by ordinal. A value is written once under its ordinal and
    /// never changes, so an entry stays valid for the reader's lifetime.
    values: HashMap<u32, [u8; INODE_VALUE_BYTES]>,
    chain_encoded: u64,
    chain_canonical: u64,
    chain_depth: u8,
    /// Chains rebuilt ahead by [`Self::prepare_leaves`], by root, whose
    /// ordinals all have their values in `values`; taken by the leaf's own
    /// reconstruction. At most one window ([`PREPARED_LEAVES`]).
    prepared: BTreeMap<ObjectId, Rebuilt>,
    /// Chain elements this reader rebuilt and authenticated, when its owner
    /// asked for them to be kept ([`Self::with_chain_memo`]).
    pub(super) memo: Option<ChainMemo>,
    pub(super) counters: PoolReadCounters,
}

/// One pooled chain rebuilt to physical bodies, root last, with the work it
/// charged.
#[derive(Debug)]
struct Rebuilt {
    /// The elements this rebuild read, root first.
    chain: Vec<ObjectLocation>,
    /// The body of every element of `chain`, root last, after the body of
    /// the known base when the walk stopped at one.
    bodies: Vec<Arc<Vec<u8>>>,
    /// Whether `bodies` starts with a base the reader had already rebuilt,
    /// which `chain` does not list.
    known: bool,
    /// That base, when it came from the same window ([`Window`]) and so was
    /// not authenticated yet: the chain is used only once it was.
    owed: Option<ObjectId>,
    /// For every element of `chain`, root last: the chain facts a full walk
    /// measures down from it.
    facts: Vec<Facts>,
    root: Option<ObjectId>,
    canonical_work: u64,
    encoded_work: u64,
}

/// What a full walk measures from one element down to the end of its chain.
#[derive(Clone, Copy, Debug)]
struct Facts {
    depth: u8,
    canonical: u64,
    encoded: u64,
    highest_pack: i64,
    /// Whether this element and all below it are the Store's own
    /// representations ([`Source::settled`]).
    settled: bool,
}

impl Rebuilt {
    /// The bodies this rebuild read itself, base first: those whose
    /// canonical identity is still to be checked.
    fn read_bodies(&self) -> &[Arc<Vec<u8>>] {
        &self.bodies[usize::from(self.known)..]
    }

    /// The settled elements this rebuild read itself, base first, as a later
    /// chain through one of them needs it. A body and its chain facts belong
    /// to one stored representation, not to the identity: what this writer
    /// has yet to publish may lose to another writer's, with other ordinals
    /// and another depth, so it is never kept.
    fn read_elements(&self, role: ObjectRole) -> impl Iterator<Item = (ObjectId, Known)> + '_ {
        let read = self.chain.iter().rev().zip(self.read_bodies());
        let settled = read.zip(&self.facts).filter(|(_, facts)| facts.settled);
        settled.map(move |((location, body), facts)| {
            let known = Known {
                role,
                element: Element::Body(body.clone()),
                depth: facts.depth,
                canonical: facts.canonical,
                encoded: facts.encoded,
                highest_pack: facts.highest_pack,
            };
            (location.object_id, known)
        })
    }
}

/// The elements one window of [`PoolReader::prepare_leaves`] rebuilt so far
/// and has not authenticated yet. The versions of a page a merge compares
/// come in one demand and share most of their chain (#1409).
type Window = HashMap<ObjectId, Known>;

/// Stored values the reader retains at most.
const VALUE_ROOM: usize = POOLED_VALUE_CACHE_BYTES / INODE_VALUE_BYTES;

/// Leaves one [`PoolReader::prepare_leaves`] window rebuilds ahead at most.
pub(crate) const PREPARED_LEAVES: usize = 128;

/// Physical body bytes one window keeps at most (each chain is itself
/// bounded by its canonical work allowance, 64 KiB).
const PREPARED_BYTES: usize = 1024 * 1024;

impl PoolReader {
    /// Empty reader.
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty reader that keeps up to `limit` bytes of the chain elements
    /// it rebuilds and authenticates, so a later chain through one of them
    /// stops there. For an owner that reads many versions of the same pages
    /// in one operation. It keeps the Store's own representations only
    /// ([`Source::settled`]), so every answer and every refusal is the same
    /// with or without it.
    pub fn with_chain_memo(limit: usize) -> Self {
        Self {
            memo: Some(ChainMemo::new(limit)),
            ..Self::default()
        }
    }

    /// This reader for the next Save of the same Commit: what it keeps of the
    /// Store stays, what belongs to its last demand and its counts do not.
    pub(crate) fn handed_on(self) -> Self {
        Self {
            values: self.values,
            memo: self.memo,
            ..Self::default()
        }
    }

    /// Takes the chain memo out while the owner reads copies of its own that
    /// lost to another writer's; [`Self::restore_memo`] puts it back.
    pub(crate) fn take_memo(&mut self) -> Option<ChainMemo> {
        self.memo.take()
    }

    /// Puts back what [`Self::take_memo`] took.
    pub(crate) fn restore_memo(&mut self, memo: Option<ChainMemo>) {
        self.memo = memo;
    }

    /// Bytes the chain memo holds now.
    pub(crate) fn memo_bytes(&self) -> usize {
        self.memo.as_ref().map_or(0, ChainMemo::bytes)
    }

    /// Whether the chain memo holds the rebuilt element `id` right now, so a
    /// chain that reaches it would stop there. A hint for a caller that
    /// prepares the lookups below an element: the answer may change with the
    /// next reconstruction, and no read depends on it.
    pub fn remembers(&self, id: &ObjectId) -> bool {
        self.memo.as_ref().is_some_and(|memo| memo.holds(id))
    }

    /// Actual work accumulated over this reader's lifetime.
    pub fn counters(&self) -> PoolReadCounters {
        self.counters
    }

    /// Stored value bytes currently retained.
    pub fn retained_bytes(&self) -> usize {
        self.values.len() * INODE_VALUE_BYTES
    }

    /// Encoded bytes of the chain the last reconstruction read.
    ///
    /// This is the reader's own charge, so a producer that has to decide whether a
    /// dependent still fits the chain budget can use the same number the read of
    /// that dependent will charge instead of a worst-case per-record estimate.
    pub fn chain_encoded_bytes(&self) -> u64 {
        self.chain_encoded
    }

    /// Depth and canonical work of the chain the last reconstruction read: its
    /// records counted, and below an element the reader rebuilt before, what was
    /// counted then.
    pub(crate) fn chain_read(&self) -> (u8, u64) {
        (self.chain_depth, self.chain_canonical)
    }

    /// The stored value of every one of these distinct ordinals, in the order
    /// asked: retained values first, then one lookup for all the rest. The
    /// retained set is bounded; when new values would cross the bound it is
    /// dropped whole before they are kept.
    fn stored_values(
        &mut self,
        connection: &dyn Source,
        ordinals: &[u32],
    ) -> StorageResult<Vec<[u8; INODE_VALUE_BYTES]>> {
        let missing: Vec<u32> = ordinals
            .iter()
            .copied()
            .filter(|ordinal| !self.values.contains_key(ordinal))
            .collect();
        self.counters.value_cache_hits = self
            .counters
            .value_cache_hits
            .saturating_add((ordinals.len() - missing.len()) as u64);
        let mut fetched = Vec::new();
        if !missing.is_empty() {
            fetched = connection.inode_values(&missing)?;
            if fetched.len() != missing.len() {
                return Err(StorageError::Integrity("metadata value count"));
            }
            self.counters.value_lookups = self.counters.value_lookups.saturating_add(1);
            self.counters.value_rows =
                (self.counters.value_rows).saturating_add(fetched.len() as u64);
        }
        // `missing` keeps the order asked, so the values not retained come
        // in the order they were fetched.
        let mut rest = fetched.iter();
        let values = ordinals
            .iter()
            .map(|ordinal| {
                (self.values.get(ordinal).or_else(|| rest.next()).copied())
                    .ok_or_else(ordinal_missing)
            })
            .collect::<StorageResult<Vec<_>>>()?;
        if (self.values.len() + fetched.len()) * INODE_VALUE_BYTES > POOLED_VALUE_CACHE_BYTES {
            self.counters.value_cache_evictions = self
                .counters
                .value_cache_evictions
                .saturating_add(self.values.len() as u64);
            self.values.clear();
        }
        if fetched.len() * INODE_VALUE_BYTES <= POOLED_VALUE_CACHE_BYTES {
            self.values.extend(missing.into_iter().zip(fetched));
        }
        Ok(values)
    }

    /// Walks one pooled leaf's chain and rebuilds its physical bodies, root
    /// last, charging the chain's work allowance. The walk stops at an
    /// element the reader keeps authenticated, or one `window` holds.
    #[allow(clippy::too_many_arguments)]
    fn rebuild(
        &mut self,
        connection: &dyn Source,
        capacities: &StorageCapacities,
        ceiling: i64,
        workspace: &mut DecompressionWorkspace,
        root: ObjectLocation,
        window: &Window,
        mut caches: Option<PooledCaches<'_>>,
    ) -> StorageResult<Rebuilt> {
        let cap = usize::from(capacities.metadata_delta_max_depth);
        let mut chain: Vec<ObjectLocation> = Vec::with_capacity(cap + 1);
        let mut current = root;
        // The base the walk stopped at because this reader already rebuilt
        // and authenticated it. The root is always read: its canonical bytes
        // are rebuilt and checked by the caller either way.
        let mut known: Option<Known> = None;
        let mut owed = None;
        loop {
            if current.pack_id > ceiling {
                return Err(StorageError::VisibilityCeiling {
                    pack_id: current.pack_id,
                    ceiling,
                });
            }
            if chain.iter().any(|row| row.object_id == current.object_id) {
                return Err(StorageError::Integrity("pooled dependency cycle"));
            }
            // The memo and the window hold the Store's representations: a copy
            // of this writer's own is read (`Source::unpublished`).
            if !chain.is_empty() && !connection.unpublished(current.object_id) {
                let held = self
                    .memo
                    .as_mut()
                    .and_then(|memo| memo.get(&current.object_id, root.role, ceiling))
                    .or_else(|| {
                        let held = window.get(&current.object_id)?;
                        (held.role == root.role && held.highest_pack <= ceiling).then(|| {
                            owed = Some(current.object_id);
                            held.clone()
                        })
                    });
                if let Some(held) = held {
                    // The depth a full walk would have reached, under the
                    // same cap.
                    if chain.len() + usize::from(held.depth) > cap {
                        return Err(StorageError::Integrity(limits::LEAF_DEPTH));
                    }
                    known = Some(held);
                    break;
                }
            }
            chain.push(current);
            let record = self.record(connection, workspace, &current, caches.as_mut())?;
            let Some(base) = pooled_base(&record)? else {
                break;
            };
            if chain.len() > usize::from(capacities.metadata_delta_max_depth) {
                return Err(StorageError::Integrity(limits::LEAF_DEPTH));
            }
            self.locate_ahead(connection, workspace, &current, base, caches.as_ref())?;
            let location = connection
                .chain_base(&current, base, ceiling)?
                .ok_or(StorageError::ObjectMissing(base))?;
            if location.role != root.role {
                return Err(StorageError::Integrity("pooled chain role"));
            }
            if connection.ordered_dependencies()
                && (
                    location.pack_id,
                    location.group_number,
                    location.record_number,
                ) >= (current.pack_id, current.group_number, current.record_number)
            {
                return Err(StorageError::Integrity("pooled chain chronology"));
            }
            self.counters.chain_edges = self.counters.chain_edges.saturating_add(1);
            current = location;
        }
        let mut bodies: Vec<Arc<Vec<u8>>> = Vec::with_capacity(chain.len() + 1);
        // Identity of the element decoded immediately before this one, which is
        // this element's base whenever the record says it has one. The record's
        // own base identity is checked against it, so the edge the walk followed
        // and the edge the record states must be the same edge.
        let mut decoded_id: Option<ObjectId> = None;
        let mut canonical_work = 0_u64;
        let mut encoded_work = 0_u64;
        let mut facts: Vec<Facts> = Vec::with_capacity(chain.len());
        let mut depth = 0_u8;
        let mut highest_pack = 0_i64;
        // Only settled elements are kept, so a known base is one.
        let mut settled = true;
        let stopped = known.is_some();
        if let Some(held) = known {
            // A known base brings the work its own chain charged, so the
            // allowance checks below are those of a full walk.
            decoded_id = Some(current.object_id);
            canonical_work = held.canonical;
            encoded_work = held.encoded;
            depth = held.depth.saturating_add(1);
            highest_pack = held.highest_pack;
            bodies.push(held.body()?);
        }
        for location in chain.iter().rev() {
            let record = self.record(connection, workspace, location, caches.as_mut())?;
            canonical_work = canonical_work.saturating_add(location.canonical_length as u64);
            encoded_work = encoded_work.saturating_add(record.len() as u64);
            if canonical_work > capacities.metadata_chain_canonical_limit
                || encoded_work > capacities.metadata_chain_encoded_limit
            {
                return Err(StorageError::Integrity(limits::LEAF_WORK));
            }
            let body = match leaf::parse(&record)? {
                leaf::PooledRecord::Full(stored) => stored.to_vec(),
                leaf::PooledRecord::Delta {
                    base,
                    output_length,
                    count,
                    instructions,
                } => {
                    let base_body = bodies
                        .last()
                        .ok_or(StorageError::Integrity("pooled delta without base"))?;
                    let base_id = decoded_id.ok_or(StorageError::Integrity("pooled delta base"))?;
                    if base != base_id {
                        return Err(StorageError::Integrity("pooled delta base identity"));
                    }
                    if output_length != leaf::physical_length(location.canonical_length)? {
                        return Err(StorageError::Integrity("pooled delta length"));
                    }
                    delta::apply(base_body, instructions, count, output_length)?
                }
            };
            bodies.push(Arc::new(body));
            decoded_id = Some(location.object_id);
            highest_pack = highest_pack.max(location.pack_id);
            settled &= connection.settled(location.object_id);
            facts.push(Facts {
                depth,
                canonical: canonical_work,
                encoded: encoded_work,
                highest_pack,
                settled,
            });
            depth = depth.saturating_add(1);
        }
        Ok(Rebuilt {
            chain,
            bodies,
            known: stopped,
            owed,
            facts,
            root: decoded_id,
            canonical_work,
            encoded_work,
        })
    }

    /// Drops every chain rebuilt ahead (a demand that failed may leave some).
    pub(crate) fn forget_prepared(&mut self) {
        self.prepared.clear();
    }

    /// Whether [`Self::prepare_leaves`] rebuilt `id` and it is not read yet.
    pub(crate) fn is_prepared(&self, id: &ObjectId) -> bool {
        self.prepared.contains_key(id)
    }

    /// Rebuilds ahead the pooled leaves among `roots`, in order, from the first
    /// not yet prepared, and looks up the stored values all of them need in
    /// one lookup (#95): a demand of many leaves then costs one value lookup
    /// per window instead of one per leaf. A window ends before the leaf
    /// whose values would pass what the reader retains ([`VALUE_ROOM`]) or
    /// whose bodies would pass [`PREPARED_BYTES`], or at [`PREPARED_LEAVES`]
    /// leaves; every one of its values is kept until
    /// those leaves are read. Every leaf in the window is one the caller's
    /// demand reads, so a failure here is that demand's failure, returned
    /// once and never attempted again. Nothing here is authenticated: each
    /// leaf's reconstruction still checks its canonical identity.
    /// `choosing` says that the leaves are bases a selection may use: one
    /// whose chain is too long or too heavy is left out, not a failure.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare_leaves(
        &mut self,
        connection: &dyn Source,
        capacities: &StorageCapacities,
        ceiling: i64,
        workspace: &mut DecompressionWorkspace,
        roots: &[ObjectLocation],
        choosing: bool,
        mut caches: Option<PooledCaches<'_>>,
    ) -> StorageResult<()> {
        self.prepared.clear();
        let mut shared = Window::new();
        let mut wanted = HashSet::new();
        let mut bytes = 0usize;
        for root in roots {
            if self.prepared.len() == PREPARED_LEAVES {
                break;
            }
            if root.role != layerfs_content::ObjectRole::InodeLeaf
                || self.prepared.contains_key(&root.object_id)
            {
                continue;
            }
            let caches = caches.as_mut().map(|caches| PooledCaches {
                encoded: &mut *caches.encoded,
                decoded: &mut *caches.decoded,
            });
            let rebuilt = self.rebuild(
                connection, capacities, ceiling, workspace, *root, &shared, caches,
            );
            let rebuilt = match choosing {
                true => limits::within(rebuilt)?,
                false => Some(rebuilt?),
            };
            let Some(rebuilt) = rebuilt else {
                continue;
            };
            let ordinals = body_ordinals(rebuilt.read_bodies())?;
            let more: Vec<u32> = ordinals
                .iter()
                .copied()
                .filter(|ordinal| !wanted.contains(ordinal))
                .collect();
            let size: usize = rebuilt.read_bodies().iter().map(|body| body.len()).sum();
            if !self.prepared.is_empty()
                && (wanted.len() + more.len() > VALUE_ROOM || bytes + size > PREPARED_BYTES)
            {
                break;
            }
            wanted.extend(more);
            bytes += size;
            if self.memo.is_some() {
                shared.extend(rebuilt.read_elements(root.role));
            }
            self.prepared.insert(root.object_id, rebuilt);
        }
        if self.prepared.len() < 2 {
            // One leaf looks up its own values, as before.
            return Ok(());
        }
        let missing = self.unretained(&wanted);
        if missing.is_empty() {
            return Ok(());
        }
        if self.values.len() + missing.len() > VALUE_ROOM {
            // Dropped whole, as `stored_values` does, then the window's values
            // are fetched together.
            self.counters.value_cache_evictions = self
                .counters
                .value_cache_evictions
                .saturating_add(self.values.len() as u64);
            self.values.clear();
        }
        let missing = self.unretained(&wanted);
        let found = connection.inode_values(&missing)?;
        if found.len() != missing.len() {
            return Err(StorageError::Integrity("metadata value count"));
        }
        self.counters.value_lookups = self.counters.value_lookups.saturating_add(1);
        self.counters.value_rows = self.counters.value_rows.saturating_add(found.len() as u64);
        self.values.extend(missing.into_iter().zip(found));
        Ok(())
    }

    /// The ordinals of `wanted` whose values are not retained, ascending.
    fn unretained(&self, wanted: &HashSet<u32>) -> Vec<u32> {
        let absent = |ordinal: &u32| !self.values.contains_key(ordinal);
        let mut missing: Vec<u32> = wanted.iter().copied().filter(absent).collect();
        missing.sort_unstable();
        missing
    }

    /// [`Self::prepare_leaves`] for a per-object demand (#818 H5), with the
    /// same window, bounds and calls. A leaf whose rebuild fails, or one of
    /// whose ordinals the window's lookup finds no stored value for, leaves
    /// the window and is returned with the failure its own read meets there
    /// (its read rebuilds it, then looks its values up, the same way); the
    /// other leaves stay prepared. A failure `ends_demand` names (session,
    /// transport) and a failed lookup call fail the call.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare_leaves_each(
        &mut self,
        source: &crate::read::Fetch,
        capacities: &StorageCapacities,
        ceiling: i64,
        workspace: &mut DecompressionWorkspace,
        roots: &[ObjectLocation],
        mut caches: Option<PooledCaches<'_>>,
        ends_demand: fn(&StorageError) -> bool,
    ) -> StorageResult<Vec<(ObjectId, StorageError)>> {
        self.prepared.clear();
        let mut failed: Vec<(ObjectId, StorageError)> = Vec::new();
        let mut window = Vec::new();
        let none = Window::new();
        let mut wanted = HashSet::new();
        let mut bytes = 0usize;
        for root in roots {
            if self.prepared.len() == PREPARED_LEAVES {
                break;
            }
            if root.role != layerfs_content::ObjectRole::InodeLeaf
                || self.prepared.contains_key(&root.object_id)
                || failed.iter().any(|(id, _)| *id == root.object_id)
            {
                continue;
            }
            let caches = caches.as_mut().map(|caches| PooledCaches {
                encoded: &mut *caches.encoded,
                decoded: &mut *caches.decoded,
            });
            let rebuilt = self
                .rebuild(source, capacities, ceiling, workspace, *root, &none, caches)
                .and_then(|rebuilt| Ok((body_ordinals(rebuilt.read_bodies())?, rebuilt)));
            let (ordinals, rebuilt) = match rebuilt {
                Ok(rebuilt) => rebuilt,
                Err(error) if ends_demand(&error) => return Err(error),
                Err(error) => {
                    failed.push((root.object_id, error));
                    continue;
                }
            };
            let more: Vec<u32> = ordinals
                .iter()
                .copied()
                .filter(|ordinal| !wanted.contains(ordinal))
                .collect();
            let size: usize = rebuilt.read_bodies().iter().map(|body| body.len()).sum();
            if !self.prepared.is_empty()
                && (wanted.len() + more.len() > VALUE_ROOM || bytes + size > PREPARED_BYTES)
            {
                break;
            }
            wanted.extend(more);
            bytes += size;
            self.prepared.insert(root.object_id, rebuilt);
            window.push((root.object_id, ordinals));
        }
        if self.prepared.len() < 2 {
            // One leaf looks up its own values, as before.
            return Ok(failed);
        }
        let missing = self.unretained(&wanted);
        if missing.is_empty() {
            return Ok(failed);
        }
        if self.values.len() + missing.len() > VALUE_ROOM {
            self.counters.value_cache_evictions = self
                .counters
                .value_cache_evictions
                .saturating_add(self.values.len() as u64);
            self.values.clear();
        }
        let missing = self.unretained(&wanted);
        let found = source.inode_values_found(&missing)?;
        self.counters.value_lookups = self.counters.value_lookups.saturating_add(1);
        self.counters.value_rows = self.counters.value_rows.saturating_add(found.len() as u64);
        self.values.extend(found);
        for (id, ordinals) in window {
            if ordinals
                .iter()
                .any(|ordinal| !self.values.contains_key(ordinal))
            {
                self.prepared.remove(&id);
                failed.push((id, StorageError::Integrity("metadata ordinal missing")));
            }
        }
        Ok(failed)
    }

    /// The physical body and the authenticated canonical bytes of one pooled
    /// locator, for a Save that reuses the ordinals of the leaf's values.
    pub(crate) fn leaf_parts_with_caches(
        &mut self,
        connection: &dyn Source,
        capacities: &StorageCapacities,
        ceiling: i64,
        workspace: &mut DecompressionWorkspace,
        root: ObjectLocation,
        caches: Option<PooledCaches<'_>>,
    ) -> StorageResult<(Vec<u8>, VerifiedObject)> {
        self.reconstruct_leaf(connection, capacities, ceiling, workspace, root, caches)
    }

    fn reconstruct_leaf(
        &mut self,
        connection: &dyn Source,
        capacities: &StorageCapacities,
        ceiling: i64,
        workspace: &mut DecompressionWorkspace,
        root: ObjectLocation,
        caches: Option<PooledCaches<'_>>,
    ) -> StorageResult<(Vec<u8>, VerifiedObject)> {
        if root.role != layerfs_content::ObjectRole::InodeLeaf {
            return Err(StorageError::Integrity("pooled record role"));
        }
        self.chain_encoded = 0;
        self.chain_canonical = 0;
        let rebuilt = match self.prepared.remove(&root.object_id) {
            Some(rebuilt)
                if rebuilt.chain.first() == Some(&root)
                    && rebuilt.owed.is_none_or(|base| self.remembers(&base)) =>
            {
                rebuilt
            }
            // Not prepared, or on a base of its window that is not known
            // to be authentic: read down to one that is.
            _ => self.rebuild(
                connection,
                capacities,
                ceiling,
                workspace,
                root,
                &Window::new(),
                caches,
            )?,
        };
        self.chain_canonical = rebuilt.canonical_work;
        self.chain_encoded = rebuilt.encoded_work;
        self.chain_depth = rebuilt.facts.last().map_or(0, |facts| facts.depth);
        // One lookup resolves the ordinals of every body this rebuild read.
        // Each of those elements is then rebuilt to canonical bytes and
        // checked against its own identity, the root last: a valid dependent
        // cannot hide a wrong base, and a wrong stored value can only fail
        // the read. A known base passed the same check when it was kept.
        let ordinals = body_ordinals(rebuilt.read_bodies())?;
        let values = self.stored_values(connection, &ordinals)?;
        let mut canonical = None;
        for (location, body) in rebuilt.chain.iter().rev().zip(rebuilt.read_bodies()) {
            canonical = Some(canonical_from_body(*location, body, &ordinals, &values)?);
        }
        if let Some(memo) = self.memo.as_mut() {
            // Authenticated just above, with the chain facts up to here.
            for (id, known) in rebuilt.read_elements(root.role) {
                memo.insert(id, known);
            }
        }
        let Rebuilt {
            mut bodies,
            root: decoded_id,
            ..
        } = rebuilt;
        if decoded_id != Some(root.object_id) {
            return Err(StorageError::Integrity("pooled canonical root"));
        }
        let body = bodies
            .pop()
            .ok_or(StorageError::Integrity("pooled chain empty"))?;
        Ok((
            Arc::unwrap_or_clone(body),
            canonical.ok_or(StorageError::Integrity("pooled canonical root"))?,
        ))
    }

    /// The direct base identity one stored pooled locator names.
    ///
    /// `None` when the leaf is stored in full. The writer's depth walk reads a
    /// chain's edges without decoding it, and does so through the same pack cache
    /// the acquisition that follows uses, so an edge costs no second fetch.
    pub fn stored_base(
        &mut self,
        connection: &dyn Source,
        workspace: &mut DecompressionWorkspace,
        location: &ObjectLocation,
    ) -> StorageResult<Option<ObjectId>> {
        self.stored_base_with_caches(connection, workspace, location, None)
    }
    pub(crate) fn stored_base_with_caches(
        &mut self,
        connection: &dyn Source,
        workspace: &mut DecompressionWorkspace,
        location: &ObjectLocation,
        mut caches: Option<PooledCaches<'_>>,
    ) -> StorageResult<Option<ObjectId>> {
        let record = self.record(connection, workspace, location, caches.as_mut())?;
        let base = pooled_base(&record)?;
        if let Some(base) = base {
            // The depth walk locates `base` next (`DepthCache::cost_of`).
            self.locate_ahead(connection, workspace, location, base, caches.as_ref())?;
        }
        Ok(base)
    }

    /// Before the walk locates `base`, the base `child`'s record names: lets
    /// the source locate the deeper bases with it (#768,
    /// [`Source::locate_ahead`]), from the walk's own pack cache.
    pub(super) fn locate_ahead(
        &self,
        connection: &dyn Source,
        workspace: &mut DecompressionWorkspace,
        child: &ObjectLocation,
        base: ObjectId,
        caches: Option<&PooledCaches<'_>>,
    ) -> StorageResult<()> {
        let packs = caches.map_or(&self.packs, |caches| &*caches.encoded);
        connection.locate_ahead(child, base, packs, workspace)
    }

    pub(super) fn record(
        &mut self,
        connection: &dyn Source,
        workspace: &mut DecompressionWorkspace,
        location: &ObjectLocation,
        caches: Option<&mut PooledCaches<'_>>,
    ) -> StorageResult<Vec<u8>> {
        self.counters.physical_record_calls = self.counters.physical_record_calls.saturating_add(1);
        if location.canonical_length > crate::policy::INODE_LEAF_LIMIT {
            return Err(StorageError::Integrity("inode leaf length"));
        }
        let mut work = PoolReadCounters::default();
        let result = (|| {
            let (packs, groups) = match caches {
                Some(caches) => (&mut *caches.encoded, Some(&mut *caches.decoded)),
                None => (&mut self.packs, None),
            };
            // A group the walk has to fetch comes with the groups of its
            // recorded chain, in one read where the source batches chains
            // (#768), as the ordinary walk's `group_of` does. A held group
            // asks nothing, so a walk that a known base stops reads no more.
            if packs
                .held(location.pack_id, location.group_number)
                .is_none()
            {
                connection.prefetch_chain(location, packs)?;
            }
            let (fetched, bytes) =
                packs.acquire_groups(connection, location.pack_id, &[location.group_number])?;
            if fetched {
                self.counters.pack_fetches = self.counters.pack_fetches.saturating_add(1);
                self.counters.pack_bytes = self.counters.pack_bytes.saturating_add(bytes as u64);
            }
            let selected = packs
                .group(connection, location.pack_id, location.group_number)?
                .ok_or(StorageError::Integrity("encoded pooled group cache"))?;
            let crate::encoding::GroupSlice {
                header,
                view,
                bytes: selected,
            } = selected;
            if header.lane != PackLane::Ordinary {
                return Err(StorageError::Integrity("pooled leaf lane"));
            }
            let body: Cow<'_, [u8]> = match view.codec {
                GroupCodec::Raw => Cow::Owned(selected.to_vec()),
                GroupCodec::Zstandard => match groups {
                    Some(groups) => {
                        if groups
                            .get(location.pack_id, location.group_number)
                            .is_some()
                        {
                            work.physical_group_cache_hits = 1;
                        } else {
                            let decoded =
                                workspace.decompress_group(selected, view.decoded_length)?;
                            work.physical_group_decodes = 1;
                            work.physical_group_decoded_bytes = decoded.len() as u64;
                            groups.insert(location.pack_id, location.group_number, decoded)?;
                        }
                        Cow::Borrowed(
                            groups
                                .get(location.pack_id, location.group_number)
                                .ok_or(StorageError::Integrity("decoded group cache"))?,
                        )
                    }
                    None => {
                        let decoded = workspace.decompress_group(selected, view.decoded_length)?;
                        work.physical_group_decodes = 1;
                        work.physical_group_decoded_bytes = decoded.len() as u64;
                        Cow::Owned(decoded)
                    }
                },
            };
            if body.len() != view.decoded_length {
                return Err(StorageError::Integrity("group body length"));
            }
            let record = crate::encoding::decode::framed_record(&body, location.record_number)?;
            // A whole program page is its tag and a canonical page that may itself
            // reach the metadata record limit (#92).
            let limit = if crate::encoding::pool::program_page::is_program_role(location.role) {
                crate::encoding::pool::program_page::PAGE_RECORD_LIMIT
            } else {
                METADATA_RECORD_LIMIT
            };
            if record.len() > limit {
                return Err(StorageError::Integrity("pooled record limit"));
            }
            Ok(record.to_vec())
        })();
        self.counters.accumulate(work);
        result
    }

    /// Shares the owner's immutable ordinary encoded and decoded groups.
    /// Mutable pooled-value input stays reader-local and is invalidated after writes.
    pub(crate) fn leaf_canonical_with_caches(
        &mut self,
        connection: &dyn Source,
        capacities: &StorageCapacities,
        ceiling: i64,
        workspace: &mut DecompressionWorkspace,
        root: ObjectLocation,
        caches: Option<PooledCaches<'_>>,
    ) -> StorageResult<VerifiedObject> {
        if caches.is_some() && root.pack_id > ceiling {
            return Err(StorageError::VisibilityCeiling {
                pack_id: root.pack_id,
                ceiling,
            });
        }
        self.counters.leaf_requests = self.counters.leaf_requests.saturating_add(1);
        self.reconstruct_leaf(connection, capacities, ceiling, workspace, root, caches)
            .map(|(_, canonical)| canonical)
    }
}
fn ordinal_missing() -> StorageError {
    StorageError::Integrity("metadata ordinal missing")
}

/// Canonical bytes of one pooled body over already fetched values (`stored[i]`
/// of `ordinals[i]`, ascending), checked against the identity its locator
/// states.
fn canonical_from_body(
    root: ObjectLocation,
    body: &[u8],
    ordinals: &[u32],
    stored: &[[u8; INODE_VALUE_BYTES]],
) -> StorageResult<VerifiedObject> {
    let (prefix, rows) = decode_pooled_body(body)?;
    let values = rows
        .iter()
        .map(|row| {
            let at = ordinals
                .binary_search(&row.ordinal)
                .map_err(|_| ordinal_missing())?;
            stored.get(at).copied().ok_or_else(ordinal_missing)
        })
        .collect::<StorageResult<Vec<_>>>()?;
    let canonical = rebuild_leaf(&prefix, &rows, &values)?;
    if canonical.len() != root.canonical_length {
        return Err(StorageError::Integrity("pooled canonical length"));
    }
    VerifiedObject::verify(root.object_id, canonical).map_err(|error| match error {
        layerfs_content::ContentError::ObjectLimitExceeded { .. } => {
            StorageError::Integrity("pooled canonical limit")
        }
        _ => StorageError::Integrity("pooled canonical identity"),
    })
}
/// The direct base identity one pooled leaf record names, or `None` when FULL.
///
/// A pooled leaf keeps its base in the record (`pool::leaf::PooledRecord::Delta`),
/// which is the same fact the ordinary lanes keep in theirs, so one reader serves
/// both: an unparsable record is an integrity failure, not a chain that ends.
fn pooled_base(record: &[u8]) -> StorageResult<Option<ObjectId>> {
    Ok(match leaf::parse(record)? {
        leaf::PooledRecord::Full(_) => None,
        leaf::PooledRecord::Delta { base, .. } => Some(base),
    })
}

/// Every ordinal the pooled bodies name, ascending.
fn body_ordinals(bodies: &[Arc<Vec<u8>>]) -> StorageResult<Vec<u32>> {
    let mut ordinals = Vec::new();
    for body in bodies {
        let (_, rows) = decode_pooled_body(body)?;
        if rows.len() > MAXIMUM_LEAF_ROWS {
            return Err(StorageError::Integrity("pooled row count"));
        }
        ordinals.extend(rows.iter().map(|row| row.ordinal));
    }
    ordinals.sort_unstable();
    ordinals.dedup();
    Ok(ordinals)
}
