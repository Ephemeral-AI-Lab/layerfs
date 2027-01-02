//! Nanami Kite's ordered 64-key rows (#1945), with only live slots.
//! Each row packs its values together. The last key identifies its range.
//! Charge all vector capacities before growth and return slack on shrink.

use super::merge_records::WINDOW;
use layerfs_content::{EditRecordChange, EditRecordExpected, EditRecordKey};
use std::mem::size_of;

#[derive(Default)]
struct Row {
    kind: u32,
    // Exclusive end of each value. A row fits at most 64 * 64 KiB.
    slots: Vec<([u8; 8], u32)>,
    // Serial keys share 24 zero bytes. Only rows with other keys need
    // prefixes, one per slot in the same order.
    prefixes: Vec<[u8; 24]>,
    values: Vec<u8>,
}

impl Row {
    fn key(&self, i: usize) -> [u8; 32] {
        let mut key = [0; 32];
        if let Some(prefix) = self.prefixes.get(i) {
            key[..24].copy_from_slice(prefix);
        }
        key[24..].copy_from_slice(&self.slots[i].0);
        key
    }

    fn lower(&self, key: &[u8; 32]) -> usize {
        if self.prefixes.is_empty() {
            if key[..24] != [0; 24] {
                return self.slots.len();
            }
            return self.slots.partition_point(|s| s.0[..] < key[24..]);
        }
        let mut lo = 0;
        let mut hi = self.slots.len();
        while lo < hi {
            let i = (lo + hi) / 2;
            if self.key(i) < *key {
                lo = i + 1;
            } else {
                hi = i;
            }
        }
        lo
    }

    fn start(&self, slot: usize) -> usize {
        if slot == 0 {
            0
        } else {
            self.slots[slot - 1].1 as usize
        }
    }

    fn value(&self, slot: usize) -> &[u8] {
        &self.values[self.start(slot)..self.start(slot + 1)]
    }

    fn bytes(&self) -> usize {
        self.slots.capacity() * size_of::<([u8; 8], u32)>()
            + self.prefixes.capacity() * 24
            + self.values.capacity()
    }
}

// Grow geometrically within the allowance, or by just the missing amount
// near its limit. No caller-controlled Vec capacity transfers into the index.
fn reserve<T>(v: &mut Vec<T>, extra: usize, left: &mut usize) -> Option<()> {
    grow(v, extra, None, left)
}

fn grow<T>(v: &mut Vec<T>, extra: usize, packed: Option<usize>, left: &mut usize) -> Option<()> {
    let need = v.len() + extra;
    if need <= v.capacity() {
        return Some(());
    }
    let old = v.capacity();
    let missing = need - old;
    let available = *left / size_of::<T>();
    if missing > available {
        return None;
    }
    let mut growth = if extra >= 512 {
        0
    } else if old < WINDOW {
        old
    } else {
        old / 2
    };
    // Only packed values have a known number of slots left. Small values
    // after a large one should not force a resize on every append.
    if let Some(count) = packed {
        let width = extra.max(need / count);
        growth = growth.min(missing + (WINDOW - count) * width);
    }
    let growth = missing.max(growth.min(available));
    v.try_reserve_exact(old + growth - v.len()).ok()?;
    *left = left.checked_sub((v.capacity() - old) * size_of::<T>())?;
    Some(())
}

fn trim<T>(v: &mut Vec<T>, left: &mut usize) {
    let old = v.capacity();
    // A full packed row leaves exactly half its capacity on each split.
    if old >= v.len() * 2 {
        v.shrink_to_fit();
        *left += (old - v.capacity()) * size_of::<T>();
    }
}

#[derive(Default)]
pub(crate) struct MemoryRows {
    rows: Vec<Row>,
}

impl MemoryRows {
    fn seek(&self, kind: u32, key: &[u8; 32]) -> usize {
        // Captured values arrive in serial order. An append and its
        // absence guard need only the upper bound of the last row.
        let before = |row: &Row| {
            if row.kind != kind {
                return row.kind < kind;
            }
            let last = row.slots.len() - 1;
            if row.prefixes.is_empty() {
                key[..24] != [0; 24] || row.slots[last].0[..] < key[24..]
            } else {
                row.key(last) < *key
            }
        };
        if self.rows.last().is_some_and(before) {
            self.rows.len()
        } else {
            self.rows.partition_point(before)
        }
    }

    /// A sorted batch of new serials beyond the last key proves every
    /// absence guard at once. Pack one full row without growing its vectors
    /// for each slot. None is a capacity refusal, false uses ordinary edits.
    pub(crate) fn append_window(
        &mut self,
        changes: &[EditRecordChange],
        bytes: usize,
        left: &mut usize,
    ) -> Option<bool> {
        if changes.len() != WINDOW {
            return Some(false);
        }
        let first = changes[0].key;
        let last = changes[WINDOW - 1].key;
        // With sorted keys, the final zero prefix proves every prefix is zero.
        if first.kind != last.kind
            || last.key[..24] != [0; 24]
            || self.seek(first.kind, &first.key) != self.rows.len()
            || self
                .rows
                .last()
                .is_some_and(|row| row.kind == first.kind && row.slots.len() < WINDOW)
            || changes
                .iter()
                .any(|c| !matches!(c.expected, EditRecordExpected::Missing) || c.value.is_none())
        {
            return Some(false);
        }
        reserve(&mut self.rows, 1, left)?;
        let mut row = Row {
            kind: first.kind,
            ..Default::default()
        };
        reserve(&mut row.slots, WINDOW, left)?;
        reserve(&mut row.values, bytes, left)?;
        for change in changes {
            row.values
                .extend_from_slice(change.value.as_deref().unwrap());
            row.slots.push((
                change.key.key[24..].try_into().unwrap(),
                row.values.len() as u32,
            ));
        }
        self.rows.push(row);
        Some(true)
    }

    pub(crate) fn get(&self, key: &EditRecordKey) -> Option<&[u8]> {
        let row = self.rows.get(self.seek(key.kind, &key.key))?;
        if row.kind != key.kind {
            return None;
        }
        let slot = row.lower(&key.key);
        (slot < row.slots.len() && row.key(slot) == key.key).then(|| row.value(slot))
    }

    pub(crate) fn iter_from(
        &self,
        kind: u32,
        after: Option<[u8; 32]>,
    ) -> impl Iterator<Item = ([u8; 32], &[u8])> {
        let start = self.seek(kind, &after.unwrap_or([0; 32]));
        self.rows[start..]
            .iter()
            .take_while(move |r| r.kind == kind)
            .enumerate()
            .flat_map(move |(n, row)| {
                let first = if n == 0 {
                    after.map_or(0, |k| {
                        let i = row.lower(&k);
                        i + usize::from(i < row.slots.len() && row.key(i) == k)
                    })
                } else {
                    0
                };
                (first..row.slots.len()).map(move |i| (row.key(i), row.value(i)))
            })
    }

    pub(crate) fn release(&mut self, first: u32, last: u32, left: &mut usize) {
        let lo = self.rows.partition_point(|r| r.kind < first);
        let hi = self.rows.partition_point(|r| r.kind <= last);
        self.reclaim(lo, hi, left);
    }

    pub(crate) fn release_prefix(&mut self, through: EditRecordKey, left: &mut usize) {
        let lo = self.rows.partition_point(|r| r.kind < through.kind);
        let hi = self.rows.partition_point(|r| {
            r.kind < through.kind
                || (r.kind == through.kind && r.key(r.slots.len() - 1) <= through.key)
        });
        // Batch compaction so moving the tail costs at most 32 descriptors
        // per reclaimed page. The final whole-kind sweep takes any residue.
        if (hi - lo) * 32 >= self.rows.len() {
            self.reclaim(lo, hi, left);
        }
    }

    fn reclaim(&mut self, lo: usize, hi: usize, left: &mut usize) {
        if lo < hi {
            for row in self.rows.drain(lo..hi) {
                *left += row.bytes();
            }
            trim(&mut self.rows, left);
        }
    }

    // Only a middle insertion splits a row. Ordered producers fill the
    // last row of a kind completely before starting another.
    fn split(&mut self, i: usize, left: &mut usize) -> Option<()> {
        reserve(&mut self.rows, 1, left)?;
        let row = &mut self.rows[i];
        let half = WINDOW / 2;
        let at = row.start(half);
        let mut right = Row {
            kind: row.kind,
            ..Default::default()
        };
        reserve(&mut right.slots, half, left)?;
        reserve(&mut right.values, row.values.len() - at, left)?;
        if !row.prefixes.is_empty() {
            reserve(&mut right.prefixes, half, left)?;
            right.prefixes.extend(row.prefixes.drain(half..));
            trim(&mut row.prefixes, left);
        }
        right.slots.extend(
            row.slots
                .drain(half..)
                .map(|(key, end)| (key, end - at as u32)),
        );
        right.values.extend(row.values.drain(at..));
        trim(&mut row.slots, left);
        trim(&mut row.values, left);
        self.rows.insert(i + 1, right);
        Some(())
    }

    /// All guards were checked before the first mutation. On a capacity
    /// refusal the caller discards the entire private operation.
    pub(crate) fn put(
        &mut self,
        key: EditRecordKey,
        value: Option<&[u8]>,
        left: &mut usize,
    ) -> Option<()> {
        let mut i = self.seek(key.kind, &key.key);
        let mut append = false;
        if self.rows.get(i).is_none_or(|r| r.kind != key.kind) {
            if value.is_none() {
                return Some(());
            }
            append = true;
            if i > 0 && self.rows[i - 1].kind == key.kind && self.rows[i - 1].slots.len() < WINDOW {
                i -= 1;
            } else {
                reserve(&mut self.rows, 1, left)?;
                self.rows.insert(
                    i,
                    Row {
                        kind: key.kind,
                        ..Default::default()
                    },
                );
            }
        }
        let mut slot = if append {
            self.rows[i].slots.len()
        } else {
            self.rows[i].lower(&key.key)
        };
        let found = slot < self.rows[i].slots.len() && self.rows[i].key(slot) == key.key;
        if !found {
            if value.is_none() {
                return Some(());
            }
            if self.rows[i].slots.len() == WINDOW {
                self.split(i, left)?;
                if slot >= WINDOW / 2 {
                    i += 1;
                    slot -= WINDOW / 2;
                }
            }
        }
        let row = &mut self.rows[i];
        let start = row.start(slot);
        let end = if found { row.start(slot + 1) } else { start };
        let bytes = value.unwrap_or_default();
        grow(
            &mut row.values,
            bytes.len().saturating_sub(end - start),
            Some(row.slots.len() + usize::from(!found)),
            left,
        )?;
        if !found {
            reserve(&mut row.slots, 1, left)?;
            let (prefix, suffix) = key.key.split_first_chunk::<24>().unwrap();
            if !row.prefixes.is_empty() || *prefix != [0; 24] {
                let extra = row.slots.len() + 1 - row.prefixes.len();
                reserve(&mut row.prefixes, extra, left)?;
                row.prefixes.resize(row.slots.len(), [0; 24]);
                row.prefixes.insert(slot, *prefix);
            }
            row.slots
                .insert(slot, (suffix.try_into().unwrap(), start as u32));
        }
        if append {
            row.values.extend_from_slice(bytes);
        } else {
            row.values.splice(start..end, bytes.iter().copied());
        }
        if value.is_none() {
            row.slots.remove(slot);
            if !row.prefixes.is_empty() {
                row.prefixes.remove(slot);
                trim(&mut row.prefixes, left);
            }
        }
        for (_, offset) in &mut row.slots[slot..] {
            *offset = (*offset as usize - (end - start) + bytes.len()) as u32;
        }
        if row.slots.is_empty() {
            *left += self.rows.remove(i).bytes();
            trim(&mut self.rows, left);
        } else if end > start || value.is_none() {
            trim(&mut row.slots, left);
            trim(&mut row.values, left);
        }
        Some(())
    }
}
