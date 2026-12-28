//! Persisted, bounded, content-keyed index of admitted FULL winners.
//!
//! The index proposes a delta base by **what an object contains**, not by the
//! name it was stored under, so it reaches a predecessor the caller never
//! declared. That is what makes it a second candidate *source* rather than a
//! fallback: the selector consults it only when the caller's declared list
//! acquired nothing (`encoding/delta/select.rs`), and a failed acquisition of a
//! candidate that *was* acquired stays a hard error.
//!
//! Two properties are declared here, and both are measured in the W2 evidence
//! (`docs/roadmap/0.1/0.1.7/evidence/stage-6-history-188d-20260920T000000Z/`,
//! archived at commit `792715f00a`; removed from `main` by #398):
//!
//! * **Bound.** A fixed power-of-two slot array, a fixed power-of-two reference
//!   table and an eight-entry signature per object. It never grows with the
//!   number of objects admitted, and [`INDEX_BYTES`] is the whole of it.
//! * **Lifetime.** The index belongs to the `Store`, not to one save, and its
//!   rows live in `content_signatures`. A save appends the entries it admitted
//!   inside the transaction that publishes them; `Store::open` reads the table
//!   back. An entry naming an object the Store does not hold is harmless - the
//!   selector probes every proposed candidate against `objects` and refuses an
//!   absent one.
//!
//! **The ring is a bound, never a growth curve, and it is not the binding one.**
//! An object enters only when no candidate was found for it, so the population
//! of the index is self-limiting: the retained-history lane fills it to 7,614 of
//! 8,192 slots and never further, at which point the ring size stops mattering
//! altogether. The measured coverage curve is flat above 8,192 slots.

use crate::location::SignatureRow;
use crate::location::Source;

use layerfs_content::ObjectId;

use crate::error::{StorageError, StorageResult};

/// Live bytes the index may hold.
///
/// **W2 (#188d).** Declared, not derived: 8,192 slots of 68 bytes (a 32-byte
/// identity, a 32-byte folded signature and the `Option` discriminant) plus
/// 65,536 reference entries of 2 bytes is 688,128 B, and the const assertion
/// below proves the whole structure - including the handle itself - fits here.
///
/// **The slot count is the measured knee, not a guess.** The retained-history
/// lane's 44,148 whole-file objects fill the ring to **7,614** entries and stop:
/// coverage is 36,544 objects at 8,192 slots, at 16,384, at 32,768 and unbounded
/// alike, because an object only enters when it found no candidate. The previous
/// value of 32,768 slots held 24,576 slots nothing could ever use.
///
/// **The signature is folded to 32 bits per hash, measured at zero cost.**
/// Coverage is byte-identical to the 64-bit form on all 44,148 objects (36,544
/// either way), and it halves both this bound and the persisted row. A hash
/// collision is a false *proposal*, never a wrong answer: the selector reads the
/// proposed base and keeps whichever representation is smaller, so a bad
/// candidate loses the comparison and stores FULL by policy.
pub const INDEX_BYTES: usize = 704 * 1024;
/// Slot count: the measured coverage knee (see [`INDEX_BYTES`]).
///
/// Bounded by `NO_ENTRY` (`u16`), which is what makes 32,768 the largest
/// expressible power of two; the measured knee is two doublings below it.
const SLOTS: usize = 8_192;
/// Reference-table entries.
///
/// Two per slot would be 16,384; the measured recall curve is still climbing
/// there (29,706 covered objects against 36,544) and has flattened by 65,536
/// (+492 for the last doubling, +184 for the next). 65,536 is the knee, and it
/// is the value this index already carried.
const REFERENCES: usize = 65_536;
const NO_ENTRY: u16 = u16::MAX;
const WINDOW: usize = 16;
const EMPTY: u64 = u64::MAX;
/// Unused-signature marker of the persisted width.
const EMPTY32: u32 = u32::MAX;
/// Persisted width of one signature: eight folded hashes.
const SIGNATURE_BYTES: usize = 32;
/// PREFIX winners one Save may admit (#88).
///
/// Owner: the Save, through the ring it borrows. Bound: this many pairs of
/// identities, about 64 KiB of live map beside [`INDEX_BYTES`]. Lifetime: one
/// Save; cleared at the next Save's start and with the ring. A cross-Save lineage
/// advances one admission per file per Commit, so the bound is far above it.
pub const ADMITTED_PER_SAVE: usize = 1_024;

#[derive(Clone, Copy)]
struct Entry {
    id: ObjectId,
    signature: [u32; 8],
}

/// Fixed-size, content-keyed, persisted candidate index for one Store.
#[derive(Clone)]
pub struct Candidates {
    slots: Box<[Option<Entry>]>,
    references: Box<[u16]>,
    /// Slot the next insertion overwrites.
    next: usize,
    /// Insertions accepted so far. The slot of insertion `v` is `(v - 1) % SLOTS`,
    /// which is what lets the persisted rows carry their own order in one
    /// integer and the ring position be recomputed instead of stored.
    stamp: u64,
    /// Highest `stamp` already written to `content_signatures`.
    flushed: u64,
    /// True when the slots do not reflect the persisted table.
    needs_load: bool,
    /// Highest `stamp` admitted before the current Save began, once known: the
    /// entries a Save may treat as published by an earlier one (#88).
    save_floor: Option<u64>,
    /// PREFIX winners this Save admitted, each with the earlier-Save proposal it
    /// was stored against and whether that proposal was itself admitted before
    /// this Save, so a later winner stored against it re-answers admission
    /// without a slot scan: at most [`ADMITTED_PER_SAVE`] entries, cleared at
    /// each Save's start.
    admitted: std::collections::BTreeMap<ObjectId, (ObjectId, bool)>,
}

/// Reported as its occupancy, never as its slots.
///
/// The ring is 8,192 entries and a derived `Debug` would print every one of them,
/// which is a diagnostic that hides what it is asked to show.
impl std::fmt::Debug for Candidates {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Candidates")
            .field("entries", &self.entries())
            .field("slots", &SLOTS)
            .field("stamp", &self.stamp)
            .field("flushed", &self.flushed)
            .field("needs_load", &self.needs_load)
            .field("save_floor", &self.save_floor)
            .finish()
    }
}

const _: () = {
    assert!(SLOTS.is_power_of_two());
    assert!(REFERENCES.is_power_of_two() && SLOTS < NO_ENTRY as usize);
    assert!(
        SLOTS * std::mem::size_of::<Option<Entry>>()
            + REFERENCES * std::mem::size_of::<u16>()
            + std::mem::size_of::<Option<Candidates>>()
            <= INDEX_BYTES
    );
};

/// Runs of windows [`signature`] hashes side by side. The next hash of a run
/// waits for its last one only, so three runs keep the processor's multiplier
/// busy where one leaves it idle. Two are as good; four are slower.
const RUNS: usize = 3;

/// What a byte that leaves the window still weighs in the next rolling hash:
/// the byte times 257 to the power of [`WINDOW`].
const LEAVING: [u64; 256] = {
    let weight = 257_u64.wrapping_pow(WINDOW as u32);
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < table.len() {
        table[byte] = (byte as u64).wrapping_mul(weight);
        byte += 1;
    }
    table
};

/// The mix of a rolling hash up to its last step, [`settle`].
fn stir(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb)
}

/// The last step of the mix. It leaves the upper 31 bits as they are.
fn settle(value: u64) -> u64 {
    value ^ (value >> 31)
}

/// The rolling hash of one whole window.
fn rolling(window: &[u8]) -> u64 {
    window.iter().fold(0_u64, |hash, byte| {
        hash.wrapping_mul(257).wrapping_add(u64::from(*byte))
    })
}

/// Keeps `hash` in `result` while it is one of the eight smallest distinct.
fn keep(result: &mut [u64; 8], hash: u64) {
    if hash < result[7] && !result.contains(&hash) {
        let index = result.partition_point(|value| *value < hash);
        result.copy_within(index..7, index + 1);
        result[index] = hash;
    }
}

/// Eight smallest distinct mixed rolling hashes of `raw`, without allocation.
///
/// `EMPTY` marks an unused signature slot; that one hash value is deliberately
/// omitted, which is a bounded candidate loss, never a correctness risk: the
/// index only proposes candidates and the selected bytes decide the outcome.
///
/// The eight smallest are the same in whatever order the windows are hashed,
/// so [`RUNS`] equal runs of windows advance together, and a hash is finished
/// only when its upper bits leave it a chance. Signatures are persisted: this
/// may become faster, never different.
pub fn signature(raw: &[u8]) -> [u64; 8] {
    let mut result = [EMPTY; 8];
    let windows = (raw.len() + 1).saturating_sub(WINDOW);
    let run = windows / RUNS;
    if run > 0 {
        let starts: [usize; RUNS] = std::array::from_fn(|lane| lane * run);
        let mut hashes = starts.map(|start| rolling(&raw[start..][..WINDOW]));
        for hash in hashes {
            keep(&mut result, settle(stir(hash)));
        }
        let leaving = starts.map(|start| &raw[start..][..run - 1]);
        let entering = starts.map(|start| &raw[start + WINDOW..][..run - 1]);
        // The largest unsettled hash whose settled form can still be kept.
        let mut bound = result[7] | (u64::MAX >> 31);
        for at in 0..run - 1 {
            for lane in 0..RUNS {
                hashes[lane] = hashes[lane]
                    .wrapping_mul(257)
                    .wrapping_sub(LEAVING[usize::from(leaving[lane][at])])
                    .wrapping_add(u64::from(entering[lane][at]));
                let hash = stir(hashes[lane]);
                if hash <= bound {
                    keep(&mut result, settle(hash));
                    bound = result[7] | (u64::MAX >> 31);
                }
            }
        }
    }
    for start in run * RUNS..windows {
        keep(&mut result, settle(stir(rolling(&raw[start..][..WINDOW]))));
    }
    result
}

/// The persisted width of one signature: the low 32 bits of each hash.
///
/// The low half and not the high one: the eight retained hashes are the eight
/// *smallest* of a file's rolling hashes, so their high bits are mostly zero and
/// only the low half carries the entropy. `EMPTY` folds onto `EMPTY32`, so an
/// unused entry stays unused.
fn fold(signature: &[u64; 8]) -> [u32; 8] {
    let mut folded = [EMPTY32; 8];
    for (position, hash) in signature.iter().enumerate() {
        folded[position] = *hash as u32;
    }
    folded
}

/// The slot insertion number `stamp` occupies. One-based, so `stamp` 0 means
/// "no insertion yet" and every persisted row carries a positive stamp.
fn slot_of(stamp: u64) -> usize {
    ((stamp - 1) % SLOTS as u64) as usize
}

fn encode(signature: &[u32; 8]) -> [u8; SIGNATURE_BYTES] {
    let mut raw = [0_u8; SIGNATURE_BYTES];
    for (position, hash) in signature.iter().enumerate() {
        raw[position * 4..position * 4 + 4].copy_from_slice(&hash.to_le_bytes());
    }
    raw
}

fn decode(raw: &[u8]) -> StorageResult<[u32; 8]> {
    if raw.len() != SIGNATURE_BYTES {
        return Err(StorageError::Integrity("content index signature width"));
    }
    let mut signature = [EMPTY32; 8];
    for (position, hash) in signature.iter_mut().enumerate() {
        let mut word = [0_u8; 4];
        word.copy_from_slice(&raw[position * 4..position * 4 + 4]);
        *hash = u32::from_le_bytes(word);
    }
    Ok(signature)
}

impl Candidates {
    /// Empty fixed-size index, not yet synchronized with the persisted table.
    pub fn new() -> StorageResult<Self> {
        let mut slots: Vec<Option<Entry>> = Vec::new();
        slots
            .try_reserve_exact(SLOTS)
            .map_err(|_| StorageError::Integrity("candidate index allocation"))?;
        slots.resize(SLOTS, None);
        let mut references: Vec<u16> = Vec::new();
        references
            .try_reserve_exact(REFERENCES)
            .map_err(|_| StorageError::Integrity("candidate index allocation"))?;
        references.resize(REFERENCES, NO_ENTRY);
        Ok(Self {
            slots: slots.into_boxed_slice(),
            references: references.into_boxed_slice(),
            next: 0,
            stamp: 0,
            flushed: 0,
            needs_load: true,
            save_floor: None,
            admitted: std::collections::BTreeMap::new(),
        })
    }

    /// Empty index filled from the persisted table.
    ///
    /// The read is bounded by the table, which is bounded by [`SLOTS`]: at most
    /// 8,192 rows, and a table that holds more is refused rather than truncated.
    pub fn load(connection: &dyn Source) -> StorageResult<Self> {
        let mut index = Self::new()?;
        index.read(connection)?;
        Ok(index)
    }

    /// Bytes the fixed index holds.
    pub fn live_bytes(&self) -> usize {
        SLOTS * std::mem::size_of::<Option<Entry>>() + REFERENCES * std::mem::size_of::<u16>()
    }

    /// Occupied slots.
    pub fn entries(&self) -> usize {
        self.slots.iter().filter(|slot| slot.is_some()).count()
    }

    /// True when the slots must be read back before the next save may use them.
    pub fn needs_load(&self) -> bool {
        self.needs_load
    }

    /// Drops every entry and re-reads the persisted table on the next use.
    ///
    /// Called when a save fails: the table is authoritative and the slots are
    /// disposable derivation, so invalidation is a reset, never a repair. An
    /// entry this save admitted for an object it never published is dropped here
    /// rather than carried into the next save's flush.
    pub fn invalidate(&mut self) {
        self.clear();
        self.needs_load = true;
    }

    /// Reads the persisted table unless the slots already reflect it.
    ///
    /// Called at the ring's first use in a Save, not when the Save begins
    /// (#352 record 034, S1-b): a Save whose whole-file objects all find their
    /// declared base, or that stores none, never reads the table. The ring
    /// such a Save would have loaded proposes no object this Save holds, so
    /// skipping it changes no selection.
    pub fn ensure_loaded(&mut self, connection: &dyn Source) -> StorageResult<()> {
        if self.needs_load {
            self.reload(connection)?;
        }
        Ok(())
    }

    /// Re-reads the persisted table into this index.
    pub fn reload(&mut self, connection: &dyn Source) -> StorageResult<()> {
        self.clear();
        self.read(connection)
    }

    fn clear(&mut self) {
        self.admitted.clear();
        self.slots.fill(None);
        self.references.fill(NO_ENTRY);
        self.next = 0;
        self.stamp = 0;
        self.flushed = 0;
    }

    /// Reads the persisted rows into the ring, oldest first.
    ///
    /// The reference table is rebuilt **in stamp order** rather than in slot
    /// order, so a reference slot two entries collide on keeps the same winner a
    /// live insertion sequence would have left there.
    fn read(&mut self, connection: &dyn Source) -> StorageResult<()> {
        let rows = connection.signatures()?;
        if rows.len() > SLOTS {
            return Err(StorageError::Integrity("content index over slot bound"));
        }
        for row in rows {
            let stamp = row.stamp;
            // Stamps are one-based and the query is ordered, so a row that does
            // not advance the running maximum is a table this index did not write.
            if stamp <= self.stamp {
                return Err(StorageError::Integrity("content index stamp order"));
            }
            let id = row.object_id;
            let signature = decode(&row.signature)?;
            self.slots[slot_of(stamp)] = Some(Entry { id, signature });
            for hash in signature.iter().copied().filter(|hash| *hash != EMPTY32) {
                self.references[hash as usize & (REFERENCES - 1)] = slot_of(stamp) as u16;
            }
            self.stamp = stamp;
        }
        self.next = (self.stamp % SLOTS as u64) as usize;
        self.flushed = self.stamp;
        self.needs_load = false;
        // A Save that loads the ring loads it before admitting anything, so
        // every entry read here was admitted by an earlier Save.
        self.save_floor.get_or_insert(self.stamp);
        Ok(())
    }

    /// Marks the start of a Save: every entry the ring holds now was admitted by
    /// an earlier one. An unloaded ring takes its floor when it is read.
    pub fn begin_save(&mut self) {
        self.save_floor = (!self.needs_load).then_some(self.stamp);
        self.admitted.clear();
    }

    /// The base this index proposes for `signature`, excluding `target_id`.
    ///
    /// [`Self::find`]'s winner, except that a PREFIX winner this Save admitted
    /// is answered by the earlier-Save proposal it was stored against: a Save
    /// never proposes an object it may still hold unpublished, so admission adds
    /// no early seal to the Save that admits (#88).
    pub fn propose(&self, target_id: ObjectId, signature: &[u64; 8]) -> Option<ObjectId> {
        self.propose_with_admission(target_id, signature)
            .map(|(id, _)| id)
    }

    /// Like [`Self::propose`], and also reports whether the proposed entry was
    /// admitted before the current Save began without rescanning all slots.
    pub fn propose_with_admission(
        &self,
        target_id: ObjectId,
        signature: &[u64; 8],
    ) -> Option<(ObjectId, bool)> {
        let (found, age) = self.find_with_age(target_id, signature)?;
        if let Some(&(proposal, earlier)) = self.admitted.get(&found) {
            // The entry is one a winner of this Save stored against `proposal` and
            // admitted, so `admit` already ran `admitted_before_save(proposal)`
            // for it and recorded the answer. Re-propose it with that recorded
            // answer rather than rescanning slots: the proposal was published by
            // an earlier Save exactly when it was recorded so, and a proposal this
            // Save has not yet admitted is never in this map, so the recorded
            // value is the scan's own.
            return Some((proposal, earlier));
        }
        let earlier = self.save_floor.is_some_and(|floor| {
            self.stamp > 0 && (age as u64) < self.stamp && self.stamp - age as u64 <= floor
        });
        Some((found, earlier))
    }

    /// Admits a PREFIX winner stored against `proposal`, recording whether that
    /// proposal was itself admitted before this Save (the test
    /// [`Self::admitted_before_save`] makes) so a later winner stored against it
    /// re-answers admission without a slot scan.
    ///
    /// Past [`ADMITTED_PER_SAVE`] admissions in one Save, further winners are not
    /// admitted: the next version then finds the older entry, as before #88.
    pub fn admit(&mut self, id: ObjectId, signature: [u64; 8], proposal: ObjectId) {
        if self.admitted.len() >= ADMITTED_PER_SAVE {
            return;
        }
        // Record the proposal's before-Save answer once, against its live slot,
        // so a later winner stored against it re-answers admission in O(1). The
        // proposal was just proposed by the ring, so it is still held in a slot.
        let earlier = self.admitted_before_save(proposal);
        self.admitted.insert(id, (proposal, earlier));
        self.insert(id, signature);
    }

    /// True when `id` holds a slot admitted before the current Save began.
    ///
    /// Such an entry names an object an earlier Save published, never one this
    /// Save still holds, so admitting what was stored against it can never make
    /// a later selection of this Save propose an unpublished object (#88).
    pub fn admitted_before_save(&self, id: ObjectId) -> bool {
        let Some(floor) = self.save_floor else {
            return false;
        };
        if self.stamp == 0 {
            return false;
        }
        let last = slot_of(self.stamp);
        self.slots.iter().enumerate().any(|(slot, entry)| {
            let back = ((last + SLOTS - slot) % SLOTS) as u64;
            entry.is_some_and(|entry| entry.id == id)
                && back < self.stamp
                && self.stamp - back <= floor
        })
    }

    /// The entries the ring still holds that were admitted before the
    /// current Save began, oldest first: objects earlier Saves published
    /// (#414), none once the ring was invalidated.
    pub fn earlier_entries(&self) -> Vec<ObjectId> {
        let Some(floor) = self.save_floor else {
            return Vec::new();
        };
        let first = self.stamp.saturating_sub(SLOTS as u64 - 1).max(1);
        (first..=floor)
            .filter_map(|stamp| self.slots[slot_of(stamp)].map(|entry| entry.id))
            .collect()
    }

    /// Records one admitted object.
    pub fn insert(&mut self, id: ObjectId, signature: [u64; 8]) {
        if signature[0] == EMPTY {
            return;
        }
        let folded = fold(&signature);
        let slot = self.next;
        if let Some(old) = self.slots[slot] {
            for hash in old
                .signature
                .iter()
                .copied()
                .filter(|hash| *hash != EMPTY32)
            {
                let reference = &mut self.references[hash as usize & (REFERENCES - 1)];
                if *reference == slot as u16 {
                    *reference = NO_ENTRY;
                }
            }
        }
        self.slots[slot] = Some(Entry {
            id,
            signature: folded,
        });
        for hash in folded.iter().copied().filter(|hash| *hash != EMPTY32) {
            self.references[hash as usize & (REFERENCES - 1)] = slot as u16;
        }
        self.next = (slot + 1) & (SLOTS - 1);
        self.stamp += 1;
    }

    /// Writes every entry admitted since the last flush, and nothing else.
    ///
    /// The rows are keyed by ring slot, so a table row **is** a slot and the ring
    /// bound is enforced by the primary key rather than by a delete pass: no
    /// eviction statement ever runs. The walk covers the insertion numbers
    /// `(flushed, stamp]`, at most [`SLOTS`] of them, so a save that admitted more
    /// objects than the ring can hold writes the ring it actually has.
    ///
    /// The caller owns the transaction: this is a write and it belongs in the
    /// transaction that publishes the objects the entries name.
    pub fn flush(&mut self, connection: &dyn Source) -> StorageResult<usize> {
        if self.stamp == self.flushed {
            return Ok(0);
        }
        let start = self
            .flushed
            .saturating_add(1)
            .max(self.stamp.saturating_sub(SLOTS as u64 - 1));
        let mut rows = Vec::new();
        for value in start..=self.stamp {
            let slot = slot_of(value);
            let entry =
                self.slots[slot].ok_or(StorageError::Integrity("content index flush slot"))?;
            rows.push(SignatureRow {
                slot,
                stamp: value,
                object_id: entry.id,
                signature: encode(&entry.signature),
            });
        }
        let written = connection.write_signatures(&rows)?;
        self.flushed = self.stamp;
        Ok(written)
    }

    /// Best cached candidate for `signature`, excluding `target_id`.
    ///
    /// The winner is the entry sharing at least two signature hashes with the
    /// highest overlap; ties break on the newer entry (#88), so of several
    /// versions of one content the latest admitted is proposed. The choice is
    /// deterministic for one insertion order, which the persisted stamps keep
    /// across a reload. Each reference slot already names the newest entry
    /// holding its hash, so an older version is reached only through a hash
    /// no newer version holds.
    pub fn find(&self, target_id: ObjectId, signature: &[u64; 8]) -> Option<ObjectId> {
        self.find_with_age(target_id, signature).map(|(id, _)| id)
    }

    fn find_with_age(
        &self,
        target_id: ObjectId,
        signature: &[u64; 8],
    ) -> Option<(ObjectId, usize)> {
        let query = fold(signature);
        // (overlap, age, identity): age 0 is the entry inserted last.
        let mut best: Option<(usize, usize, ObjectId)> = None;
        for hash in query.iter().copied().filter(|hash| *hash != EMPTY32) {
            let reference = self.references[hash as usize & (REFERENCES - 1)];
            if reference == NO_ENTRY {
                continue;
            }
            let Some(entry) = self.slots[reference as usize] else {
                continue;
            };
            if entry.id == target_id || !entry.signature.contains(&hash) {
                continue;
            }
            let overlap = query
                .iter()
                .filter(|hash| **hash != EMPTY32 && entry.signature.contains(hash))
                .count();
            let age = self.next.wrapping_sub(1).wrapping_sub(reference as usize) & (SLOTS - 1);
            if overlap >= 2
                && best.is_none_or(|(count, newest, _)| {
                    overlap > count || (overlap == count && age < newest)
                })
            {
                best = Some((overlap, age, entry.id));
            }
        }
        best.map(|(_, age, id)| (id, age))
    }
}
