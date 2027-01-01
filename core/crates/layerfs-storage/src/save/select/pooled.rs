//! Pooled leaf selection: ordinal assignment for inode values and COPY/INSERT
//! selection against a stored base, through the ports.
//!
//! A value keeps the ordinal it already has in a base leaf the caller named.
//! A value no base holds gets a new ordinal from this Save's reserved block and
//! becomes one stored row, published before the leaf that names it. Nothing is
//! rebuilt from history: the only memory of earlier values is the base leaf
//! itself and a bounded memo of what this Save assigned.
use super::super::{prepare::source::WaveSource, state::State};
use crate::{
    encoding::{
        limits,
        pool::{delta, leaf},
        EncodedRecord,
    },
    error::{StorageError, StorageResult},
    location::Source,
    pack::layout::PackLane,
    policy::METADATA_INDEX_VALUES,
};
use layerfs_content::{
    inode_leaf::{PoolingLeaf, INODE_VALUE_BYTES},
    FinalizedObject, ObjectId, ObjectRole,
};
use std::collections::{BTreeMap, BTreeSet};

/// One stored leaf the caller named as a likely predecessor.
struct Base {
    id: ObjectId,
    body: Vec<u8>,
    /// Chain depth as the depth walk counted it.
    depth: u8,
    /// Chain depth, canonical and encoded work as the read of `body` found them.
    read_depth: u8,
    chain_canonical: u64,
    chain_encoded: u64,
    /// Unpooled canonical bytes, kept only when write-side retention tracking is active.
    canonical: Option<Vec<u8>>,
}

/// Candidate filter of one value: a 64-bit mix of all 73 bytes. A filter of
/// only some bytes let two values that differ elsewhere (the same content and
/// mode with another mtime) share one memo entry, so the second one's later
/// copies in the same Save each took a new ordinal (#91).
fn fingerprint(value: &[u8; INODE_VALUE_BYTES]) -> u64 {
    value
        .chunks(8)
        .fold(0x9e37_79b9_7f4a_7c15_u64, |hash, chunk| {
            let mut word = [0_u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            (hash ^ u64::from_le_bytes(word))
                .wrapping_mul(0x0000_0100_0000_01b3)
                .rotate_left(29)
        })
}

impl State<'_> {
    pub(super) fn select_pooled(
        &mut self,
        object: &FinalizedObject,
        advisory: &[ObjectId],
    ) -> StorageResult<EncodedRecord> {
        let input = PoolingLeaf::decode(object.canonical())?;
        let mut known = BTreeMap::<[u8; INODE_VALUE_BYTES], u32>::new();
        let mut bases = self.pooled_bases(advisory, &mut known)?;
        // Values no base holds may still be ones this Save already assigned,
        // which is the common case while a whole tree is first saved.
        let mut candidates = BTreeSet::new();
        for row in input.rows() {
            if !known.contains_key(&row.value) {
                if let Some(ordinal) = self.value_memo.get(&fingerprint(&row.value)) {
                    candidates.insert(*ordinal);
                }
            }
        }
        if !candidates.is_empty() {
            let ordinals: Vec<u32> = candidates.into_iter().collect();
            let source = WaveSource {
                fetch: &self.storage.source,
                packer: &self.packer,
                signatures: &self.signatures,
                values: &self.values,
            };
            for (ordinal, value) in ordinals.iter().zip(source.inode_values(&ordinals)?) {
                known.entry(value).or_insert(*ordinal);
            }
        }
        let fresh_count = input
            .rows()
            .iter()
            .filter(|row| !known.contains_key(&row.value))
            .map(|row| row.value)
            .collect::<BTreeSet<_>>()
            .len();
        if fresh_count > 0
            && fresh_count as u64 > self.ordinal_end.saturating_sub(self.next_ordinal)
        {
            self.reserve_ordinals(fresh_count.max(self.storage.reservations.ordinals))?;
        }
        let mut ordinals = Vec::with_capacity(input.rows().len());
        for row in input.rows() {
            let ordinal = if let Some(ordinal) = known.get(&row.value) {
                self.pool_stats.reused_values += 1;
                *ordinal
            } else {
                if self.next_ordinal >= self.ordinal_end {
                    return Err(StorageError::Integrity(
                        "metadata ordinal reservation exhausted",
                    ));
                }
                let ordinal = u32::try_from(self.next_ordinal)
                    .map_err(|_| StorageError::Integrity("metadata ordinal maximum"))?;
                self.next_ordinal += 1;
                known.insert(row.value, ordinal);
                self.values.insert(ordinal, row.value);
                // The memo is dropped whole at its bound: the cost of a miss is
                // one more stored row for a repeated value, never a failure.
                if self.value_memo.len() >= METADATA_INDEX_VALUES {
                    self.value_memo.clear();
                }
                self.value_memo
                    .entry(fingerprint(&row.value))
                    .or_insert(ordinal);
                self.pool_stats.new_values += 1;
                ordinal
            };
            ordinals.push(ordinal);
        }
        let body = input.body(&ordinals)?;
        let started = std::time::Instant::now();
        let full = leaf::encode_full(&body);
        super::super::SaveProfile::charge(&mut self.profile.full_ns, started);
        let full = full?;
        self.pool_stats.leaves += 1;
        // A program that would win on a base this Save has not stored yet
        // waits for it, and the bases are read and tried again: another
        // writer's body of it may hold other ordinals (#1439). The values of
        // this leaf keep theirs.
        let already_noted = loop {
            let counted = self.pool_stats;
            let retention_counted = self.retention.as_ref().map(|tracker| tracker.counters);
            let (Some(record), noted) = self.pooled_program(object, &bases, &body, &full)? else {
                break None;
            };
            match record.base.filter(|base| self.unsettled(*base)) {
                None => {
                    if let Some(tracker) = self.retention.as_deref_mut() {
                        for &id in advisory {
                            if Some(id) != record.base && Some(id) != noted {
                                tracker.note_broken_base(id);
                            }
                        }
                    }
                    return Ok(record);
                }
                Some(base) => {
                    self.pool_stats = counted;
                    if let (Some(tracker), Some(rc)) =
                        (self.retention.as_deref_mut(), retention_counted)
                    {
                        tracker.counters = rc;
                    }
                    self.store_first(base)?;
                    bases = self.pooled_bases(advisory, &mut BTreeMap::new())?;
                }
            }
        };
        if let Some(tracker) = self.retention.as_deref_mut() {
            for &id in advisory {
                if Some(id) != already_noted {
                    tracker.note_broken_base(id);
                }
            }
        }
        self.pool_stats.full_leaves += 1;
        crate::encoding::delta::select::note_depth(&mut self.pool_stats.depths, 0);
        Ok(EncodedRecord {
            lane: PackLane::Ordinary,
            record: full,
            canonical_length: object.canonical_len(),
            raw_length: body.len(),
            base: None,
            depth: 0,
        })
    }
    /// The program that stores `object` on the first of `bases` it may use,
    /// if it is shorter than `full`.
    fn pooled_program(
        &mut self,
        object: &FinalizedObject,
        bases: &[Base],
        body: &[u8],
        full: &[u8],
    ) -> StorageResult<(Option<EncodedRecord>, Option<ObjectId>)> {
        if self.retention_mode == crate::encoding::delta::retention::MetadataDeltaMode::AlwaysFull {
            return Ok((None, None));
        }
        let capacities = self.storage.capacities();
        let cap = capacities.metadata_delta_max_depth;
        let mut already_noted = None;
        for base in bases {
            // Another writer built the base on this very leaf (`select.rs`, #1439).
            if base.depth > 0 && self.storage.source.located_here(&object.id()) {
                continue;
            }
            if base.depth >= cap {
                self.pool_stats.depth_capped += 1;
                continue;
            }
            // Counted below the cap, but its read found it there or past it:
            // nobody could read a record on it (#1477). One this Save has not
            // stored yet is read again before it is used.
            if base.read_depth >= cap
                && self.storage.source.save_settles()
                && !self.unsettled(base.id)
            {
                self.pool_stats.counted_short += 1;
                continue;
            }
            if base
                .chain_canonical
                .saturating_add(object.canonical_len() as u64)
                > capacities.metadata_chain_canonical_limit
                || base.chain_encoded.saturating_add(full.len() as u64)
                    > capacities.metadata_chain_encoded_limit
            {
                self.pool_stats.work_exceeded += 1;
                continue;
            }
            self.pool_stats.trials += 1;
            let mut budget = crate::policy::METADATA_MATCH_BUDGET_BYTES;
            let started = std::time::Instant::now();
            let program = delta::build(base.id, &base.body, body, &mut budget);
            super::super::SaveProfile::charge(&mut self.profile.delta_ns, started);
            if let Some(program) = program? {
                if program.len() < full.len() {
                    let depth = base.depth.saturating_add(1);
                    if let (Some(tracker), Some(base_canonical)) =
                        (self.retention.as_deref_mut(), base.canonical.as_deref())
                    {
                        let source = WaveSource {
                            fetch: &self.storage.source,
                            packer: &self.packer,
                            signatures: &self.signatures,
                            values: &self.values,
                        };
                        let saving = full.len().saturating_sub(program.len());
                        if tracker.should_store_full(
                            ObjectRole::InodeLeaf,
                            base.id,
                            base_canonical,
                            object.canonical(),
                            saving,
                            depth,
                            &source,
                            &capacities,
                            &mut self.packs,
                            &mut self.pool,
                            &mut self.groups,
                            &mut self.decode,
                        )? {
                            already_noted = Some(base.id);
                            break;
                        }
                    }
                    self.pool_stats.delta_leaves += 1;
                    crate::encoding::delta::select::note_depth(&mut self.pool_stats.depths, depth);
                    return Ok((
                        Some(EncodedRecord {
                            lane: PackLane::Ordinary,
                            record: program,
                            canonical_length: object.canonical_len(),
                            raw_length: body.len(),
                            base: Some(base.id),
                            depth,
                        }),
                        already_noted,
                    ));
                }
            }
            break;
        }
        Ok((None, already_noted))
    }
    /// Reads every stored inode leaf the caller named, authenticated, and adds
    /// the ordinal of each of its values to `known`. A base too deep to carry
    /// another delta still gives its rows their ordinals.
    fn pooled_bases(
        &mut self,
        advisory: &[ObjectId],
        known: &mut BTreeMap<[u8; INODE_VALUE_BYTES], u32>,
    ) -> StorageResult<Vec<Base>> {
        let capacities = self.storage.capacities();
        let source = WaveSource {
            fetch: &self.storage.source,
            packer: &self.packer,
            signatures: &self.signatures,
            values: &self.values,
        };
        let mut bases = Vec::new();
        for id in advisory {
            let Some(location) = source.location(*id, i64::MAX)? else {
                continue;
            };
            if location.role != ObjectRole::InodeLeaf {
                continue;
            }
            let reader = &mut self.pool;
            let groups = &mut self.groups;
            let packs = &mut self.packs;
            let cost = self.depths.cost_of(
                &source,
                &mut self.decode,
                *id,
                |source, workspace, location| {
                    // The pool reader keeps the encoded account of a pooled chain
                    // (`chain_encoded` below), so the walk measures no width.
                    reader
                        .stored_base_with_caches(
                            source,
                            workspace,
                            location,
                            Some(crate::encoding::pool::read::PooledCaches {
                                encoded: &mut *packs,
                                decoded: &mut *groups,
                            }),
                        )
                        .map(|base| crate::encoding::delta::read::ChainEdge { base, width: 0 })
                },
            );
            // An earlier build can have left one past a limit: nobody can read
            // it, so it is no base (#1439).
            let Some(cost) = limits::within(cost)?.flatten() else {
                continue;
            };
            if cost.depth > capacities.metadata_delta_max_depth {
                continue;
            }
            let parts = self.pool.leaf_parts_with_caches(
                &source,
                &capacities,
                i64::MAX,
                &mut self.decode,
                location,
                Some(crate::encoding::pool::read::PooledCaches {
                    encoded: &mut self.packs,
                    decoded: &mut self.groups,
                }),
            );
            let past =
                |error: &StorageError| matches!(error, StorageError::Integrity(limits::LEAF_DEPTH));
            if parts.as_ref().err().is_some_and(past) && source.recounts() {
                self.pool_stats.counted_short += 1;
            }
            let Some((body, canonical)) = limits::within(parts)? else {
                continue;
            };
            if self.storage.carries_pages() {
                // A merge in this Commit compares the same page.
                let lent = self.pool.memo_bytes();
                let stored = source.settled(*id);
                self.resolved.keep(*id, canonical.as_bytes(), lent, stored);
            }
            let stored = PoolingLeaf::decode(canonical.as_bytes())?;
            for (row, pooled) in stored.rows().iter().zip(leaf::rows(&body)?) {
                known.entry(row.value).or_insert(pooled.ordinal);
            }
            let (read_depth, chain_canonical) = self.pool.chain_read();
            let base_canonical = self.retention.is_some().then(|| canonical.into_bytes());
            bases.push(Base {
                id: *id,
                body,
                depth: cost.depth,
                read_depth,
                chain_canonical,
                chain_encoded: self.pool.chain_encoded_bytes(),
                canonical: base_canonical,
            });
        }
        Ok(bases)
    }
}
