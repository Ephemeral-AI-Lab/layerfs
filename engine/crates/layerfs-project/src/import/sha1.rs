//! SHA-1, for what git names with it: a blob, and an index's own checksum.

/// One running digest.
pub(crate) struct Sha1 {
    state: [u32; 5],
    /// Bytes taken in but not yet digested, fewer than a block.
    pending: [u8; BLOCK],
    held: usize,
    length: u64,
}

const BLOCK: usize = 64;

impl Sha1 {
    pub(crate) fn new() -> Self {
        Self {
            state: [
                0x6745_2301,
                0xefcd_ab89,
                0x98ba_dcfe,
                0x1032_5476,
                0xc3d2_e1f0,
            ],
            pending: [0; BLOCK],
            held: 0,
            length: 0,
        }
    }

    /// The digest that names a git blob of `length` bytes, before those bytes.
    pub(crate) fn blob(length: u64) -> Self {
        let mut digest = Self::new();
        digest.update(format!("blob {length}\0").as_bytes());
        digest
    }

    pub(crate) fn update(&mut self, mut bytes: &[u8]) {
        self.length += bytes.len() as u64;
        if self.held > 0 {
            let (head, rest) = bytes.split_at(bytes.len().min(BLOCK - self.held));
            self.pending[self.held..self.held + head.len()].copy_from_slice(head);
            self.held += head.len();
            bytes = rest;
            if self.held < BLOCK {
                return;
            }
            compress(&mut self.state, &self.pending);
            self.held = 0;
        }
        let mut blocks = bytes.chunks_exact(BLOCK);
        for block in &mut blocks {
            compress(&mut self.state, block);
        }
        let rest = blocks.remainder();
        self.pending[..rest.len()].copy_from_slice(rest);
        self.held = rest.len();
    }

    pub(crate) fn finish(mut self) -> [u8; 20] {
        let bits = self.length.wrapping_mul(8);
        let padding = BLOCK - (self.held + 8) % BLOCK;
        let mut end = [0; BLOCK + 8];
        end[0] = 0x80;
        end[padding..padding + 8].copy_from_slice(&bits.to_be_bytes());
        self.update(&end[..padding + 8]);
        let mut out = [0; 20];
        for (slot, word) in out.chunks_exact_mut(4).zip(self.state) {
            slot.copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

/// Digests one block of [`BLOCK`] bytes.
fn compress(state: &mut [u32; 5], block: &[u8]) {
    let mut words = [0u32; 80];
    for (word, bytes) in words.iter_mut().zip(block.chunks_exact(4)) {
        *word = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    }
    for at in 16..80 {
        words[at] =
            (words[at - 3] ^ words[at - 8] ^ words[at - 14] ^ words[at - 16]).rotate_left(1);
    }
    let mut v = *state;
    rounds(&mut v, &words[..20], 0x5a82_7999, |b, c, d| {
        d ^ (b & (c ^ d))
    });
    rounds(&mut v, &words[20..40], 0x6ed9_eba1, |b, c, d| b ^ c ^ d);
    rounds(&mut v, &words[40..60], 0x8f1b_bcdc, |b, c, d| {
        (b & c) | (d & (b | c))
    });
    rounds(&mut v, &words[60..], 0xca62_c1d6, |b, c, d| b ^ c ^ d);
    for (sum, value) in state.iter_mut().zip(v) {
        *sum = sum.wrapping_add(value);
    }
}

/// Twenty rounds with one constant and one mixing function, five at a time:
/// after five the five values are back in their places.
#[inline(always)]
fn rounds(v: &mut [u32; 5], words: &[u32], constant: u32, mix: impl Fn(u32, u32, u32) -> u32) {
    let [mut a, mut b, mut c, mut d, mut e] = *v;
    let round = |a: u32, b: &mut u32, c: u32, d: u32, e: &mut u32, word: u32| {
        let mixed = mix(*b, c, d).wrapping_add(constant).wrapping_add(word);
        *e = e.wrapping_add(a.rotate_left(5)).wrapping_add(mixed);
        *b = b.rotate_left(30);
    };
    for word in words.chunks_exact(5) {
        round(a, &mut b, c, d, &mut e, word[0]);
        round(e, &mut a, b, c, &mut d, word[1]);
        round(d, &mut e, a, b, &mut c, word[2]);
        round(c, &mut d, e, a, &mut b, word[3]);
        round(b, &mut c, d, e, &mut a, word[4]);
    }
    *v = [a, b, c, d, e];
}
