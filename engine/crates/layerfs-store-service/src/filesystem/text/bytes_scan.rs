//! Zero-dependency safe-Rust byte and literal scanners for `file.grep`
//! (no extra crates or `unsafe`).

const WORD_BYTES: usize = core::mem::size_of::<usize>();
const HI_BITS: usize = usize::from_ne_bytes([0x80; WORD_BYTES]);
const NON_HI: usize = !HI_BITS;

/// Borrow-free lane mask: each byte lane is `0x80` iff the byte is `0x00`,
/// and `0x00` otherwise. For every `b` in `0..=255`, `(b & 0x7F) + 0x7F` lies
/// in `0x7F..=0xFE`, so no carry crosses a byte boundary.
#[inline]
fn zero_byte_mask(word: usize) -> usize {
    !(((word & NON_HI).wrapping_add(NON_HI)) | word | NON_HI)
}

#[inline]
fn repeat_byte(byte: u8) -> usize {
    usize::from_ne_bytes([byte; WORD_BYTES])
}

#[inline]
fn first_lane(mask: usize) -> usize {
    if cfg!(target_endian = "little") {
        (mask.trailing_zeros() >> 3) as usize
    } else {
        (mask.leading_zeros() >> 3) as usize
    }
}

#[inline]
fn last_lane(mask: usize) -> usize {
    if cfg!(target_endian = "little") {
        (WORD_BYTES - 1) - (mask.leading_zeros() >> 3) as usize
    } else {
        (WORD_BYTES - 1) - (mask.trailing_zeros() >> 3) as usize
    }
}

#[inline]
fn clear_first_lane(mask: usize) -> usize {
    if cfg!(target_endian = "little") {
        mask & (mask - 1)
    } else {
        mask ^ (1usize << (usize::BITS - 1 - mask.leading_zeros()))
    }
}

/// First index of `needle` in `haystack`.
#[inline]
pub fn find_byte(needle: u8, haystack: &[u8]) -> Option<usize> {
    let mask = repeat_byte(needle);
    let mut i = 0;
    while i + WORD_BYTES <= haystack.len() {
        let word = usize::from_ne_bytes(haystack[i..i + WORD_BYTES].try_into().unwrap());
        let hit = zero_byte_mask(word ^ mask);
        if hit != 0 {
            return Some(i + first_lane(hit));
        }
        i += WORD_BYTES;
    }
    haystack[i..]
        .iter()
        .position(|&b| b == needle)
        .map(|off| i + off)
}

/// Last index of `needle` in `haystack`.
#[inline]
pub fn rfind_byte(needle: u8, haystack: &[u8]) -> Option<usize> {
    let mask = repeat_byte(needle);
    let mut end = haystack.len();
    while end >= WORD_BYTES {
        let start = end - WORD_BYTES;
        let word = usize::from_ne_bytes(haystack[start..end].try_into().unwrap());
        let hit = zero_byte_mask(word ^ mask);
        if hit != 0 {
            return Some(start + last_lane(hit));
        }
        end = start;
    }
    haystack[..end].iter().rposition(|&b| b == needle)
}

/// Number of occurrences of `needle` in `haystack`.
#[inline]
pub fn count_byte(needle: u8, haystack: &[u8]) -> usize {
    let mask = repeat_byte(needle);
    let mut total = 0usize;
    let mut i = 0;
    while i + WORD_BYTES <= haystack.len() {
        let word = usize::from_ne_bytes(haystack[i..i + WORD_BYTES].try_into().unwrap());
        total += zero_byte_mask(word ^ mask).count_ones() as usize;
        i += WORD_BYTES;
    }
    for &b in &haystack[i..] {
        total += usize::from(b == needle);
    }
    total
}

/// Checks that `bytes` is pure non-NUL ASCII (and CR-free when `reject_cr`).
/// Returns `Ok(())` when clean, or `Err(at)` with the byte offset of the first
/// word (or tail byte) holding a NUL, non-ASCII byte, or rejected CR.
#[inline]
pub fn ascii_no_nul(bytes: &[u8], reject_cr: bool) -> Result<(), usize> {
    let cr_mask = repeat_byte(b'\r');
    let mut i = 0;
    while i + WORD_BYTES <= bytes.len() {
        let word = usize::from_ne_bytes(bytes[i..i + WORD_BYTES].try_into().unwrap());
        let mut bad = (word & HI_BITS) | zero_byte_mask(word);
        if reject_cr {
            bad |= zero_byte_mask(word ^ cr_mask);
        }
        if bad != 0 {
            return Err(i);
        }
        i += WORD_BYTES;
    }
    for (off, &b) in bytes[i..].iter().enumerate() {
        if b == 0 || b >= 0x80 || (reject_cr && b == b'\r') {
            return Err(i + off);
        }
    }
    Ok(())
}

/// Single-pass fused check: returns `true` only when `bytes` is pure non-NUL
/// ASCII and does not contain `finder`'s literal needle. Returns `false` on any
/// hit, NUL, non-ASCII byte, or comparison-budget trip so callers fall back to
/// the full validation and Two-Way search path.
#[inline]
pub fn ascii_no_nul_lacks(bytes: &[u8], finder: &Finder<'_>) -> bool {
    let n = finder.needle.len();
    if bytes.len() < n {
        return ascii_no_nul(bytes, false).is_ok();
    }
    if n == 1 {
        let mask = repeat_byte(finder.ba);
        let mut i = 0;
        while i + WORD_BYTES <= bytes.len() {
            let word = usize::from_ne_bytes(bytes[i..i + WORD_BYTES].try_into().unwrap());
            if ((word & HI_BITS) | zero_byte_mask(word) | zero_byte_mask(word ^ mask)) != 0 {
                return false;
            }
            i += WORD_BYTES;
        }
        return bytes[i..]
            .iter()
            .all(|&b| b != 0 && b < 0x80 && b != finder.ba);
    }
    if finder.a > 0 && ascii_no_nul(&bytes[..finder.a], false).is_err() {
        return false;
    }
    let max_start = bytes.len() - n;
    let mask_a = repeat_byte(finder.ba);
    let mask_b = repeat_byte(finder.bb);
    let mut compared = 0usize;
    let max_compared = bytes.len().saturating_mul(4).max(256);
    let mut i = 0;
    while i + WORD_BYTES <= max_start + 1 {
        let wa = usize::from_ne_bytes(
            bytes[i + finder.a..i + finder.a + WORD_BYTES]
                .try_into()
                .unwrap(),
        );
        if ((wa & HI_BITS) | zero_byte_mask(wa)) != 0 {
            return false;
        }
        let mut hit = zero_byte_mask(wa ^ mask_a);
        if finder.two_anchors && hit != 0 {
            let wb = usize::from_ne_bytes(
                bytes[i + finder.b..i + finder.b + WORD_BYTES]
                    .try_into()
                    .unwrap(),
            );
            hit &= zero_byte_mask(wb ^ mask_b);
        }
        while hit != 0 {
            let pos = i + first_lane(hit);
            let slice = &bytes[pos..pos + n];
            match slice.iter().zip(finder.needle).position(|(x, y)| x != y) {
                None => return false,
                Some(diff) => compared = compared.saturating_add(diff + 1),
            }
            if compared > max_compared {
                return false;
            }
            hit = clear_first_lane(hit);
        }
        i += WORD_BYTES;
    }
    if ascii_no_nul(&bytes[i + finder.a..], false).is_err() {
        return false;
    }
    !(i..=max_start).any(|pos| {
        bytes[pos + finder.a] == finder.ba
            && (!finder.two_anchors || bytes[pos + finder.b] == finder.bb)
            && bytes[pos..pos + n] == *finder.needle
    })
}

/// Approximate byte frequency rank (lower = rarer) for anchor selection.
const BYTE_RANK: [u8; 256] = [
    // 0x00..0x0F (TAB, LF, CR ranked higher)
    0, 1, 2, 3, 4, 5, 6, 7, 8, 220, 240, 9, 10, 210, 11, 12, // 0x10..0x1F
    13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, // 0x20..0x2F
    255, 110, 185, 125, 120, 105, 140, 155, 205, 205, 195, 150, 215, 225, 230, 222,
    // 0x30..0x3F
    208, 200, 196, 190, 186, 184, 182, 180, 178, 176, 198, 194, 165, 202, 166, 115,
    // 0x40..0x4F
    118, 162, 148, 160, 158, 168, 152, 146, 154, 164, 128, 134, 156, 150, 158, 160,
    // 0x50..0x5F
    152, 122, 162, 166, 168, 144, 136, 142, 132, 138, 124, 170, 145, 170, 112, 235,
    // 0x60..0x6F
    114, 245, 212, 232, 236, 252, 218, 206, 234, 244, 130, 174, 238, 226, 242, 246,
    // 0x70..0x7F
    224, 126, 248, 249, 250, 228, 192, 204, 142, 188, 126, 172, 148, 172, 116, 29,
    // 0x80..0x8F
    30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, // 0x90..0x9F
    46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, // 0xA0..0xAF
    62, 63, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, // 0xB0..0xBF
    78, 79, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, // 0xC0..0xCF
    94, 95, 96, 97, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108, 109,
    // 0xD0..0xDF
    110, 111, 112, 113, 114, 115, 116, 117, 118, 119, 120, 121, 122, 123, 124, 125,
    // 0xE0..0xEF
    126, 127, 128, 129, 130, 131, 132, 133, 134, 135, 136, 137, 138, 139, 140, 141,
    // 0xF0..0xFF
    142, 143, 144, 145, 146, 147, 148, 149, 150, 151, 152, 153, 154, 155, 156, 157,
];

/// Selects the rarest distinct-byte pair `(a, b)` with `a < b`, or single anchor
/// `(0, 0, false)` when every byte of `needle` is identical.
#[inline]
fn fold_byte(b: u8, fold: bool) -> u8 {
    if fold {
        b.to_ascii_lowercase()
    } else {
        b
    }
}

#[inline]
fn fold_anchor_mask(byte: u8) -> (usize, usize) {
    if byte.is_ascii_alphabetic() {
        (repeat_byte(0x20), repeat_byte(byte | 0x20))
    } else {
        (0, repeat_byte(byte))
    }
}

fn select_pair_with(needle: &[u8], fold: bool) -> (usize, usize, bool) {
    if needle.len() < 2 {
        return (0, 0, false);
    }
    let mut a = 0usize;
    let mut ra = BYTE_RANK[fold_byte(needle[0], fold) as usize];
    for (i, &byte) in needle.iter().enumerate().skip(1) {
        let r = BYTE_RANK[fold_byte(byte, fold) as usize];
        if r < ra {
            a = i;
            ra = r;
        }
    }
    let ba = fold_byte(needle[a], fold);
    let mut best_b: Option<(usize, u8)> = None;
    for (i, &byte) in needle.iter().enumerate() {
        let fb = fold_byte(byte, fold);
        if i == a || fb == ba {
            continue;
        }
        let r = BYTE_RANK[fb as usize];
        if best_b.is_none_or(|(_, br)| r < br) {
            best_b = Some((i, r));
        }
    }
    match best_b {
        Some((b, _)) if a < b => (a, b, true),
        Some((b, _)) => (b, a, true),
        None => (0, 0, false),
    }
}

#[inline]
fn select_pair(needle: &[u8]) -> (usize, usize, bool) {
    select_pair_with(needle, false)
}

/// Crochemore-Perrin maximal suffix under normal (`rev = false`) or reversed
/// (`rev = true`) byte order, optionally ASCII case-folded.
fn maximal_suffix(needle: &[u8], rev: bool, fold: bool) -> (usize, usize) {
    let n = needle.len();
    let mut ms: isize = -1;
    let mut j: isize = 0;
    let mut k: usize = 1;
    let mut p: usize = 1;
    while (j as usize) + k < n {
        let a = fold_byte(needle[(j as usize) + k], fold);
        let b = fold_byte(needle[(ms + k as isize) as usize], fold);
        let cmp = if rev { b.cmp(&a) } else { a.cmp(&b) };
        match cmp {
            core::cmp::Ordering::Less => {
                j += k as isize;
                k = 1;
                p = (j - ms) as usize;
            }
            core::cmp::Ordering::Equal => {
                if k != p {
                    k += 1;
                } else {
                    j += p as isize;
                    k = 1;
                }
            }
            core::cmp::Ordering::Greater => {
                ms = j;
                j = ms + 1;
                k = 1;
                p = 1;
            }
        }
    }
    ((ms + 1) as usize, p)
}

/// Pure safe-Rust Two-Way substring search (`O(N + M)` time, `O(1)` space),
/// optionally ASCII case-folded.
fn two_way_find(needle: &[u8], haystack: &[u8], fold: bool) -> Option<usize> {
    let n = needle.len();
    if n == 0 {
        return Some(0);
    }
    if n == 1 {
        return if fold {
            haystack
                .iter()
                .position(|b| b.eq_ignore_ascii_case(&needle[0]))
        } else {
            find_byte(needle[0], haystack)
        };
    }
    if haystack.len() < n {
        return None;
    }
    let max_start = haystack.len() - n;
    let (l1, p1) = maximal_suffix(needle, false, fold);
    let (l2, p2) = maximal_suffix(needle, true, fold);
    let (split, period) = if l1 >= l2 { (l1, p1) } else { (l2, p2) };
    let periodic = split + period <= n
        && if fold {
            needle[..split].eq_ignore_ascii_case(&needle[period..period + split])
        } else {
            needle[..split] == needle[period..period + split]
        };
    if periodic {
        let mut pos = 0usize;
        let mut memory = 0usize;
        while pos <= max_start {
            let mut i = split.max(memory);
            while i < n && fold_byte(needle[i], fold) == fold_byte(haystack[pos + i], fold) {
                i += 1;
            }
            if i < n {
                pos += i - split + 1;
                memory = 0;
                continue;
            }
            let mut j = split;
            while j > memory
                && fold_byte(needle[j - 1], fold) == fold_byte(haystack[pos + j - 1], fold)
            {
                j -= 1;
            }
            if j <= memory {
                return Some(pos);
            }
            pos += period;
            memory = n - period;
        }
    } else {
        let period = split.max(n - split) + 1;
        let mut pos = 0usize;
        while pos <= max_start {
            let mut i = split;
            while i < n && fold_byte(needle[i], fold) == fold_byte(haystack[pos + i], fold) {
                i += 1;
            }
            if i < n {
                pos += i - split + 1;
                continue;
            }
            let mut j = split;
            while j > 0 && fold_byte(needle[j - 1], fold) == fold_byte(haystack[pos + j - 1], fold)
            {
                j -= 1;
            }
            if j == 0 {
                return Some(pos);
            }
            pos += period;
        }
    }
    None
}

/// Owned literal finder with precomputed rare-byte anchor offsets.
pub struct OwnedFinder {
    needle: Box<[u8]>,
    a: usize,
    b: usize,
    ba: u8,
    bb: u8,
    two_anchors: bool,
}

impl OwnedFinder {
    pub fn new(needle: Box<[u8]>) -> Self {
        debug_assert!(!needle.is_empty());
        let (a, b, two_anchors) = select_pair(&needle);
        let (ba, bb) = (needle[a], needle[b]);
        Self {
            needle,
            a,
            b,
            ba,
            bb,
            two_anchors,
        }
    }

    #[inline]
    pub fn as_finder(&self) -> Finder<'_> {
        Finder {
            needle: &self.needle,
            a: self.a,
            b: self.b,
            ba: self.ba,
            bb: self.bb,
            two_anchors: self.two_anchors,
        }
    }
}

/// Reusable literal substring finder over raw bytes (rare-byte SWAR anchor +
/// Two-Way fallback for `O(N + M)` worst-case time).
pub struct Finder<'a> {
    needle: &'a [u8],
    a: usize,
    b: usize,
    ba: u8,
    bb: u8,
    two_anchors: bool,
}

impl<'a> Finder<'a> {
    #[inline]
    pub fn new(needle: &'a [u8]) -> Self {
        debug_assert!(!needle.is_empty());
        let (a, b, two_anchors) = select_pair(needle);
        Self {
            needle,
            a,
            b,
            ba: needle[a],
            bb: needle[b],
            two_anchors,
        }
    }

    #[inline]
    pub fn find(&self, haystack: &[u8]) -> Option<usize> {
        let n = self.needle.len();
        if n == 1 {
            return find_byte(self.ba, haystack);
        }
        if haystack.len() < n {
            return None;
        }
        let max_start = haystack.len() - n;
        let mask_a = repeat_byte(self.ba);
        let mask_b = repeat_byte(self.bb);
        let mut compared = 0usize;
        let max_compared = haystack.len().saturating_mul(4).max(256);
        let mut i = 0;
        while i + WORD_BYTES <= max_start + 1 {
            let wa = usize::from_ne_bytes(
                haystack[i + self.a..i + self.a + WORD_BYTES]
                    .try_into()
                    .unwrap(),
            );
            let mut hit = zero_byte_mask(wa ^ mask_a);
            if self.two_anchors && hit != 0 {
                let wb = usize::from_ne_bytes(
                    haystack[i + self.b..i + self.b + WORD_BYTES]
                        .try_into()
                        .unwrap(),
                );
                hit &= zero_byte_mask(wb ^ mask_b);
            }
            while hit != 0 {
                let pos = i + first_lane(hit);
                let slice = &haystack[pos..pos + n];
                match slice.iter().zip(self.needle).position(|(x, y)| x != y) {
                    None => return Some(pos),
                    Some(diff) => compared = compared.saturating_add(diff + 1),
                }
                if compared > max_compared {
                    return two_way_find(self.needle, &haystack[pos + 1..], false)
                        .map(|off| pos + 1 + off);
                }
                hit = clear_first_lane(hit);
            }
            i += WORD_BYTES;
        }
        (i..=max_start).find(|&pos| {
            haystack[pos + self.a] == self.ba
                && (!self.two_anchors || haystack[pos + self.b] == self.bb)
                && haystack[pos..pos + n] == *self.needle
        })
    }
}

/// Owned ASCII case-folding literal finder with precomputed rare-byte anchors.
pub struct OwnedFinderFold {
    needle: Box<[u8]>,
    a: usize,
    b: usize,
    ba: u8,
    bb: u8,
    two_anchors: bool,
}

impl OwnedFinderFold {
    pub fn new(needle: Box<[u8]>) -> Self {
        debug_assert!(!needle.is_empty());
        let (a, b, two_anchors) = select_pair_with(&needle, true);
        let (ba, bb) = (
            needle[a].to_ascii_lowercase(),
            needle[b].to_ascii_lowercase(),
        );
        Self {
            needle,
            a,
            b,
            ba,
            bb,
            two_anchors,
        }
    }

    #[inline]
    pub fn as_finder(&self) -> FinderFold<'_> {
        FinderFold {
            needle: &self.needle,
            a: self.a,
            b: self.b,
            ba: self.ba,
            bb: self.bb,
            two_anchors: self.two_anchors,
        }
    }
}

/// Zero-allocation ASCII case-folding literal finder over raw bytes.
pub struct FinderFold<'a> {
    needle: &'a [u8],
    a: usize,
    b: usize,
    ba: u8,
    bb: u8,
    two_anchors: bool,
}

impl<'a> FinderFold<'a> {
    #[inline]
    pub fn new(needle: &'a [u8]) -> Self {
        debug_assert!(!needle.is_empty());
        let (a, b, two_anchors) = select_pair_with(needle, true);
        Self {
            needle,
            a,
            b,
            ba: needle[a].to_ascii_lowercase(),
            bb: needle[b].to_ascii_lowercase(),
            two_anchors,
        }
    }

    #[inline]
    pub fn find(&self, haystack: &[u8]) -> Option<usize> {
        let n = self.needle.len();
        if n == 1 {
            let (or_a, mask_a) = fold_anchor_mask(self.ba);
            let mut i = 0;
            while i + WORD_BYTES <= haystack.len() {
                let word = usize::from_ne_bytes(haystack[i..i + WORD_BYTES].try_into().unwrap());
                let hit = zero_byte_mask((word | or_a) ^ mask_a);
                if hit != 0 {
                    return Some(i + first_lane(hit));
                }
                i += WORD_BYTES;
            }
            return haystack[i..]
                .iter()
                .position(|b| b.eq_ignore_ascii_case(&self.ba))
                .map(|off| i + off);
        }
        if haystack.len() < n {
            return None;
        }
        let max_start = haystack.len() - n;
        let (or_a, mask_a) = fold_anchor_mask(self.ba);
        let (or_b, mask_b) = fold_anchor_mask(self.bb);
        let mut compared = 0usize;
        let max_compared = haystack.len().saturating_mul(4).max(256);
        let mut i = 0;
        while i + WORD_BYTES <= max_start + 1 {
            let wa = usize::from_ne_bytes(
                haystack[i + self.a..i + self.a + WORD_BYTES]
                    .try_into()
                    .unwrap(),
            );
            let mut hit = zero_byte_mask((wa | or_a) ^ mask_a);
            if self.two_anchors && hit != 0 {
                let wb = usize::from_ne_bytes(
                    haystack[i + self.b..i + self.b + WORD_BYTES]
                        .try_into()
                        .unwrap(),
                );
                hit &= zero_byte_mask((wb | or_b) ^ mask_b);
            }
            while hit != 0 {
                let pos = i + first_lane(hit);
                let slice = &haystack[pos..pos + n];
                match slice
                    .iter()
                    .zip(self.needle)
                    .position(|(x, y)| !x.eq_ignore_ascii_case(y))
                {
                    None => return Some(pos),
                    Some(diff) => compared = compared.saturating_add(diff + 1),
                }
                if compared > max_compared {
                    return two_way_find(self.needle, &haystack[pos + 1..], true)
                        .map(|off| pos + 1 + off);
                }
                hit = clear_first_lane(hit);
            }
            i += WORD_BYTES;
        }
        (i..=max_start).find(|&pos| haystack[pos..pos + n].eq_ignore_ascii_case(self.needle))
    }
}

/// Either an exact or an ASCII case-folding literal finder.
pub enum AnyFinder<'a> {
    Exact(Finder<'a>),
    Fold(FinderFold<'a>),
}

impl<'a> AnyFinder<'a> {
    #[inline]
    pub fn new(needle: &'a [u8], fold: bool) -> Self {
        if fold {
            Self::Fold(FinderFold::new(needle))
        } else {
            Self::Exact(Finder::new(needle))
        }
    }

    #[inline]
    pub fn find(&self, haystack: &[u8]) -> Option<usize> {
        match self {
            Self::Exact(finder) => finder.find(haystack),
            Self::Fold(finder) => finder.find(haystack),
        }
    }
}
