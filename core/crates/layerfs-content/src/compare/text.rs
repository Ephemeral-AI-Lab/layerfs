//! Line difference of two bounded texts, reused by file diffs, merge and blame.
//!
//! Lines are the `\n`-separated pieces of the text, so a trailing newline
//! yields a final empty line, exactly as the SDK simulator splits them. The
//! difference is a longest common subsequence with removals before additions
//! on ties. Its table is bounded by [`MAXIMUM_DIFF_CELLS`]: a larger input keeps
//! its common prefix and suffix and, if the middle still exceeds the bound,
//! matches the lines that occur once on each side in order (#517). The gaps
//! between them are compared alone while their tables together stay within
//! the bound; a gap past it is one removed-then-added block. No table grows
//! past the bound, and the matching holds one entry per distinct line.

use std::collections::HashMap;
use std::ops::Range;

/// The most cells a table compares lines in directly; a larger table
/// compares the lines' numbers (#1265).
const NUMBERED_CELLS: usize = 1 << 12;

/// In a line's anchor count ([`unique_anchors_compact`]): a side does not
/// hold the line, and holds it more than once.
const ABSENT: u32 = u32::MAX;
const DUPLICATE: u32 = u32::MAX - 1;

/// A line that [`match_lines_compact`] matched to no line of the other text:
/// the index of no line of a text under `u32::MAX` bytes.
pub(crate) const UNMATCHED: u32 = u32::MAX;

/// Largest file, in bytes, that is compared or merged line by line.
pub const MAXIMUM_TEXT_BYTES: u64 = 1 << 20;
/// Largest `(lines + 1) * (lines + 1)` table one difference may hold.
pub const MAXIMUM_DIFF_CELLS: usize = 1 << 20;
/// Largest file, in bytes, that a merge before the publication lane merges
/// line by line (#1265). The lane keeps [`MAXIMUM_TEXT_BYTES`], so its hold
/// does not grow with a file's size. A conflict across the whole file holds
/// the three sides, both sides again in its hunk and both in the merged
/// text, so this bound keeps that merge within the costliest one before
/// #1265 (`merge_text_cost`).
pub const MAXIMUM_MERGE_TEXT_BYTES: u64 = 8 << 20;
/// Most lines a side past [`MAXIMUM_TEXT_BYTES`] may hold for that merge; a
/// side within it merges at any line count, as before #1265. The merge's
/// memory has a part per byte and a larger part per line, so with the byte
/// bound this keeps every merge within the costliest one before #1265
/// (`merge_text_cost`). 8 MiB of 32-byte lines fits.
pub const MAXIMUM_MERGE_TEXT_LINES: usize = (1 << 18) + 1;

/// One line of a difference.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LineOp {
    /// Present on both sides.
    Same,
    /// Only on the left.
    Removed,
    /// Only on the right.
    Added,
}

/// One line with its operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiffLine {
    /// Operation.
    pub op: LineOp,
    /// Line text without its newline.
    pub text: String,
}

/// The bytes as text: valid UTF-8 with no NUL byte, else `None` (binary).
pub fn as_text(bytes: &[u8]) -> Option<&str> {
    if bytes.contains(&0) {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

/// Splits like the simulator: every `\n` ends a line, the rest is the last.
/// The vector is sized to the lines before the first is split.
pub fn lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::with_capacity(1 + newlines(text));
    lines.extend(text.split('\n'));
    lines
}

/// The newlines of `text`, counted a block at a time: a block's count fits a
/// byte, so many bytes are compared at once.
fn newlines(text: &str) -> usize {
    let blocks = text.as_bytes().chunks(u8::MAX as usize);
    blocks
        .map(|block| usize::from(block.iter().map(|&b| u8::from(b == b'\n')).sum::<u8>()))
        .sum()
}

/// The lines of a text under `u32::MAX` bytes, each at its byte offset: 4
/// bytes a line where [`lines`] holds 16, and no line split until asked.
pub(crate) struct LineIndex<'a> {
    text: &'a str,
    starts: Vec<u32>,
}

impl<'a> LineIndex<'a> {
    /// `None` for a text of `u32::MAX` bytes or more.
    pub(crate) fn new(text: &'a str) -> Option<Self> {
        if text.len() >= u32::MAX as usize {
            return None;
        }
        let mut starts = Vec::with_capacity(1 + newlines(text));
        starts.push(0);
        starts.extend(text.match_indices('\n').map(|(at, _)| at as u32 + 1));
        Some(Self { text, starts })
    }

    pub(crate) fn len(&self) -> usize {
        self.starts.len()
    }

    /// Line `index`, without its newline.
    pub(crate) fn get(&self, index: usize) -> &'a str {
        self.range_str(index..index + 1)
    }

    /// Lines `range`, joined by their newlines; the last keeps none.
    pub(crate) fn range_str(&self, range: Range<usize>) -> &'a str {
        if range.is_empty() {
            return "";
        }
        &self.text[self.bounds(range)]
    }

    /// The bytes [`Self::range_str`] answers for a range of some lines.
    fn bounds(&self, range: Range<usize>) -> Range<usize> {
        let end = self
            .starts
            .get(range.end)
            .map_or(self.text.len(), |&next| next as usize - 1);
        self.starts[range.start] as usize..end
    }

    /// Whether lines `a` here are lines `b` of `other`, one for one: neither
    /// range holds a newline but between its lines, so equal texts are equal
    /// lines.
    pub(crate) fn slice_eq(&self, a: Range<usize>, other: &Self, b: Range<usize>) -> bool {
        a.len() == b.len() && (a.is_empty() || self.range_str(a) == other.range_str(b))
    }

    fn as_slice(&self) -> LineSlice<'a, '_> {
        LineSlice {
            index: self,
            start: 0,
            end: self.len(),
        }
    }
}

/// A window of the lines of a [`LineIndex`].
#[derive(Clone, Copy)]
pub(crate) struct LineSlice<'a, 'i> {
    index: &'i LineIndex<'a>,
    start: usize,
    end: usize,
}

/// The lines a difference walks: split lines, or a window of a [`LineIndex`].
pub(crate) trait LineSeq<'a>: Copy {
    fn len(self) -> usize;
    fn is_empty(self) -> bool {
        self.len() == 0
    }
    /// Line `index`.
    fn get(self, index: usize) -> &'a str;
    /// Whether line `index` is line `at` of `other`.
    fn same(self, index: usize, other: Self, at: usize) -> bool {
        self.get(index) == other.get(at)
    }
    /// Lines `range`.
    fn slice(self, range: Range<usize>) -> Self;
    /// `read` over the lines split: for a small table, which compares each of
    /// them many times.
    fn split<R>(self, read: impl FnOnce(&[&'a str]) -> R) -> R;
}

impl<'a> LineSeq<'a> for &'_ [&'a str] {
    fn len(self) -> usize {
        self[..].len()
    }

    fn get(self, index: usize) -> &'a str {
        self[index]
    }

    fn slice(self, range: Range<usize>) -> Self {
        &self[range]
    }

    fn split<R>(self, read: impl FnOnce(&[&'a str]) -> R) -> R {
        read(self)
    }
}

impl<'a> LineSeq<'a> for LineSlice<'a, '_> {
    fn len(self) -> usize {
        self.end - self.start
    }

    fn get(self, index: usize) -> &'a str {
        self.index.get(self.start + index)
    }

    fn same(self, index: usize, other: Self, at: usize) -> bool {
        // As bytes: a line starts and ends between characters.
        let bytes = |side: Self, at: usize| {
            let at = side.start + at;
            &side.index.text.as_bytes()[side.index.bounds(at..at + 1)]
        };
        bytes(self, index) == bytes(other, at)
    }

    fn slice(self, range: Range<usize>) -> Self {
        LineSlice {
            index: self.index,
            start: self.start + range.start,
            end: self.start + range.end,
        }
    }

    fn split<R>(self, read: impl FnOnce(&[&'a str]) -> R) -> R {
        read(&(0..self.len()).map(|at| self.get(at)).collect::<Vec<_>>())
    }
}

/// Line difference from `left` to `right`.
pub fn line_diff(left: &str, right: &str) -> Vec<DiffLine> {
    diff_lines(&lines(left), &lines(right))
}

/// Line difference of two already split texts.
pub fn diff_lines(x: &[&str], y: &[&str]) -> Vec<DiffLine> {
    let (mut i, mut j) = (0, 0);
    let mut ops = Vec::with_capacity(x.len().max(y.len()));
    diff_into(x, y, &mut ops);
    ops.into_iter()
        .map(|op| {
            let text = match op {
                LineOp::Same | LineOp::Removed => x[i],
                LineOp::Added => y[j],
            };
            i += usize::from(op != LineOp::Added);
            j += usize::from(op != LineOp::Removed);
            line(op, text)
        })
        .collect()
}

/// The operations of [`diff_lines`], written to `out` as they are decided: a
/// merge matches its inputs' lines without holding their operations (#1265).
/// The flag reports whether every two-sided gap fit the shared table budget.
pub(crate) fn diff_into<'a, S: LineSeq<'a>>(x: S, y: S, out: &mut impl OpSink) -> bool {
    if cells(x.len(), y.len()) <= MAXIMUM_DIFF_CELLS {
        table_diff(x, y, out);
        return true;
    }
    let mut budget = MAXIMUM_DIFF_CELLS;
    trimmed_diff(x, y, &mut budget, true, out)
}

/// What a difference's operations are written to, each run of equal
/// operations at once.
pub(crate) trait OpSink {
    /// Writes `op` for the next `count` lines.
    fn push(&mut self, op: LineOp, count: usize);
    /// Makes room for `count` more operations.
    fn reserve(&mut self, _count: usize) {}
}

impl OpSink for Vec<LineOp> {
    fn push(&mut self, op: LineOp, count: usize) {
        if count == 1 {
            Vec::push(self, op);
        } else {
            self.resize(self.len() + count, op);
        }
    }

    fn reserve(&mut self, count: usize) {
        Vec::reserve(self, count);
    }
}

/// Each line as a number, equal lines the same number: a table compares
/// the numbers, so it costs one hash of each of its lines plus its cells,
/// however long the lines are. Comparing the lines themselves, a table of
/// 2^20 cells over lines of 8 KiB would read 8 GiB (#1265). A numbered
/// table holds at most 2^20 cells, so fewer than 2^21 numbers.
fn numbered<'a, S: LineSeq<'a>>(x: S, y: S) -> (Vec<u32>, Vec<u32>) {
    let mut numbers: HashMap<&'a str, u32> = HashMap::new();
    let mut number = |text: &'a str| {
        let next = numbers.len() as u32;
        *numbers.entry(text).or_insert(next)
    };
    let x = (0..x.len()).map(|i| number(x.get(i))).collect();
    let y = (0..y.len()).map(|j| number(y.get(j))).collect();
    (x, y)
}

fn cells(m: usize, n: usize) -> usize {
    (m + 1).saturating_mul(n + 1)
}

fn line(op: LineOp, text: &str) -> DiffLine {
    DiffLine {
        op,
        text: text.to_owned(),
    }
}

/// Keeps the common prefix and suffix and compares the middle with one table
/// while `budget` holds its cells; past it, with `anchor`, between unique
/// lines, else as one removed-then-added block. A middle with one empty side
/// is that block exactly and spends nothing.
fn trimmed_diff<'a, S: LineSeq<'a>>(
    x: S,
    y: S,
    budget: &mut usize,
    anchor: bool,
    out: &mut impl OpSink,
) -> bool {
    let prefix = (0..x.len().min(y.len()))
        .take_while(|&i| x.same(i, y, i))
        .count();
    let suffix = (prefix..x.len())
        .rev()
        .zip((prefix..y.len()).rev())
        .take_while(|&(i, j)| x.same(i, y, j))
        .count();
    let (mx, my) = (
        x.slice(prefix..x.len() - suffix),
        y.slice(prefix..y.len() - suffix),
    );
    out.push(LineOp::Same, prefix);
    let both = !mx.is_empty() && !my.is_empty();
    let need = cells(mx.len(), my.len());
    let exact = if both && need <= *budget {
        *budget -= need;
        table_diff(mx, my, out);
        true
    } else if both && anchor {
        anchored_diff(mx, my, budget, out)
    } else {
        out.push(LineOp::Removed, mx.len());
        out.push(LineOp::Added, my.len());
        !both
    };
    out.push(LineOp::Same, suffix);
    exact
}

/// A middle too large for one table: the lines that occur once on each side
/// and keep their order are matched, and each gap between them is compared
/// alone.
fn anchored_diff<'a, S: LineSeq<'a>>(
    x: S,
    y: S,
    budget: &mut usize,
    out: &mut impl OpSink,
) -> bool {
    let mut exact = true;
    let (mut i, mut j) = (0, 0);
    for (ai, aj) in unique_anchors(x, y).into_iter().chain([(x.len(), y.len())]) {
        // A coarse gap must not short-circuit the operations for later gaps.
        exact &= trimmed_diff(x.slice(i..ai), y.slice(j..aj), budget, false, out);
        if ai < x.len() {
            out.push(LineOp::Same, 1);
        }
        (i, j) = (ai + 1, aj + 1);
    }
    exact
}

/// Pairs `(i, j)` with `x[i] == y[j]` where the line occurs once in each
/// side: the longest run increasing on both sides (patience sorting).
fn unique_anchors<'a, S: LineSeq<'a>>(x: S, y: S) -> Anchors {
    if x.len().max(y.len()) < DUPLICATE as usize {
        Anchors::Compact(unique_anchors_compact(x, y))
    } else {
        Anchors::Wide(unique_anchors_wide(x, y))
    }
}

/// The pairs of [`unique_anchors`]: 8 bytes a pair for a text of fewer than
/// `DUPLICATE` lines, 16 for any longer one.
enum Anchors {
    Compact(Vec<(u32, u32)>),
    Wide(Vec<(usize, usize)>),
}

impl IntoIterator for Anchors {
    type Item = (usize, usize);
    type IntoIter = AnchorIter;

    fn into_iter(self) -> AnchorIter {
        match self {
            Self::Compact(pairs) => AnchorIter::Compact(pairs.into_iter()),
            Self::Wide(pairs) => AnchorIter::Wide(pairs.into_iter()),
        }
    }
}

enum AnchorIter {
    Compact(std::vec::IntoIter<(u32, u32)>),
    Wide(std::vec::IntoIter<(usize, usize)>),
}

impl Iterator for AnchorIter {
    type Item = (usize, usize);

    fn next(&mut self) -> Option<(usize, usize)> {
        match self {
            Self::Compact(pairs) => pairs.next().map(|(a, b)| (a as usize, b as usize)),
            Self::Wide(pairs) => pairs.next(),
        }
    }
}

fn unique_anchors_compact<'a, S: LineSeq<'a>>(x: S, y: S) -> Vec<(u32, u32)> {
    let mut seen: HashMap<&'a str, [u32; 2]> = HashMap::new();
    for (side, texts) in [(0, x), (1, y)] {
        for at in 0..texts.len() {
            let slot = &mut seen.entry(texts.get(at)).or_insert([ABSENT; 2])[side];
            *slot = if *slot == ABSENT {
                at as u32
            } else {
                DUPLICATE
            };
        }
    }
    let mut pairs: Vec<(u32, u32)> = seen
        .iter()
        .filter_map(|(_, [a, b])| (*a < DUPLICATE && *b < DUPLICATE).then_some((*a, *b)))
        .collect();
    drop(seen);
    pairs.sort_unstable();
    // `ends[k]` is the pair ending the run of length `k + 1` with the
    // smallest right index; `before` links each pair to its predecessor.
    let mut ends: Vec<u32> = Vec::new();
    let mut before = vec![u32::MAX; pairs.len()];
    for (at, &(_, j)) in pairs.iter().enumerate() {
        let k = ends.partition_point(|&e| pairs[e as usize].1 < j);
        before[at] = k.checked_sub(1).map_or(u32::MAX, |k| ends[k]);
        if k == ends.len() {
            ends.push(at as u32);
        } else {
            ends[k] = at as u32;
        }
    }
    let mut run = Vec::with_capacity(ends.len());
    let mut at = ends.last().copied();
    while let Some(e) = at {
        run.push(pairs[e as usize]);
        at = (before[e as usize] != u32::MAX).then_some(before[e as usize]);
    }
    run.reverse();
    run
}

fn unique_anchors_wide<'a, S: LineSeq<'a>>(x: S, y: S) -> Vec<(usize, usize)> {
    let mut seen: HashMap<&'a str, [(u32, usize); 2]> = HashMap::new();
    for (side, texts) in [(0, x), (1, y)] {
        for at in 0..texts.len() {
            let slot = &mut seen.entry(texts.get(at)).or_insert([(0, 0); 2])[side];
            *slot = (slot.0.saturating_add(1), at);
        }
    }
    let mut pairs: Vec<(usize, usize)> = seen
        .into_values()
        .filter(|[a, b]| a.0 == 1 && b.0 == 1)
        .map(|[a, b]| (a.1, b.1))
        .collect();
    pairs.sort_unstable();
    // `ends[k]` is the pair ending the run of length `k + 1` with the
    // smallest right index; `before` links each pair to its predecessor.
    let mut ends: Vec<usize> = Vec::new();
    let mut before = vec![None; pairs.len()];
    for (at, &(_, j)) in pairs.iter().enumerate() {
        let k = ends.partition_point(|&e| pairs[e].1 < j);
        before[at] = k.checked_sub(1).map(|k| ends[k]);
        if k == ends.len() {
            ends.push(at);
        } else {
            ends[k] = at;
        }
    }
    let mut run = Vec::with_capacity(ends.len());
    let mut at = ends.last().copied();
    while let Some(e) = at {
        run.push(pairs[e]);
        at = before[e];
    }
    run.reverse();
    run
}

/// Whether [`diff_lines`] avoids a coarse fallback, without building any tables.
/// Use [`match_lines_with_exactness`] when the line mapping is also needed.
pub fn diff_exact(x: &[&str], y: &[&str]) -> bool {
    if cells(x.len(), y.len()) <= MAXIMUM_DIFF_CELLS {
        return true;
    }
    let mut budget = MAXIMUM_DIFF_CELLS;
    trimmed_exact(x, y, &mut budget, true)
}

/// The exactness of [`trimmed_diff`]'s decision, without building the diff.
fn trimmed_exact(x: &[&str], y: &[&str], budget: &mut usize, anchor: bool) -> bool {
    let prefix = x.iter().zip(y).take_while(|(a, b)| a == b).count();
    let suffix = x[prefix..]
        .iter()
        .rev()
        .zip(y[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (mx, my) = (&x[prefix..x.len() - suffix], &y[prefix..y.len() - suffix]);
    let both = !mx.is_empty() && !my.is_empty();
    let need = cells(mx.len(), my.len());
    if both && need <= *budget {
        *budget -= need;
        return true;
    }
    if both && anchor {
        anchored_exact(mx, my, budget)
    } else {
        !both
    }
}

/// The exactness of [`anchored_diff`]'s gaps, sharing one table budget.
fn anchored_exact(x: &[&str], y: &[&str], budget: &mut usize) -> bool {
    let (mut i, mut j) = (0, 0);
    for (ai, aj) in unique_anchors(x, y).into_iter().chain([(x.len(), y.len())]) {
        if !trimmed_exact(&x[i..ai], &y[j..aj], budget, false) {
            return false;
        }
        (i, j) = (ai + 1, aj + 1);
    }
    true
}

/// [`table_ops`] over the lines, or over their numbers ([`numbered`]) past
/// [`NUMBERED_CELLS`]. A smaller table has a side of at most 63 lines, so
/// each line of its other side is compared at most 64 times: the small
/// tables of one diff together compare at most 64 times the bytes of its
/// two inputs, as one table of 1 MiB lines could before #1265, and no map
/// is built for each. Its lines, fewer than 2^12 a side, are split once:
/// finding both in their index for every cell doubled the time of a merge
/// of 60 lines.
fn table_diff<'a, S: LineSeq<'a>>(x: S, y: S, out: &mut impl OpSink) {
    if cells(x.len(), y.len()) <= NUMBERED_CELLS {
        x.split(|x| y.split(|y| table_ops(x, y, out)));
    } else {
        let (x, y) = numbered(x, y);
        table_ops(&x, &y, out);
    }
}

/// The simulator's longest-common-subsequence walk, line for line.
fn table_ops<T: Eq>(x: &[T], y: &[T], out: &mut impl OpSink) {
    let (m, n) = (x.len(), y.len());
    let width = n + 1;
    let mut table = vec![0u32; (m + 1) * width];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            table[i * width + j] = if x[i] == y[j] {
                table[(i + 1) * width + j + 1] + 1
            } else {
                table[(i + 1) * width + j].max(table[i * width + j + 1])
            };
        }
    }
    out.reserve(m + n);
    let (mut i, mut j) = (0, 0);
    while i < m && j < n {
        if x[i] == y[j] {
            out.push(LineOp::Same, 1);
            i += 1;
            j += 1;
        } else if table[(i + 1) * width + j] >= table[i * width + j + 1] {
            out.push(LineOp::Removed, 1);
            i += 1;
        } else {
            out.push(LineOp::Added, 1);
            j += 1;
        }
    }
    out.push(LineOp::Removed, m - i);
    out.push(LineOp::Added, n - j);
}

/// For each line of `a`, the index of its matching line of `b`.
pub fn match_lines(a: &[&str], b: &[&str]) -> Vec<Option<usize>> {
    match_lines_with_exactness(a, b).0
}

/// Return [`match_lines`] and [`diff_exact`] from one traversal of the gaps.
/// A pure insertion or deletion is exact even when the table budget is spent.
pub fn match_lines_with_exactness(a: &[&str], b: &[&str]) -> (Vec<Option<usize>>, bool) {
    let mut matched = vec![None; a.len()];
    let mut sink = MatchSink {
        matched: &mut matched,
        i: 0,
        j: 0,
    };
    let exact = diff_into(a, b, &mut sink);
    (matched, exact)
}

/// [`match_lines_with_exactness`] over two indexed texts: 4 bytes a line,
/// [`UNMATCHED`] where it holds `None`.
pub(crate) fn match_lines_compact(a: &LineIndex<'_>, b: &LineIndex<'_>) -> Vec<u32> {
    let mut matched = vec![UNMATCHED; a.len()];
    diff_into(
        a.as_slice(),
        b.as_slice(),
        &mut CompactMatchSink {
            matched: &mut matched,
            i: 0,
            j: 0,
        },
    );
    matched
}

/// [`match_lines_with_exactness`]' mapping, filled as the difference walks.
struct MatchSink<'m> {
    matched: &'m mut [Option<usize>],
    i: usize,
    j: usize,
}

impl OpSink for MatchSink<'_> {
    fn push(&mut self, op: LineOp, count: usize) {
        match op {
            LineOp::Same => {
                for _ in 0..count {
                    self.matched[self.i] = Some(self.j);
                    (self.i, self.j) = (self.i + 1, self.j + 1);
                }
            }
            LineOp::Removed => self.i += count,
            LineOp::Added => self.j += count,
        }
    }
}

/// [`match_lines_compact`]' mapping, filled as the difference walks.
struct CompactMatchSink<'m> {
    matched: &'m mut [u32],
    i: usize,
    j: usize,
}

impl OpSink for CompactMatchSink<'_> {
    fn push(&mut self, op: LineOp, count: usize) {
        match op {
            LineOp::Same => {
                for _ in 0..count {
                    self.matched[self.i] = self.j as u32;
                    (self.i, self.j) = (self.i + 1, self.j + 1);
                }
            }
            LineOp::Removed => self.i += count,
            LineOp::Added => self.j += count,
        }
    }
}
