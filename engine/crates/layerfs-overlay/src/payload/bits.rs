//! Runs of bits in the little-order maps of bytes: a cell's mask and the bytes
//! of a read window that are decided. A map is searched a word at a time, so
//! it costs its runs, not its bits.
use crate::cells::mark;
use std::ops::Range;

/// The first bit of `range` that is `set`, or the range's end. Bits behind
/// the map are clear.
fn next(bits: &[u8], range: Range<usize>, set: bool) -> usize {
    let (mut at, flip) = (range.start, if set { 0 } else { u64::MAX });
    let bits = &bits[..bits.len().min(range.end.div_ceil(8))];
    while at < range.end {
        let rest = bits.get(at / 8..).unwrap_or_default();
        let word = match rest.first_chunk::<8>() {
            Some(word) => u64::from_le_bytes(*word),
            None => rest
                .iter()
                .rfold(0, |word, byte| (word << 8) | u64::from(*byte)),
        };
        let found = (word ^ flip) >> (at % 8);
        if found != 0 {
            return range.end.min(at + found.trailing_zeros() as usize);
        }
        at += 64 - at % 8;
        // Sixty-four bytes at a time are passed where none holds such a bit.
        let alike = |group: &&[u8]| {
            let differ = group.iter().fold(0, |any, byte| any | (byte ^ flip as u8));
            differ == 0
        };
        let rest = bits.get(at / 8..).unwrap_or_default();
        at += 512 * rest.chunks_exact(64).take_while(alike).count();
    }
    range.end
}
/// The runs of set bits of `mask` within `range`, in order.
pub fn mask_runs(mask: &[u8], range: Range<usize>) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut at = range.start;
    std::iter::from_fn(move || {
        let from = next(mask, at..range.end, true);
        at = next(mask, from..range.end, false);
        (from < at).then_some(from..at)
    })
}
/// Which bytes of one read window are decided, by a row, a local zero or a
/// reference range. The base decides the others.
pub(crate) struct Decided {
    bits: Vec<u8>,
    length: usize,
    left: usize,
}
impl Decided {
    pub fn new(length: usize) -> Self {
        let mut bits = vec![0; length.div_ceil(8)];
        let end = 8 * bits.len();
        mark(&mut bits, length, end);
        Self {
            bits,
            length,
            left: length,
        }
    }
    /// How many bytes are not decided yet.
    pub const fn left(&self) -> usize {
        self.left
    }
    /// Whether nothing is decided yet.
    pub const fn untouched(&self) -> bool {
        self.left == self.length
    }
    /// Whether a byte of `range` is not decided yet.
    pub fn open(&self, range: Range<usize>) -> bool {
        next(&self.bits, range.clone(), false) < range.end
    }
    /// Decides the bytes of `range`; `won` gets each run of them that was not
    /// decided before, in order.
    pub fn take(&mut self, range: Range<usize>, mut won: impl FnMut(Range<usize>)) {
        let mut at = range.start;
        while at < range.end {
            let from = next(&self.bits, at..range.end, false);
            at = match self.untouched() {
                true => range.end,
                false => next(&self.bits, from..range.end, true),
            };
            if from < at {
                mark(&mut self.bits, from, at);
                self.left -= at - from;
                won(from..at);
            }
        }
    }
    /// The mask of the bytes nothing decided, and the range from the first of
    /// them to behind the last.
    pub fn inherited(mut self) -> (Vec<u8>, Range<usize>) {
        self.bits.iter_mut().for_each(|bits| *bits = !*bits);
        let end = self
            .bits
            .iter()
            .rposition(|bits| *bits != 0)
            .map_or(0, |last| {
                8 * last + 8 - self.bits[last].leading_zeros() as usize
            });
        let from = next(&self.bits, 0..end, true);
        (self.bits, from..end)
    }
}
