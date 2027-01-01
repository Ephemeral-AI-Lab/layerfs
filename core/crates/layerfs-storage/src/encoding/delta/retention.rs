//! Write-side metadata delta retention policy and bounded Save tracker (#1601).
//!
//! Under GC §6.2 every retained delta base must keep all of its logical children.
//! When enabled, this module decides whether a candidate metadata delta would pin
//! obsolete children and stores a FULL page instead, leaving readers, GC mark,
//! full audit and the Store schema unchanged.
//!
//! Byte-estimation heuristic limits for `Ratio`:
//! - Only `ObjectRole::FileState` resolves `logical_len` (which overcounts
//!   sparse/zero-hole files); dropped `DirectoryBranch`, `DirectoryLeaf`,
//!   `ExtentBranch`, `AttributeBranch`, `AttributeLeaf`, `WholeFile`, and
//!   `Symlink` charge only `canonical_length`.
//! - `ExtentLeaf` hints use slice `logical_length()` rather than full chunk
//!   size; `ExtentBranch` hints use `cumulative_logical_end` spans.
//! - `Ratio(r)` scales the current step's dropped bytes by chain depth
//!   (`obsolete_bytes * new_depth > r * delta_saving`). This bounds uncollected
//!   tail debt to `<= r * saving` for uniform-width repeated overwrites with
//!   constant saving, and to the harmonic sum `<= H_D * r * saving` (`H_8 ≈ 2.72`
//!   at default max depth 8) across arbitrary shrinking drops without
//!   cross-commit state.
//! - Any dropped id missing from `locate_batch`, or whose `FileState` cannot be
//!   decoded (non-call failures), breaks conservatively instead of charging 0 B
//!   or `canonical_length`; session, transport, and unknown-outcome errors
//!   (`crate::read::call_failure`) propagate unchanged.
//!
//! The default mode is [`MetadataDeltaMode::KeepAll`] (current behaviour).
//! Opt-in modes are selected explicitly in memory through
//! [`crate::StoragePolicy::with_metadata_delta_mode`],
//! [`crate::Storage::with_metadata_delta_mode`], or
//! `Store::set_metadata_delta_mode`; the persisted Store policy is unchanged.

use crate::encoding::{
    delta::read::{BodyCaches, Resolver},
    DecompressionWorkspace, GroupCache, PackCache,
};
use crate::location::{ObjectLocation, Source};
use crate::policy::StorageCapacities;
use layerfs_content::file::mapping;
use layerfs_content::filesystem::tree::directory::{decode_directory_page, DirectoryPage};
use layerfs_content::filesystem::tree::inode::{decode_inode_page, InodePage};
use layerfs_content::inode_leaf::InodeMetadata;
use layerfs_content::{ObjectId, ObjectRole};

/// Capacity of each bounded open-addressed id table (load factor <= 0.5).
pub const TRACKER_SET_CAPACITY: usize = 4_096;
const TRACKER_TABLE_SLOTS: usize = TRACKER_SET_CAPACITY * 2;
const TRACKER_WORDS: usize = TRACKER_TABLE_SLOTS / 64;

/// Write-side policy for reference-bearing, delta-eligible metadata roles:
/// `InodeLeaf`, `InodeBranch`, `ExtentLeaf`, `ExtentBranch`, `DirectoryBranch`.
/// `DirectoryLeaf` holds no object references and is unaffected.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MetadataDeltaMode {
    /// Keep current behaviour: accept any shorter delta that fits chain budgets.
    #[default]
    KeepAll,
    /// Always store FULL for all five reference-bearing metadata roles.
    AlwaysFull,
    /// Store FULL whenever any base child reference is absent from target and
    /// same-wave emitted children, propagating breaks up parent branches.
    AnyDropped,
    /// Store FULL when estimated truly obsolete bytes exceed `ratio * saving`,
    /// excluding same-wave emitted children, same-Save PREFIX bases, and
    /// directly chained `FileState` mapping roots; propagates breaks upward.
    Ratio(u64),
}

impl MetadataDeltaMode {
    /// Parses `off`, `always-full`, `any-dropped`, or `<ratio>x` (e.g. `8x`, `32x`).
    pub fn parse(spec: &str) -> Option<Self> {
        let trimmed = spec.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("off") || trimmed == "keep-all" {
            return Some(Self::KeepAll);
        }
        if trimmed.eq_ignore_ascii_case("always-full") {
            return Some(Self::AlwaysFull);
        }
        if trimmed.eq_ignore_ascii_case("any-dropped") {
            return Some(Self::AnyDropped);
        }
        if let Some(num) = trimmed
            .strip_suffix('x')
            .or_else(|| trimmed.strip_suffix('X'))
        {
            let ratio: u64 = num.parse().ok()?;
            return Some(Self::Ratio(ratio));
        }
        None
    }

    /// True when the role carries `ObjectId` children and can be delta-encoded.
    pub const fn is_reference_bearing_delta_role(role: ObjectRole) -> bool {
        matches!(
            role,
            ObjectRole::InodeLeaf
                | ObjectRole::InodeBranch
                | ObjectRole::ExtentLeaf
                | ObjectRole::ExtentBranch
                | ObjectRole::DirectoryBranch
        )
    }

    /// True when a Save needs a [`RetentionTracker`] for this mode.
    pub const fn needs_tracker(self) -> bool {
        matches!(self, Self::AnyDropped | Self::Ratio(_))
    }
}

/// Decision counters recorded by [`RetentionTracker`] for diagnostics/benchmarks.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RetentionCounters {
    /// Metadata delta candidates inspected.
    pub checked: u64,
    /// Candidates kept as delta via raw-order equality fast path (no sort).
    pub fast_equal: u64,
    /// Candidates kept as delta with no dropped references after diff.
    pub no_dropped: u64,
    /// Candidates kept as delta because dropped bytes stayed within ratio.
    pub below_ratio: u64,
    /// Candidates broken to FULL because a dropped child broke earlier.
    pub propagated_breaks: u64,
    /// Candidates broken to FULL because dropped refs exceeded the policy.
    pub dropped_breaks: u64,
    /// Dropped refs excluded as same-wave emitted children.
    pub skipped_emitted: u64,
    /// Dropped refs excluded as same-Save PREFIX bases.
    pub skipped_prefix: u64,
    /// Dropped refs excluded as directly chained FileState mapping roots.
    pub skipped_chained: u64,
    /// Batched `locate` calls issued for dropped refs lacking size hints.
    pub locate_calls: u64,
    /// Total ids sent across those batched `locate` calls.
    pub locate_ids: u64,
    /// Times any bounded tracking set reached capacity.
    pub set_overflows: u64,
}

/// Fixed-capacity open-addressed set of BLAKE3 `ObjectId`s (load <= 0.5).
///
/// Uses the first 8 bytes of the content hash directly as the table index,
/// giving O(1) lookup and insert with zero per-entry heap allocation.
pub struct FixedIdSet {
    used: Box<[u64; TRACKER_WORDS]>,
    slots: Box<[ObjectId]>,
    len: usize,
    overflowed: bool,
}

impl FixedIdSet {
    /// Allocates an empty fixed-capacity table.
    pub fn new() -> Self {
        Self {
            used: Box::new([0_u64; TRACKER_WORDS]),
            slots: vec![ObjectId::for_bytes(b""); TRACKER_TABLE_SLOTS].into_boxed_slice(),
            len: 0,
            overflowed: false,
        }
    }

    #[inline]
    fn start_slot(id: &ObjectId) -> usize {
        let bytes = id.as_bytes();
        let word = u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]);
        (word as usize) & (TRACKER_TABLE_SLOTS - 1)
    }

    #[inline]
    fn is_used(&self, slot: usize) -> bool {
        (self.used[slot >> 6] & (1_u64 << (slot & 63))) != 0
    }

    #[inline]
    fn set_used(&mut self, slot: usize) {
        self.used[slot >> 6] |= 1_u64 << (slot & 63);
    }

    /// Inserts `id`; returns `false` if the table is at capacity.
    #[inline]
    pub fn insert(&mut self, id: ObjectId) -> bool {
        let mut slot = Self::start_slot(&id);
        while self.is_used(slot) {
            if self.slots[slot] == id {
                return true;
            }
            slot = (slot + 1) & (TRACKER_TABLE_SLOTS - 1);
        }
        if self.len >= TRACKER_SET_CAPACITY {
            self.overflowed = true;
            return false;
        }
        self.set_used(slot);
        self.slots[slot] = id;
        self.len += 1;
        true
    }

    /// O(1) membership test.
    #[inline]
    pub fn contains(&self, id: &ObjectId) -> bool {
        let mut slot = Self::start_slot(id);
        while self.is_used(slot) {
            if self.slots[slot] == *id {
                return true;
            }
            slot = (slot + 1) & (TRACKER_TABLE_SLOTS - 1);
        }
        false
    }

    /// True once an insertion was declined at capacity.
    #[inline]
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }
}

impl Default for FixedIdSet {
    fn default() -> Self {
        Self::new()
    }
}

/// Per-Save bounded tracking state and reusable scratch buffers.
pub struct RetentionTracker {
    mode: MetadataDeltaMode,
    /// Children kept live by pages admitted in this Save (handles B-tree splits).
    emitted_children: FixedIdSet,
    /// Old payload ids physically pinned as PREFIX delta bases in this Save.
    prefix_bases: FixedIdSet,
    /// Mapping roots directly referenced by a FileState admitted in this Save.
    chained_states: FixedIdSet,
    /// Base page ids that declined a delta in this Save (upward propagation).
    broken_pages: FixedIdSet,
    /// Reusable per-page scratch buffers (cleared per page, bounded by page entries).
    base_refs: Vec<(ObjectId, u64)>,
    target_refs: Vec<(ObjectId, u64)>,
    dropped: Vec<(ObjectId, u64)>,
    to_locate: Vec<ObjectId>,
    /// Counters for diagnostics/benchmarks.
    pub counters: RetentionCounters,
}

impl RetentionTracker {
    /// Creates a tracker for `mode`.
    pub fn new(mode: MetadataDeltaMode) -> Self {
        Self {
            mode,
            emitted_children: FixedIdSet::new(),
            prefix_bases: FixedIdSet::new(),
            chained_states: FixedIdSet::new(),
            broken_pages: FixedIdSet::new(),
            base_refs: Vec::with_capacity(256),
            target_refs: Vec::with_capacity(256),
            dropped: Vec::with_capacity(64),
            to_locate: Vec::with_capacity(64),
            counters: RetentionCounters::default(),
        }
    }

    /// Active mode.
    #[inline]
    pub fn mode(&self) -> MetadataDeltaMode {
        self.mode
    }

    /// Records the direct children of an admitted object in this Save.
    pub fn note_emitted(&mut self, role: ObjectRole, references: &[ObjectId]) {
        if role == ObjectRole::FileState {
            for id in references {
                if !self.chained_states.insert(*id) {
                    self.counters.set_overflows += 1;
                }
            }
            return;
        }
        if !MetadataDeltaMode::is_reference_bearing_delta_role(role) {
            return;
        }
        for id in references {
            if !self.emitted_children.insert(*id) {
                self.counters.set_overflows += 1;
            }
        }
    }

    /// Records a payload delta base physically retained by a PREFIX record in this Save.
    pub fn note_prefix_base(&mut self, base: ObjectId) {
        if !self.prefix_bases.insert(base) {
            self.counters.set_overflows += 1;
        }
    }

    /// Records a metadata base page whose delta was declined so parent branches propagate.
    pub fn note_broken_base(&mut self, base: ObjectId) {
        if !self.broken_pages.insert(base) {
            self.counters.set_overflows += 1;
        }
    }

    /// Returns `Ok(true)` when storing `target` as a delta over `base` would
    /// retain obsolete children under this tracker's mode (so the caller should
    /// store FULL). Propagates call/transport/session/unknown-outcome errors
    /// (`crate::read::call_failure`) unchanged.
    ///
    /// Note: when this returns `Ok(true)`, `base_id` is already recorded via
    /// [`Self::note_broken_base`].
    #[allow(clippy::too_many_arguments)]
    pub fn should_store_full(
        &mut self,
        role: ObjectRole,
        base_id: ObjectId,
        base_canonical: &[u8],
        target_canonical: &[u8],
        delta_saving: usize,
        new_depth: u8,
        source: &dyn Source,
        capacities: &StorageCapacities,
        packs: &mut PackCache,
        pool: &mut crate::encoding::pool::PoolReader,
        groups: &mut GroupCache,
        decode: &mut DecompressionWorkspace,
    ) -> crate::error::StorageResult<bool> {
        let ratio = match self.mode {
            MetadataDeltaMode::KeepAll => return Ok(false),
            MetadataDeltaMode::AlwaysFull => return Ok(true),
            MetadataDeltaMode::AnyDropped => None,
            MetadataDeltaMode::Ratio(ratio) => Some(ratio),
        };
        self.counters.checked += 1;

        self.base_refs.clear();
        self.target_refs.clear();
        if !extract_refs_with_hints(role, base_canonical, &mut self.base_refs)
            || !extract_refs_with_hints(role, target_canonical, &mut self.target_refs)
        {
            // Conservative fallback on unexpected codec layout.
            self.note_broken_base(base_id);
            self.counters.dropped_breaks += 1;
            return Ok(true);
        }

        // Fast path: identical prefix in canonical order (common append/mtime edit).
        if self.base_refs.len() <= self.target_refs.len()
            && self
                .base_refs
                .iter()
                .zip(self.target_refs.iter())
                .all(|(b, t)| b.0 == t.0)
        {
            self.counters.fast_equal += 1;
            return Ok(false);
        }

        // Sorted two-pointer diff into `self.dropped` with zero heap allocations.
        self.base_refs.sort_unstable_by_key(|(id, _)| *id);
        self.target_refs.sort_unstable_by_key(|(id, _)| *id);
        self.dropped.clear();
        let (mut i, mut j) = (0, 0);
        let base_len = self.base_refs.len();
        let target_len = self.target_refs.len();
        while i < base_len {
            let (id, hint) = self.base_refs[i];
            // Deduplicate repeated base entries while keeping max byte hint.
            let mut max_hint = hint;
            while i + 1 < base_len && self.base_refs[i + 1].0 == id {
                i += 1;
                if self.base_refs[i].1 > max_hint {
                    max_hint = self.base_refs[i].1;
                }
            }
            while j < target_len && self.target_refs[j].0 < id {
                j += 1;
            }
            if j >= target_len || self.target_refs[j].0 != id {
                self.dropped.push((id, max_hint));
            }
            i += 1;
        }

        if self.dropped.is_empty() {
            self.counters.no_dropped += 1;
            return Ok(false);
        }

        // If `broken_pages` overflowed, conservatively break any branch page dropping a child.
        let is_branch = matches!(
            role,
            ObjectRole::InodeBranch | ObjectRole::ExtentBranch | ObjectRole::DirectoryBranch
        );
        if is_branch && self.broken_pages.overflowed() {
            self.note_broken_base(base_id);
            self.counters.propagated_breaks += 1;
            return Ok(true);
        }

        let mut obsolete_bytes: u64 = 0;
        let depth_factor = u64::from(new_depth.max(1));
        let threshold = ratio.map(|r| r.saturating_mul(delta_saving as u64));
        self.to_locate.clear();

        for idx in 0..self.dropped.len() {
            let (id, hint) = self.dropped[idx];
            if is_branch && self.broken_pages.contains(&id) {
                self.note_broken_base(base_id);
                self.counters.propagated_breaks += 1;
                return Ok(true);
            }
            if self.emitted_children.contains(&id) {
                self.counters.skipped_emitted += 1;
                continue;
            }
            if ratio.is_some() {
                if self.prefix_bases.contains(&id) {
                    self.counters.skipped_prefix += 1;
                    continue;
                }
                if self.chained_states.contains(&id) {
                    self.counters.skipped_chained += 1;
                    continue;
                }
            }
            match threshold {
                None => {
                    self.note_broken_base(base_id);
                    self.counters.dropped_breaks += 1;
                    return Ok(true);
                }
                Some(limit) => {
                    if hint > 0 {
                        obsolete_bytes = obsolete_bytes.saturating_add(hint);
                        if obsolete_bytes.saturating_mul(depth_factor) > limit {
                            self.note_broken_base(base_id);
                            self.counters.dropped_breaks += 1;
                            return Ok(true);
                        }
                    } else {
                        self.to_locate.push(id);
                    }
                }
            }
        }

        if let Some(limit) = threshold {
            if !self.to_locate.is_empty() {
                self.counters.locate_calls += 1;
                self.counters.locate_ids += self.to_locate.len() as u64;
                let located = match source.locate_batch(&self.to_locate, i64::MAX) {
                    Ok(locs) => locs,
                    Err(error) if crate::read::call_failure(&error) => return Err(error),
                    Err(_) => {
                        self.note_broken_base(base_id);
                        self.counters.dropped_breaks += 1;
                        return Ok(true);
                    }
                };
                if located.len() < self.to_locate.len() {
                    self.note_broken_base(base_id);
                    self.counters.dropped_breaks += 1;
                    return Ok(true);
                }
                for loc in located {
                    let bytes = if loc.role == ObjectRole::FileState {
                        let Some(logical_len) = file_state_logical_len(
                            loc, source, capacities, packs, pool, groups, decode,
                        )?
                        else {
                            self.note_broken_base(base_id);
                            self.counters.dropped_breaks += 1;
                            return Ok(true);
                        };
                        logical_len
                    } else {
                        loc.canonical_length as u64
                    };
                    obsolete_bytes = obsolete_bytes.saturating_add(bytes);
                    if obsolete_bytes.saturating_mul(depth_factor) > limit {
                        self.note_broken_base(base_id);
                        self.counters.dropped_breaks += 1;
                        return Ok(true);
                    }
                }
            }
            self.counters.below_ratio += 1;
        }
        Ok(false)
    }
}

/// Extracts direct child `ObjectId`s with byte-size hints where the page already
/// carries them (`ExtentLeaf`, `ExtentBranch`). Returns `false` if decoding fails.
pub fn extract_refs_with_hints(
    role: ObjectRole,
    canonical: &[u8],
    out: &mut Vec<(ObjectId, u64)>,
) -> bool {
    match role {
        ObjectRole::InodeLeaf => {
            let Ok(InodePage::Leaf { entries }) = decode_inode_page(canonical) else {
                return false;
            };
            for (_, value) in entries {
                out.push((value.content_root, 0));
                if let InodeMetadata::Root(root) = value.metadata_root {
                    out.push((root, 0));
                }
            }
            true
        }
        ObjectRole::InodeBranch => {
            let Ok(InodePage::Branch { children, .. }) = decode_inode_page(canonical) else {
                return false;
            };
            for (_, id) in children {
                out.push((id, 0));
            }
            true
        }
        ObjectRole::ExtentLeaf => {
            let Ok(mapping::ExtentNode::Leaf { extents, .. }) = mapping::decode_node(canonical)
            else {
                return false;
            };
            for extent in extents {
                out.push((
                    extent.payload_object_id(),
                    u64::from(extent.logical_length()),
                ));
            }
            true
        }
        ObjectRole::ExtentBranch => {
            let Ok(mapping::ExtentNode::Branch { children, .. }) = mapping::decode_node(canonical)
            else {
                return false;
            };
            let mut prev_end = 0_u64;
            for child in children {
                let span = child.cumulative_logical_end.saturating_sub(prev_end);
                prev_end = child.cumulative_logical_end;
                out.push((child.child_object_id, span));
            }
            true
        }
        ObjectRole::DirectoryBranch => {
            let Ok(DirectoryPage::Branch { children, .. }) = decode_directory_page(canonical)
            else {
                return false;
            };
            for (_, id) in children {
                out.push((id, 0));
            }
            true
        }
        _ => true,
    }
}

/// Resolves a dropped `FileState`'s `logical_len` so a 4 MiB chunked file is
/// weighed at 4 MiB rather than the ~100-byte `FileState` object itself.
#[allow(clippy::too_many_arguments)]
fn file_state_logical_len(
    location: ObjectLocation,
    source: &dyn Source,
    capacities: &StorageCapacities,
    packs: &mut PackCache,
    pool: &mut crate::encoding::pool::PoolReader,
    groups: &mut GroupCache,
    decode: &mut DecompressionWorkspace,
) -> crate::error::StorageResult<Option<u64>> {
    let mut counters = crate::encoding::delta::read::ChainCounters::default();
    let mut resolver = Resolver::new(
        source,
        i64::MAX,
        capacities,
        BodyCaches { packs, pool },
        groups,
        decode,
        &mut counters,
    );
    let object = match resolver.resolve_at(location) {
        Ok(obj) => obj,
        Err(error) if crate::read::call_failure(&error) => return Err(error),
        Err(_) => return Ok(None),
    };
    let Ok(state) = mapping::decode_file_state(object.as_bytes()) else {
        return Ok(None);
    };
    Ok(Some(state.logical_len))
}
