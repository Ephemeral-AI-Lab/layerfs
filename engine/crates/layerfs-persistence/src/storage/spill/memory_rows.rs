//! In-memory records in sorted rows of at most 64 keys ([`WINDOW`]) of one
//! kind with their values packed into one byte buffer per row, so a window
//! or point read seeks straight to the key asked for instead of walking from
//! the first key, and 64 values share one allocation instead of one each.
//!
//! While resident every slot is a live value and a deletion removes the
//! slot; in the write-back buffer after a spill a deletion is a tombstone
//! slot (`tombstones` bit, zero bytes in `values`) until flushed to the file.

use super::merge_records::WINDOW;
use layerfs_content::EditRecordKey;

/// What `MemoryRows::get` finds for one key.
pub(crate) enum Buffered<'a> {
    Absent,
    Deleted,
    Live(&'a [u8]),
}

#[derive(Clone, Copy)]
enum Position {
    In {
        row: usize,
        slot: usize,
        found: bool,
    },
    New {
        row: usize,
    },
}

/// Up to [`WINDOW`] strictly ordered keys of one `kind`, their packed values
/// and one offset past each value (`offsets.len() == keys.len() + 1`,
/// `offsets[0] == 0`, last offset `values.len()`). A tombstone slot has equal
/// neighbouring offsets and its bit set in `tombstones`. Never empty.
struct MemoryRow {
    kind: u32,
    keys: Vec<[u8; 32]>,
    values: Vec<u8>,
    offsets: Vec<usize>,
    tombstones: u64,
}

/// Trims one vector when its capacity has grown more than twice past its
/// length (`+8` slots/bytes for allocator minimum capacities). Called after
/// every vector mutation so capacity never stays above `2*len + 8`; a shrink
/// runs only after the length fell more than ~half from the last allocation,
/// which keeps shrinking amortized O(1) and never reallocates steady-state
/// same-size replacements.
fn trim_vec<T>(v: &mut Vec<T>) {
    if v.capacity() > v.len().saturating_mul(2).saturating_add(8) {
        v.shrink_to_fit();
    }
}

impl MemoryRow {
    fn with_one(kind: u32, key: [u8; 32], value: &Option<Vec<u8>>) -> Self {
        let values = value.clone().unwrap_or_default();
        let len = values.len();
        Self {
            kind,
            keys: vec![key],
            values,
            offsets: vec![0, len],
            tombstones: if value.is_some() { 0 } else { 1 },
        }
    }

    fn last_key(&self) -> &[u8; 32] {
        &self.keys[self.keys.len() - 1]
    }

    fn value(&self, slot: usize) -> Option<&[u8]> {
        if self.tombstones & (1u64 << slot) != 0 {
            None
        } else {
            Some(&self.values[self.offsets[slot]..self.offsets[slot + 1]])
        }
    }

    /// Shrinks `values`, `keys` and `offsets` allocations back near their
    /// lengths after content was replaced, removed or split out.
    fn trim(&mut self) {
        trim_vec(&mut self.values);
        trim_vec(&mut self.keys);
        trim_vec(&mut self.offsets);
    }

    /// Replaces the value (or tombstone) of an existing slot.
    fn set(&mut self, slot: usize, value: &Option<Vec<u8>>) {
        let start = self.offsets[slot];
        let end = self.offsets[slot + 1];
        let bytes: &[u8] = value.as_deref().unwrap_or(&[]);
        self.values.splice(start..end, bytes.iter().copied());
        for offset in &mut self.offsets[slot + 1..] {
            *offset = *offset - end + start + bytes.len();
        }
        if value.is_some() {
            self.tombstones &= !(1u64 << slot);
        } else {
            self.tombstones |= 1u64 << slot;
        }
        self.trim();
    }

    /// Inserts a new slot at `slot`; caller keeps `keys.len()` below `WINDOW`.
    fn insert(&mut self, slot: usize, key: [u8; 32], value: &Option<Vec<u8>>) {
        debug_assert!(self.keys.len() < WINDOW);
        let pos = self.offsets[slot];
        let bytes: &[u8] = value.as_deref().unwrap_or(&[]);
        self.values.splice(pos..pos, bytes.iter().copied());
        for offset in &mut self.offsets[slot + 1..] {
            *offset += bytes.len();
        }
        self.offsets.insert(slot + 1, pos + bytes.len());
        self.keys.insert(slot, key);
        let low_mask = (1u64 << slot) - 1;
        let low = self.tombstones & low_mask;
        let high = self.tombstones & !low_mask;
        self.tombstones = low | (high << 1);
        if value.is_none() {
            self.tombstones |= 1u64 << slot;
        }
        self.trim();
    }

    fn remove(&mut self, slot: usize) {
        let start = self.offsets[slot];
        let len = self.offsets[slot + 1] - start;
        self.values.drain(start..start + len);
        self.offsets.remove(slot);
        for offset in &mut self.offsets[slot..] {
            *offset -= len;
        }
        self.keys.remove(slot);
        let low = self.tombstones & ((1u64 << slot) - 1);
        let high = if slot + 1 < 64 {
            (self.tombstones >> (slot + 1)) << slot
        } else {
            0
        };
        self.tombstones = low | high;
        self.trim();
    }
}

/// Rows sorted by `(kind, key)` with disjoint, ordered key ranges. Every row
/// has at least one and at most `WINDOW` keys of a single `kind`.
#[derive(Default)]
pub(crate) struct MemoryRows {
    rows: Vec<MemoryRow>,
}

impl MemoryRows {
    pub(crate) fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Bytes reserved by every vector allocation of the packed rows (`values`,
    /// `keys`, `offsets`) and of `rows` itself, counted at each vector's
    /// `capacity` rather than its live length. Feeds the production telemetry
    /// field `MergeRecordsWork::pending_allocated_bytes`.
    pub(crate) fn allocated_bytes(&self) -> usize {
        let row_header = std::mem::size_of::<MemoryRow>();
        self.rows.capacity() * row_header
            + self
                .rows
                .iter()
                .map(|row| {
                    row.values.capacity()
                        + row.keys.capacity() * std::mem::size_of::<[u8; 32]>()
                        + row.offsets.capacity() * std::mem::size_of::<usize>()
                })
                .sum::<usize>()
    }

    /// Locates `key` in `kind`. `position` uses the fact that rows of `kind`
    /// form one contiguous run and their last keys increase with row index.
    fn position(&self, kind: u32, key: &[u8; 32]) -> Position {
        let r = self
            .rows
            .partition_point(|row| row.kind < kind || (row.kind == kind && row.last_key() < key));
        if r < self.rows.len() && self.rows[r].kind == kind {
            // `row.last_key() >= key` by construction, so `Err(slot)` always
            // has `slot < keys.len()` and insertion keeps rows ordered.
            return match self.rows[r].keys.binary_search(key) {
                Ok(slot) => Position::In {
                    row: r,
                    slot,
                    found: true,
                },
                Err(slot) => Position::In {
                    row: r,
                    slot,
                    found: false,
                },
            };
        }
        if r > 0 && self.rows[r - 1].kind == kind {
            // Past the last row of `kind`: append to its last row.
            let last = r - 1;
            return Position::In {
                row: last,
                slot: self.rows[last].keys.len(),
                found: false,
            };
        }
        Position::New { row: r }
    }

    pub(crate) fn get(&self, key: &EditRecordKey) -> Buffered<'_> {
        match self.position(key.kind, &key.key) {
            Position::In {
                row,
                slot,
                found: true,
            } => match self.rows[row].value(slot) {
                Some(value) => Buffered::Live(value),
                None => Buffered::Deleted,
            },
            _ => Buffered::Absent,
        }
    }

    /// Applies one change to memory and returns the previous value's byte
    /// length if the key held a slot (value or tombstone) before the call.
    /// With `keep_tombstone` false a deletion removes its slot instead.
    pub(crate) fn put(
        &mut self,
        key: EditRecordKey,
        value: Option<Vec<u8>>,
        keep_tombstone: bool,
    ) -> Option<usize> {
        if let Position::In {
            row,
            slot,
            found: true,
        } = self.position(key.kind, &key.key)
        {
            let old_len = self.rows[row].offsets[slot + 1] - self.rows[row].offsets[slot];
            if value.is_none() && !keep_tombstone {
                self.rows[row].remove(slot);
                if self.rows[row].keys.is_empty() {
                    self.rows.remove(row);
                    trim_vec(&mut self.rows);
                }
            } else {
                self.rows[row].set(slot, &value);
            }
            return Some(old_len);
        }
        if value.is_none() && !keep_tombstone {
            return None;
        }
        if let Position::In { row, .. } = self.position(key.kind, &key.key) {
            if self.rows[row].keys.len() == WINDOW {
                self.split_row(row);
            }
        }
        self.insert_absent(key, &value);
        None
    }

    fn insert_absent(&mut self, key: EditRecordKey, value: &Option<Vec<u8>>) {
        match self.position(key.kind, &key.key) {
            Position::In { row, slot, .. } => self.rows[row].insert(slot, key.key, value),
            Position::New { row } => self
                .rows
                .insert(row, MemoryRow::with_one(key.kind, key.key, value)),
        }
        trim_vec(&mut self.rows);
    }

    fn split_row(&mut self, r: usize) {
        let half = WINDOW / 2;
        debug_assert_eq!(self.rows[r].keys.len(), WINDOW);
        let mid_byte = self.rows[r].offsets[half];
        let kind = self.rows[r].kind;
        let keys = self.rows[r].keys.split_off(half);
        let values = self.rows[r].values.split_off(mid_byte);
        let offsets: Vec<usize> = self.rows[r]
            .offsets
            .split_off(half)
            .into_iter()
            .map(|offset| offset - mid_byte)
            .collect();
        self.rows[r].offsets.push(mid_byte);
        let tombstones = self.rows[r].tombstones >> half;
        self.rows[r].tombstones &= (1u64 << half) - 1;
        let mut right = MemoryRow {
            kind,
            keys,
            values,
            offsets,
            tombstones,
        };
        self.rows[r].trim();
        right.trim();
        self.rows.insert(r + 1, right);
        trim_vec(&mut self.rows);
    }

    /// Iterator over `(kind, key)` strictly after `after` (`None`: from the
    /// first key of `kind`, including all-zero bytes), stopping at the end
    /// of `kind`. Seeks by binary search; never walks keys before `after`.
    pub(crate) fn iter_from(&self, kind: u32, after: Option<[u8; 32]>) -> MemoryIter<'_> {
        let (r, slot) = match after {
            Some(a) => {
                let r = self.rows.partition_point(|row| {
                    row.kind < kind || (row.kind == kind && row.last_key() < &a)
                });
                let slot = if r < self.rows.len() && self.rows[r].kind == kind {
                    self.rows[r].keys.partition_point(|k| *k <= a)
                } else {
                    0
                };
                (r, slot)
            }
            None => (self.rows.partition_point(|row| row.kind < kind), 0),
        };
        MemoryIter {
            rows: &self.rows,
            kind: Some(kind),
            r,
            slot,
            visited: 0,
        }
    }

    pub(crate) fn iter_all(&self) -> MemoryIter<'_> {
        MemoryIter {
            rows: &self.rows,
            kind: None,
            r: 0,
            slot: 0,
            visited: 0,
        }
    }
}

pub(crate) struct MemoryIter<'a> {
    rows: &'a [MemoryRow],
    kind: Option<u32>,
    r: usize,
    slot: usize,
    visited: u64,
}

impl MemoryIter<'_> {
    /// Slots this iterator stepped over: the visit count a window's caller
    /// reads to see work proportional to the window, not the position.
    pub(crate) fn visited(&self) -> u64 {
        self.visited
    }
}

impl<'a> Iterator for MemoryIter<'a> {
    type Item = (EditRecordKey, Option<&'a [u8]>);

    fn next(&mut self) -> Option<Self::Item> {
        while self.r < self.rows.len() {
            let row = &self.rows[self.r];
            if self.kind.is_some_and(|kind| row.kind != kind) {
                return None;
            }
            if self.slot >= row.keys.len() {
                self.r += 1;
                self.slot = 0;
                continue;
            }
            let slot = self.slot;
            self.slot += 1;
            self.visited += 1;
            return Some((
                EditRecordKey {
                    kind: row.kind,
                    key: row.keys[slot],
                },
                row.value(slot),
            ));
        }
        None
    }
}
