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

/// The most cells a table compares lines in directly; a larger table
/// compares the lines' numbers (#1265).
const NUMBERED_CELLS: usize = 1 << 12;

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
pub fn lines(text: &str) -> Vec<&str> {
    text.split('\n').collect()
}

/// Line difference from `left` to `right`.
pub fn line_diff(left: &str, right: &str) -> Vec<DiffLine> {
    diff_lines(&lines(left), &lines(right))
}

/// Line difference of two already split texts.
pub fn diff_lines(x: &[&str], y: &[&str]) -> Vec<DiffLine> {
    let (mut i, mut j) = (0, 0);
    let (ops, _) = diff_ops(x, y);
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

/// The operations of [`diff_lines`], one a line, without the lines' text: a
/// merge matches its inputs' lines without copying them (#1265).
/// The flag reports whether every two-sided gap fit the shared table budget.
fn diff_ops(x: &[&str], y: &[&str]) -> (Vec<LineOp>, bool) {
    if cells(x.len(), y.len()) <= MAXIMUM_DIFF_CELLS {
        return (table_diff(x, y), true);
    }
    let mut out = Vec::with_capacity(x.len().max(y.len()));
    let mut budget = MAXIMUM_DIFF_CELLS;
    let exact = trimmed_diff(x, y, &mut budget, true, &mut out);
    (out, exact)
}

/// Each line as a number, equal lines the same number: a table compares
/// the numbers, so it costs one hash of each of its lines plus its cells,
/// however long the lines are. Comparing the lines themselves, a table of
/// 2^20 cells over lines of 8 KiB would read 8 GiB (#1265).
fn numbered<'a>(x: &[&'a str], y: &[&'a str]) -> (Vec<usize>, Vec<usize>) {
    let mut numbers: HashMap<&'a str, usize> = HashMap::new();
    let mut number = |text: &&'a str| {
        let next = numbers.len();
        *numbers.entry(*text).or_insert(next)
    };
    let x = x.iter().map(&mut number).collect();
    let y = y.iter().map(&mut number).collect();
    (x, y)
}

fn repeat(out: &mut Vec<LineOp>, op: LineOp, count: usize) {
    out.resize(out.len() + count, op);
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
fn trimmed_diff(
    x: &[&str],
    y: &[&str],
    budget: &mut usize,
    anchor: bool,
    out: &mut Vec<LineOp>,
) -> bool {
    let prefix = x.iter().zip(y).take_while(|(a, b)| a == b).count();
    let suffix = x[prefix..]
        .iter()
        .rev()
        .zip(y[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (mx, my) = (&x[prefix..x.len() - suffix], &y[prefix..y.len() - suffix]);
    repeat(out, LineOp::Same, prefix);
    let both = !mx.is_empty() && !my.is_empty();
    let need = cells(mx.len(), my.len());
    let exact = if both && need <= *budget {
        *budget -= need;
        out.extend(table_diff(mx, my));
        true
    } else if both && anchor {
        anchored_diff(mx, my, budget, out)
    } else {
        repeat(out, LineOp::Removed, mx.len());
        repeat(out, LineOp::Added, my.len());
        !both
    };
    repeat(out, LineOp::Same, suffix);
    exact
}

/// A middle too large for one table: the lines that occur once on each side
/// and keep their order are matched, and each gap between them is compared
/// alone.
fn anchored_diff(x: &[&str], y: &[&str], budget: &mut usize, out: &mut Vec<LineOp>) -> bool {
    let mut exact = true;
    let (mut i, mut j) = (0, 0);
    for (ai, aj) in unique_anchors(x, y).into_iter().chain([(x.len(), y.len())]) {
        // A coarse gap must not short-circuit the operations for later gaps.
        exact &= trimmed_diff(&x[i..ai], &y[j..aj], budget, false, out);
        if ai < x.len() {
            out.push(LineOp::Same);
        }
        (i, j) = (ai + 1, aj + 1);
    }
    exact
}

/// Pairs `(i, j)` with `x[i] == y[j]` where the line occurs once in each
/// side: the longest run increasing on both sides (patience sorting).
fn unique_anchors(x: &[&str], y: &[&str]) -> Vec<(usize, usize)> {
    let mut seen: HashMap<&str, [(u32, usize); 2]> = HashMap::new();
    for (side, texts) in [x, y].into_iter().enumerate() {
        for (at, &text) in texts.iter().enumerate() {
            let slot = &mut seen.entry(text).or_insert([(0, 0); 2])[side];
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
/// is built for each.
fn table_diff(x: &[&str], y: &[&str]) -> Vec<LineOp> {
    if cells(x.len(), y.len()) <= NUMBERED_CELLS {
        return table_ops(x, y);
    }
    let (x, y) = numbered(x, y);
    table_ops(&x, &y)
}

/// The simulator's longest-common-subsequence walk, line for line.
fn table_ops<T: Eq>(x: &[T], y: &[T]) -> Vec<LineOp> {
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
    let mut out = Vec::with_capacity(m + n);
    let (mut i, mut j) = (0, 0);
    while i < m && j < n {
        if x[i] == y[j] {
            out.push(LineOp::Same);
            i += 1;
            j += 1;
        } else if table[(i + 1) * width + j] >= table[i * width + j + 1] {
            out.push(LineOp::Removed);
            i += 1;
        } else {
            out.push(LineOp::Added);
            j += 1;
        }
    }
    repeat(&mut out, LineOp::Removed, m - i);
    repeat(&mut out, LineOp::Added, n - j);
    out
}

/// For each line of `a`, the index of its matching line of `b`.
pub fn match_lines(a: &[&str], b: &[&str]) -> Vec<Option<usize>> {
    match_lines_with_exactness(a, b).0
}

/// Return [`match_lines`] and [`diff_exact`] from one traversal of the gaps.
/// A pure insertion or deletion is exact even when the table budget is spent.
pub fn match_lines_with_exactness(a: &[&str], b: &[&str]) -> (Vec<Option<usize>>, bool) {
    let mut matched = vec![None; a.len()];
    let (mut i, mut j) = (0, 0);
    let (ops, exact) = diff_ops(a, b);
    for op in ops {
        match op {
            LineOp::Same => {
                matched[i] = Some(j);
                i += 1;
                j += 1;
            }
            LineOp::Removed => i += 1,
            LineOp::Added => j += 1,
        }
    }
    (matched, exact)
}
