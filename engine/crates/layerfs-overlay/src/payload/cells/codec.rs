//! Stored cell codec: bytes trimmed to the last valid one, optional validity.
use crate::{OverlayError, OverlayResult, PayloadWork, CELL_BYTES, MASK_BYTES};
use std::cell::Cell;

/// One cell row as stored. `validity` absent means every stored byte is valid.
pub(crate) struct Stored {
    pub epoch: i64,
    pub data: Vec<u8>,
    pub validity: Option<Vec<u8>>,
}
/// One cell expanded to its full logical window; mask bits are little-order.
pub(crate) struct Window {
    pub data: Box<[u8; CELL_BYTES]>,
    pub mask: Box<[u8; MASK_BYTES]>,
}
impl Stored {
    pub fn decode(row: &rusqlite::Row<'_>, first: usize) -> rusqlite::Result<Self> {
        Ok(Self {
            epoch: row.get(first)?,
            data: row.get(first + 1)?,
            validity: row.get(first + 2)?,
        })
    }
    /// Whether stored byte `index` is a written byte.
    pub fn valid(&self, index: usize) -> bool {
        match &self.validity {
            None => index < self.data.len(),
            Some(mask) => mask
                .get(index / 8)
                .is_some_and(|b| b & (1 << (index % 8)) != 0),
        }
    }
    pub fn expand(&self, work: &Cell<PayloadWork>) -> OverlayResult<Window> {
        if self.data.is_empty()
            || self.data.len() > CELL_BYTES
            || self
                .validity
                .as_ref()
                .is_some_and(|mask| mask.len() != self.data.len().div_ceil(8))
        {
            return Err(OverlayError::Invalid("stored cell"));
        }
        let mut window = Window::empty(work);
        window.data[..self.data.len()].copy_from_slice(&self.data);
        match &self.validity {
            Some(mask) => window.mask[..mask.len()].copy_from_slice(mask),
            None => window.set(0, self.data.len()),
        }
        let mut observed = work.get();
        observed.cell_copy_bytes = observed.cell_copy_bytes.saturating_add(
            self.data.len() as u64 + self.validity.as_ref().map_or(0, |m| m.len() as u64),
        );
        work.set(observed);
        Ok(window)
    }
}
impl Window {
    pub fn empty(work: &Cell<PayloadWork>) -> Self {
        let mut observed = work.get();
        observed.cell_zeroed_bytes = observed
            .cell_zeroed_bytes
            .saturating_add((CELL_BYTES + MASK_BYTES) as u64);
        work.set(observed);
        Self {
            data: Box::new([0; CELL_BYTES]),
            mask: Box::new([0; MASK_BYTES]),
        }
    }
    /// Marks `[from, to)` written, a mask byte at a time.
    pub fn set(&mut self, from: usize, to: usize) {
        if from >= to {
            return;
        }
        let (first, last) = (from / 8, (to - 1) / 8);
        let head = 0xff_u8 << (from % 8);
        let tail = 0xff_u8 >> (7 - (to - 1) % 8);
        if first == last {
            self.mask[first] |= head & tail;
        } else {
            self.mask[first] |= head;
            self.mask[first + 1..last].fill(0xff);
            self.mask[last] |= tail;
        }
    }
    /// Drops every byte at or above `from`.
    pub fn cut(&mut self, from: usize) {
        if from >= CELL_BYTES {
            return;
        }
        let first = from / 8;
        self.mask[first] &= !(0xff_u8 << (from % 8));
        self.mask[first + 1..].fill(0);
    }
    /// Stored form, or None when no byte is valid. Unwritten bytes inside the
    /// stored prefix are zeroed so a row never carries stale data.
    pub fn trim(&self, work: &Cell<PayloadWork>) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
        let top = self.mask.iter().rposition(|bits| *bits != 0)?;
        let length = top * 8 + (8 - self.mask[top].leading_zeros() as usize);
        let mut data = self.data[..length].to_vec();
        let mut dense = true;
        for (bytes, bits) in data.chunks_mut(8).zip(self.mask.iter()) {
            // A full mask byte keeps its eight bytes; the last chunk can be
            // shorter, and its mask has no bit past `length`.
            if *bits == 0xff || (bytes.len() < 8 && *bits == 0xff >> (8 - bytes.len())) {
                continue;
            }
            dense = false;
            for (at, byte) in bytes.iter_mut().enumerate() {
                if *bits & (1 << at) == 0 {
                    *byte = 0;
                }
            }
        }
        let validity = (!dense).then(|| {
            let mut mask = self.mask[..length.div_ceil(8)].to_vec();
            if length % 8 != 0 {
                let tail = mask.len() - 1;
                mask[tail] &= (1 << (length % 8)) - 1;
            }
            mask
        });
        let mut observed = work.get();
        observed.cell_copy_bytes = observed
            .cell_copy_bytes
            .saturating_add(length as u64 + validity.as_ref().map_or(0, |m| m.len() as u64));
        work.set(observed);
        Some((data, validity))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The definitions the byte-wise forms replace, one mask bit at a time.
    fn set_bits(mask: &mut [u8; MASK_BYTES], from: usize, to: usize) {
        for bit in from..to {
            mask[bit / 8] |= 1 << (bit % 8);
        }
    }
    fn cut_bits(mask: &mut [u8; MASK_BYTES], from: usize) {
        for bit in from..CELL_BYTES {
            mask[bit / 8] &= !(1 << (bit % 8));
        }
    }
    fn trim_bits(window: &Window) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
        let last = (0..CELL_BYTES)
            .rev()
            .find(|bit| window.mask[bit / 8] & (1 << (bit % 8)) != 0)?;
        let length = last + 1;
        let mut data = window.data[..length].to_vec();
        let mut dense = true;
        for (index, byte) in data.iter_mut().enumerate() {
            if window.mask[index / 8] & (1 << (index % 8)) == 0 {
                *byte = 0;
                dense = false;
            }
        }
        let validity = (!dense).then(|| window.mask[..length.div_ceil(8)].to_vec());
        Some((data, validity))
    }

    #[test]
    fn byte_wise_masks_match_the_bit_wise_definition() {
        let work = Cell::new(PayloadWork::default());
        // Every boundary class: empty, inside one byte, byte aligned, the
        // first and last bit of the cell, and spans across many bytes.
        let edges = [
            0, 1, 3, 7, 8, 9, 15, 16, 17, 63, 64, 65, 1000, 2047, 2048, 4087, 4088, 4089, 4095,
            4096,
        ];
        let mut seed = 0x9e37_79b9_u32;
        let mut cases = 0;
        for &from in &edges {
            for &to in &edges {
                for &cut in &[0, 5, 8, 100, 2048, 4095, 4096] {
                    let mut window = Window::empty(&work);
                    for (at, byte) in window.data.iter_mut().enumerate() {
                        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        *byte = (seed >> 24) as u8 | u8::from(at % 7 == 0);
                    }
                    let mut expected = *window.mask;
                    // A stored prefix first, as an expanded row has.
                    window.set(0, from / 2);
                    set_bits(&mut expected, 0, from / 2);
                    window.set(from, to);
                    set_bits(&mut expected, from, to);
                    assert_eq!(*window.mask, expected, "set {from}..{to}");
                    let trimmed = trim_bits(&window);
                    assert_eq!(window.trim(&work), trimmed, "trim {from}..{to}");
                    window.cut(cut);
                    cut_bits(&mut expected, cut);
                    assert_eq!(*window.mask, expected, "cut {cut} after {from}..{to}");
                    assert_eq!(
                        window.trim(&work),
                        trim_bits(&window),
                        "trim after cut {cut}"
                    );
                    cases += 1;
                }
            }
        }
        assert_eq!(cases, 20 * 20 * 7);
    }
}
