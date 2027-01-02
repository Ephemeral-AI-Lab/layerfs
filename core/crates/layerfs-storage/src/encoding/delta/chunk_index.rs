//! Bounded, in-memory, independent-chunk content-similarity index (#310).
//!
//! Unlike [`super::candidates::Candidates`] (persisted in `content_signatures`
//! and fixed at 8,192 slots by a schema CHECK for `WholeFile`), this index lives
//! strictly in process memory, holds independent (`depth == 0`) `Chunk` records
//! only, and enforces shallow bases (`MAX_SIMILARITY_DEPTH == 2`).
//!
//! No Store format or schema change is needed: readers already decode a PREFIX
//! delta against any same-role base within the depth cap.
//!
//! Default is [`ChunkSimilarityMode::Off`] (not allocated, 0 bytes). Opt-in
//! modes are selected explicitly in memory via
//! [`crate::StoragePolicy::with_chunk_similarity_mode`],
//! [`crate::Storage::with_chunk_similarity_mode`], or
//! `Store::set_chunk_similarity_mode`:
//! - `off` (default): not allocated (0 bytes).
//! - `gear` (`on` / `cdc`): 65,536-slot ring with fast GEAR-derived signature.
//! - `gear-half` (`cdc-half` / `half`): `gear` plus the #758 half-FULL drift cap.
//! - `product`: 65,536-slot ring with product 16-byte rolling signature.

use super::candidates;
use layerfs_content::file::cdc;
use layerfs_content::ObjectId;

/// Ring slot count matching the #310 qv2 knee (15.2% pack reduction).
pub const CHUNK_SLOTS: usize = 65_536;
/// Hash reference table size (4x slots, power of two).
const CHUNK_REFS: usize = 262_144;
/// Open-addressed reverse lookup table (`ObjectId -> slot`, load <= 0.5).
const ID_TABLE_SLOTS: usize = 131_072;
const NO_SLOT: u32 = u32::MAX;
const EMPTY_HASH: u32 = u32::MAX;
/// Maximum delta depth allowed for similarity-proposed chunk bases (#310 Plan step 2).
pub const MAX_SIMILARITY_DEPTH: u8 = 2;
/// Fixed live-byte bound of one allocated [`ChunkIndex`] instance.
pub const CHUNK_INDEX_BYTES: usize = CHUNK_SLOTS * std::mem::size_of::<ChunkEntry>()
    + (CHUNK_SLOTS / 64) * std::mem::size_of::<u64>()
    + CHUNK_REFS * std::mem::size_of::<u32>()
    + ID_TABLE_SLOTS * std::mem::size_of::<u32>();

/// Active chunk similarity mode.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ChunkSimilarityMode {
    /// Disabled (default; 0 bytes allocated).
    #[default]
    Off,
    /// Single-pass GEAR rolling-hash signature derived from LayerFS CDC profile.
    Gear,
    /// `Gear` plus the #758 half-FULL drift cap (`rebased_delta_kept`).
    GearHalf,
    /// Existing product 16-byte rolling signature (`candidates::signature`).
    Product,
}

impl ChunkSimilarityMode {
    /// Parses `off`, `on`/`cdc`/`gear`, `gear-half`/`cdc-half`/`half`, or `product`.
    pub fn parse(spec: &str) -> Option<Self> {
        let s = spec.trim();
        if s.is_empty() || s.eq_ignore_ascii_case("off") {
            return Some(Self::Off);
        }
        if s.eq_ignore_ascii_case("on")
            || s.eq_ignore_ascii_case("cdc")
            || s.eq_ignore_ascii_case("gear")
        {
            return Some(Self::Gear);
        }
        if s.eq_ignore_ascii_case("gear-half")
            || s.eq_ignore_ascii_case("cdc-half")
            || s.eq_ignore_ascii_case("half")
        {
            return Some(Self::GearHalf);
        }
        if s.eq_ignore_ascii_case("product") {
            return Some(Self::Product);
        }
        None
    }

    /// True when accepted similarity deltas must satisfy the #758 half-FULL rule.
    #[inline]
    pub const fn enforces_rebased_half_rule(self) -> bool {
        matches!(self, Self::GearHalf)
    }

    /// Computes a sorted 8-hash 32-bit signature for `raw` under this mode.
    #[inline]
    pub fn signature(self, raw: &[u8]) -> [u32; 8] {
        match self {
            Self::Off => [EMPTY_HASH; 8],
            Self::Gear | Self::GearHalf => gear_signature(raw),
            Self::Product => product_signature_sorted(raw),
        }
    }
}

/// One ring slot: content identity + sorted 8-entry folded signature (64 B).
#[derive(Clone, Copy)]
pub struct ChunkEntry {
    id: ObjectId,
    signature: [u32; 8],
}

/// Counters for diagnostics and benchmarks.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ChunkIndexCounters {
    /// Chunks probed in the similarity index.
    pub lookups: u64,
    /// Lookups that returned a candidate sharing >= 2 hashes.
    pub hits: u64,
    /// Independent chunks inserted into the ring.
    pub inserts: u64,
    /// Candidates skipped due to duplicate slot across query hashes.
    pub dup_slots_skipped: u64,
    /// Similarity-proposed trials run.
    pub trials: u64,
    /// Similarity-proposed PREFIX records accepted (strictly smaller than FULL).
    pub wins: u64,
    /// Bytes saved by similarity-proposed PREFIX records (`full - prefix`).
    pub saved_bytes: u64,
    /// Candidates rejected because stored depth exceeded [`MAX_SIMILARITY_DEPTH`].
    pub depth_rejected: u64,
}

/// Fast single-pass 1-byte rolling GEAR chunk signature (sorted ascending, distinct).
///
/// Reuses the frozen CDC GEAR table (`cdc::gear_word`) with a fast 32-bit
/// finalizer so chunks never pay a second 257-multiply rolling hash pass over
/// every byte. Warms up for 64 bytes so `PROFILE_SEED` is shifted out of the
/// 64-bit state (shift-invariant past the first 64 bytes).
///
/// Note: in-memory only; never written to `content_signatures`.
pub fn gear_signature(raw: &[u8]) -> [u32; 8] {
    let mut sig = [EMPTY_HASH; 8];
    let mut hash = cdc::PROFILE_SEED;
    let mut bound = EMPTY_HASH;
    // Content-defined anchor filter (`hash & 0x1f == 0`): shift-invariant past
    // the 64-byte warmup, skips ~97% of finalizer mixes while still yielding
    // ~625 candidate anchors per 20 KiB chunk (78x the 8 kept hashes).
    for (idx, &byte) in raw.iter().enumerate() {
        hash = hash.wrapping_shl(1).wrapping_add(cdc::gear_word(byte));
        if idx >= 63 && (hash & 0x1f) == 0 {
            let mixed = ((hash ^ (hash >> 32)).wrapping_mul(0x9e37_79b1_85eb_ca87) >> 32) as u32;
            if mixed < bound {
                keep_sorted_u32(&mut sig, mixed);
                bound = sig[7];
            }
        }
    }
    // Tiny-chunk fallback: if fewer than 2 anchors passed the mask, run unmasked.
    if sig[1] == EMPTY_HASH {
        hash = cdc::PROFILE_SEED;
        for (idx, &byte) in raw.iter().enumerate() {
            hash = hash.wrapping_shl(1).wrapping_add(cdc::gear_word(byte));
            if idx >= 15 {
                let mixed =
                    ((hash ^ (hash >> 32)).wrapping_mul(0x9e37_79b1_85eb_ca87) >> 32) as u32;
                if mixed < bound {
                    keep_sorted_u32(&mut sig, mixed);
                    bound = sig[7];
                }
            }
        }
    }
    sig
}

/// Existing product signature folded to distinct ascending `u32` values.
/// Colliding folded hashes are deduplicated to `EMPTY_HASH` (sorted last) so
/// they cannot double-count in `sorted_overlap`.
pub fn product_signature_sorted(raw: &[u8]) -> [u32; 8] {
    let full = candidates::signature(raw);
    let mut sig = [EMPTY_HASH; 8];
    for value in full {
        keep_sorted_u32(&mut sig, value as u32);
    }
    sig
}

/// Inserts `value` into sorted ascending `sig` if strictly smaller than `sig[7]`
/// and not already present.
#[inline]
fn keep_sorted_u32(sig: &mut [u32; 8], value: u32) {
    if value == EMPTY_HASH || value >= sig[7] {
        return;
    }
    let mut i = 0;
    while i < 8 {
        let cur = sig[i];
        if cur == value {
            return;
        }
        if value < cur {
            sig.copy_within(i..7, i + 1);
            sig[i] = value;
            return;
        }
        i += 1;
    }
}

/// Sorted two-pointer overlap count of two ascending 8-entry signatures,
/// ignoring `EMPTY_HASH`. Stops early once remaining elements cannot beat `min_needed`.
#[inline]
fn sorted_overlap(a: &[u32; 8], b: &[u32; 8], min_needed: usize) -> usize {
    let mut i = 0usize;
    let mut j = 0usize;
    let mut matches = 0usize;
    while i < 8 && j < 8 {
        let av = a[i];
        let bv = b[j];
        if av == EMPTY_HASH || bv == EMPTY_HASH {
            break;
        }
        match av.cmp(&bv) {
            std::cmp::Ordering::Equal => {
                matches += 1;
                i += 1;
                j += 1;
            }
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
        }
        let rem = (8 - i).min(8 - j);
        if matches + rem < min_needed {
            return matches;
        }
    }
    matches
}

#[inline]
fn id_bucket(id: &ObjectId) -> usize {
    let b = id.as_bytes();
    let w = u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    (w as usize) & (ID_TABLE_SLOTS - 1)
}

/// Bounded 65,536-slot in-memory ring index for independent chunks.
pub struct ChunkIndex {
    mode: ChunkSimilarityMode,
    slots: Box<[ChunkEntry]>,
    occupied: Box<[u64]>,
    references: Box<[u32]>,
    id_table: Box<[u32]>,
    next: usize,
    has_entry: bool,
    /// Counters for diagnostics/benchmarks.
    pub counters: ChunkIndexCounters,
}

impl ChunkIndex {
    /// Allocates an empty fixed-size index tagged with `mode`.
    pub fn new() -> Self {
        Self::with_mode(ChunkSimilarityMode::Gear)
    }

    /// Allocates an empty fixed-size index tagged with `mode`.
    pub fn with_mode(mode: ChunkSimilarityMode) -> Self {
        let empty = ChunkEntry {
            id: ObjectId::for_bytes(b""),
            signature: [EMPTY_HASH; 8],
        };
        Self {
            mode,
            slots: vec![empty; CHUNK_SLOTS].into_boxed_slice(),
            occupied: vec![0_u64; CHUNK_SLOTS / 64].into_boxed_slice(),
            references: vec![NO_SLOT; CHUNK_REFS].into_boxed_slice(),
            id_table: vec![NO_SLOT; ID_TABLE_SLOTS].into_boxed_slice(),
            next: 0,
            has_entry: false,
            counters: ChunkIndexCounters::default(),
        }
    }

    /// Signature mode whose hashes populate this ring.
    pub const fn mode(&self) -> ChunkSimilarityMode {
        self.mode
    }

    /// True when no entry has been inserted since creation or reset.
    pub const fn is_empty(&self) -> bool {
        !self.has_entry
    }

    /// Clears all entries and switches signature mode to avoid cross-mode aliasing.
    pub fn reset(&mut self, mode: ChunkSimilarityMode) {
        self.mode = mode;
        self.occupied.fill(0);
        self.references.fill(NO_SLOT);
        self.id_table.fill(NO_SLOT);
        self.next = 0;
        self.has_entry = false;
        self.counters = ChunkIndexCounters::default();
    }

    /// Fixed live heap bytes of this index (excludes tiny struct fields).
    pub const fn live_bytes(&self) -> usize {
        CHUNK_INDEX_BYTES
    }

    #[inline]
    fn is_occupied(&self, slot: usize) -> bool {
        (self.occupied[slot >> 6] & (1_u64 << (slot & 63))) != 0
    }

    #[inline]
    fn set_occupied(&mut self, slot: usize) {
        self.occupied[slot >> 6] |= 1_u64 << (slot & 63);
    }

    /// O(1) membership test (replaces O(SLOTS) linear scan).
    #[inline]
    pub fn contains(&self, id: &ObjectId) -> bool {
        let mut bucket = id_bucket(id);
        loop {
            let slot = self.id_table[bucket];
            if slot == NO_SLOT {
                return false;
            }
            if self.slots[slot as usize].id == *id {
                return true;
            }
            bucket = (bucket + 1) & (ID_TABLE_SLOTS - 1);
        }
    }

    /// Removes `slot`'s old id from `id_table` using backward-shift deletion.
    fn id_remove(&mut self, id: &ObjectId, target_slot: u32) {
        let mut bucket = id_bucket(id);
        loop {
            let s = self.id_table[bucket];
            if s == NO_SLOT {
                return;
            }
            if s == target_slot {
                break;
            }
            bucket = (bucket + 1) & (ID_TABLE_SLOTS - 1);
        }
        // Backward-shift deletion preserves linear probing invariants with zero tombstones.
        let mut hole = bucket;
        let mut probe = (hole + 1) & (ID_TABLE_SLOTS - 1);
        loop {
            let s = self.id_table[probe];
            if s == NO_SLOT {
                self.id_table[hole] = NO_SLOT;
                return;
            }
            let natural = id_bucket(&self.slots[s as usize].id);
            let dist_probe = probe.wrapping_sub(natural) & (ID_TABLE_SLOTS - 1);
            let dist_hole = probe.wrapping_sub(hole) & (ID_TABLE_SLOTS - 1);
            if dist_probe >= dist_hole {
                self.id_table[hole] = s;
                hole = probe;
            }
            probe = (probe + 1) & (ID_TABLE_SLOTS - 1);
        }
    }

    fn id_insert(&mut self, id: &ObjectId, slot: u32) {
        let mut bucket = id_bucket(id);
        while self.id_table[bucket] != NO_SLOT {
            if self.slots[self.id_table[bucket] as usize].id == *id {
                self.id_table[bucket] = slot;
                return;
            }
            bucket = (bucket + 1) & (ID_TABLE_SLOTS - 1);
        }
        self.id_table[bucket] = slot;
    }

    /// Inserts an independent (`depth == 0`) chunk with its sorted 8-hash signature.
    /// Skips ids already present so repeated chunks never displace distinct slots.
    pub fn insert(&mut self, id: ObjectId, signature: [u32; 8]) {
        if signature[0] == EMPTY_HASH || self.contains(&id) {
            return;
        }
        self.counters.inserts += 1;
        let slot = self.next;
        if self.is_occupied(slot) {
            let old = self.slots[slot];
            self.id_remove(&old.id, slot as u32);
            for hash in old.signature {
                if hash == EMPTY_HASH {
                    break;
                }
                let r = &mut self.references[hash as usize & (CHUNK_REFS - 1)];
                if *r == slot as u32 {
                    *r = NO_SLOT;
                }
            }
        }
        self.set_occupied(slot);
        self.has_entry = true;
        self.slots[slot] = ChunkEntry { id, signature };
        self.id_insert(&id, slot as u32);
        for hash in signature {
            if hash == EMPTY_HASH {
                break;
            }
            self.references[hash as usize & (CHUNK_REFS - 1)] = slot as u32;
        }
        self.next = (slot + 1) & (CHUNK_SLOTS - 1);
    }

    /// Finds the best candidate sharing >= 2 hashes (highest overlap, then newest).
    ///
    /// Deduplicates probed slots on the stack and computes overlap with a linear
    /// sorted merge + early exit (no nested 8x8 scan, no heap allocation).
    pub fn find(&mut self, target_id: ObjectId, query: &[u32; 8]) -> Option<ObjectId> {
        self.counters.lookups += 1;
        let mut best_overlap = 1usize; // require >= 2
        let mut best_age = usize::MAX;
        let mut best_id: Option<ObjectId> = None;
        let mut seen = [NO_SLOT; 8];
        let mut seen_len = 0usize;
        let newest = self.next.wrapping_sub(1);

        for &hash in query {
            if hash == EMPTY_HASH {
                break;
            }
            let slot_u32 = self.references[hash as usize & (CHUNK_REFS - 1)];
            if slot_u32 == NO_SLOT {
                continue;
            }
            // Skip duplicate candidate slots reached through multiple query hashes.
            let mut dup = false;
            for &prev in &seen[..seen_len] {
                if prev == slot_u32 {
                    dup = true;
                    break;
                }
            }
            if dup {
                self.counters.dup_slots_skipped += 1;
                continue;
            }
            seen[seen_len] = slot_u32;
            seen_len += 1;

            let slot = slot_u32 as usize;
            if !self.is_occupied(slot) {
                continue;
            }
            let entry = &self.slots[slot];
            if entry.id == target_id {
                continue;
            }
            let age = newest.wrapping_sub(slot) & (CHUNK_SLOTS - 1);
            let min_needed = if best_id.is_none() || age < best_age {
                best_overlap.max(1) + usize::from(best_id.is_none())
            } else {
                best_overlap + 1
            };
            let overlap = sorted_overlap(query, &entry.signature, min_needed);
            if overlap >= 2
                && (overlap > best_overlap || (overlap == best_overlap && age < best_age))
            {
                best_overlap = overlap;
                best_age = age;
                best_id = Some(entry.id);
            }
        }
        if best_id.is_some() {
            self.counters.hits += 1;
        }
        best_id
    }
}

impl Default for ChunkIndex {
    fn default() -> Self {
        Self::new()
    }
}
