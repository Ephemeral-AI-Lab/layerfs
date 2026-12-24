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
    fn check(&self) -> OverlayResult<()> {
        let bits = self.data.len().div_ceil(8);
        if self.data.is_empty()
            || self.data.len() > CELL_BYTES
            || self
                .validity
                .as_ref()
                .is_some_and(|mask| mask.len() != bits)
        {
            return Err(OverlayError::Invalid("stored cell"));
        }
        Ok(())
    }
    /// The bytes and a mask of them, marked throughout for a dense row.
    pub fn parts(self) -> OverlayResult<(Vec<u8>, Vec<u8>)> {
        self.check()?;
        let length = self.data.len();
        let mask = self.validity.unwrap_or_else(|| {
            let mut mask = vec![0; length.div_ceil(8)];
            mark(&mut mask, 0, length);
            mask
        });
        Ok((self.data, mask))
    }
    pub fn expand(&self, work: &Cell<PayloadWork>) -> OverlayResult<Window> {
        self.check()?;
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
    /// Marks `[from, to)` written.
    pub fn set(&mut self, from: usize, to: usize) {
        mark(&mut self.mask[..], from, to);
    }
    /// Drops every byte at or above `from`.
    pub fn cut(&mut self, from: usize) {
        if from < CELL_BYTES {
            self.mask[from / 8] &= !(u8::MAX << (from % 8));
            self.mask[from / 8 + 1..].fill(0);
        }
    }
    /// Stored form, or None when no byte is valid. Unwritten bytes inside the
    /// stored prefix are zeroed so a row never carries stale data.
    pub fn trim(&self, work: &Cell<PayloadWork>) -> Option<(Vec<u8>, Option<Vec<u8>>)> {
        let last = self.mask.iter().rposition(|bits| *bits != 0)?;
        let mask = &self.mask[..=last];
        let length = mask.len() * 8 - mask[last].leading_zeros() as usize;
        let mut data = self.data[..length].to_vec();
        let validity = (!marked(mask, length)).then(|| {
            for (bytes, bits) in data.chunks_mut(8).zip(mask) {
                for (bit, byte) in bytes.iter_mut().enumerate() {
                    if bits & (1 << bit) == 0 {
                        *byte = 0;
                    }
                }
            }
            mask.to_vec()
        });
        let mut observed = work.get();
        observed.cell_copy_bytes = observed
            .cell_copy_bytes
            .saturating_add(length as u64 + validity.as_ref().map_or(0, |m| m.len() as u64));
        work.set(observed);
        Some((data, validity))
    }
}
/// Marks bytes `[from, to)` in a little-order mask.
pub(crate) fn mark(mask: &mut [u8], from: usize, to: usize) {
    if from >= to {
        return;
    }
    let (first, last) = (from / 8, (to - 1) / 8);
    let (head, tail) = (u8::MAX << (from % 8), u8::MAX >> (7 - (to - 1) % 8));
    if first == last {
        mask[first] |= head & tail;
        return;
    }
    mask[first] |= head;
    mask[first + 1..last].fill(u8::MAX);
    mask[last] |= tail;
}
/// Whether all of the first `length` bytes are marked and none after them.
pub(crate) fn marked(mask: &[u8], length: usize) -> bool {
    let (whole, bits) = (length / 8, length % 8);
    mask[..whole].iter().all(|byte| *byte == u8::MAX)
        && (bits == 0 || mask[whole] == u8::MAX >> (8 - bits))
}
