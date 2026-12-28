//! #1265: what a line merge costs at its bounds. A counting allocator
//! measures the peak heap from building the three inputs (the bytes the
//! merge reads) to the merged text, for the shapes that cost the most:
//! long lines filling the byte bound, empty lines filling the line bound,
//! short distinct lines with edits spread through the file (the matching
//! holds one entry per line), and repeated lines with spread edits (no line
//! is unique, so the whole middle is one conflict and its lines are copied
//! into the hunk). A side merges line by line in one of two regimes: within
//! 1 MiB at any line count, or within the merge's byte bound and line
//! bound; each shape is measured in both, and the costliest must stay
//! within [`CEILING`]: the costliest merge before #1265.
//!
//! The inputs grow as a read grows its buffer, by doubling, so their slack
//! is counted.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use layerfs_content::compare::text::{
    MAXIMUM_MERGE_TEXT_BYTES, MAXIMUM_MERGE_TEXT_LINES, MAXIMUM_TEXT_BYTES,
};
use layerfs_content::merge::merge3;

/// Most heap one merge at the bounds may hold at once: the costliest shape
/// before #1265 (1 MiB of empty lines) held 180 MiB on `main`, measured
/// with this test's shapes and the bounds defined in the test (debug at
/// `b3762ec3`, release at `729b53a9`).
const CEILING: usize = 180 << 20;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct Counting;
#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn grew(size: usize) {
    let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            grew(layout.size());
        }
        pointer
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            grew(layout.size());
        }
        pointer
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let moved = unsafe { System.realloc(pointer, layout, size) };
        if !moved.is_null() {
            // Old and new blocks may both be live while the bytes move.
            grew(size);
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        moved
    }
}

/// Base, ours and theirs of one shape within `bytes` and `lines` a side.
type Shape = fn(usize, usize) -> [String; 3];

/// The issue's shape: 64-byte lines; ours changes the first, theirs the last.
fn long_lines(bytes: usize, lines: usize) -> [String; 3] {
    let count = (bytes / 64).min(lines - 1);
    let line = |n: usize, word: &str| format!("{word} {n:06} {n:051}\n");
    let side = |changed: usize| -> String {
        (1..=count)
            .map(|n| line(n, if n == changed { "LINE" } else { "line" }))
            .collect()
    };
    [side(0), side(1), side(count)]
}

/// Only newlines, as many as a side may hold; each side adds one line.
fn empty_lines(bytes: usize, lines: usize) -> [String; 3] {
    let base = "\n".repeat(bytes.min(lines) - 1);
    let (ours, theirs) = (format!("a{base}"), format!("{base}b"));
    [base, ours, theirs]
}

/// As many lines as a side may hold, at least 8 bytes each, filling the
/// bytes: the line count and the width of each.
fn fill(bytes: usize, lines: usize) -> (usize, usize) {
    let count = (bytes / 8).min(lines - 1);
    (count, bytes / count)
}

/// Distinct lines; each side changes every 1,000th line, at different
/// lines, so nothing trims and the matching holds every line.
fn distinct_spread(bytes: usize, lines: usize) -> [String; 3] {
    let (count, width) = fill(bytes, lines);
    let side = |offset: usize| -> String {
        (0..count)
            .map(|n| match offset {
                _ if offset > 0 && n % 1000 == offset => format!("{n:0w$}x\n", w = width - 2),
                _ => format!("{n:0w$}\n", w = width - 1),
            })
            .collect()
    };
    [side(0), side(1), side(500)]
}

/// As many lines as one table diff takes (1,023 a side), as long as the
/// bytes allow and equal but for their last digits; each side changes
/// every 100th line. Comparing two such lines reads them whole, so this is
/// the diff's costliest shape in time.
fn long_similar(bytes: usize, lines: usize) -> [String; 3] {
    let count = 1023.min(lines - 1);
    let width = bytes / count;
    let side = |offset: usize| -> String {
        (0..count)
            .map(|n| match offset {
                _ if offset > 0 && n % 100 == offset => format!("{n:0w$}x\n", w = width - 2),
                _ => format!("{n:0w$}\n", w = width - 1),
            })
            .collect()
    };
    [side(0), side(1), side(50)]
}

/// The bounds hold per side, so one merge may mix them: a base of 1 MiB
/// of empty lines (any line count within 1 MiB) and two sides of distinct
/// lines at the merge's bounds.
fn mixed_bounds(bytes: usize, lines: usize) -> [String; 3] {
    let [_, ours, theirs] = distinct_spread(bytes, lines);
    ["\n".repeat(MAXIMUM_TEXT_BYTES as usize - 1), ours, theirs]
}

/// Lines from ten values, so no line is unique; each side changes every
/// 1,000th line: the middle is one conflict.
fn repeated_spread(bytes: usize, lines: usize) -> [String; 3] {
    let (count, width) = fill(bytes, lines);
    let side = |offset: usize| -> String {
        (0..count)
            .map(|n| match offset {
                _ if offset > 0 && n % 1000 == offset => {
                    format!("{:<w$}\n", "change", w = width - 1)
                }
                _ => format!("value{:0w$}\n", n % 10, w = width - 6),
            })
            .collect()
    };
    [side(0), side(1), side(500)]
}

/// Peak heap (bytes) and nanoseconds of building the inputs and merging them.
fn measure(shape: Shape, bytes: usize, lines: usize) -> (usize, u128, usize, usize) {
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let start = Instant::now();
    let [base, ours, theirs] = shape(bytes, lines);
    let side = ours.len();
    let merged = merge3(&base, &ours, &theirs, ["ours", "theirs"]).unwrap();
    let elapsed_ns = start.elapsed().as_nanos();
    let hunks = merged.hunks.len();
    drop((base, ours, theirs, merged));
    (
        PEAK.load(Ordering::Relaxed) - before,
        elapsed_ns,
        side,
        hunks,
    )
}

#[test]
fn the_line_merge_stays_within_its_memory_ceiling_at_its_bounds() {
    let old = MAXIMUM_TEXT_BYTES as usize;
    let (bytes, lines) = (MAXIMUM_MERGE_TEXT_BYTES as usize, MAXIMUM_MERGE_TEXT_LINES);
    let shapes: [(&str, Shape); 6] = [
        ("long_lines", long_lines),
        ("long_similar", long_similar),
        ("empty_lines", empty_lines),
        ("distinct_spread", distinct_spread),
        ("repeated_spread", repeated_spread),
        ("mixed_bounds", mixed_bounds),
    ];
    let mut worst = 0;
    for (name, shape) in shapes {
        for (bound, (b, l)) in [("1mib", (old, usize::MAX)), ("merge", (bytes, lines))] {
            let (peak, elapsed_ns, side, hunks) = measure(shape, b, l);
            println!(
                "MERGE_TEXT_COST shape={name} bound={bound} side_bytes={side} hunks={hunks} \
                 peak_bytes={peak} peak_mib={:.1} elapsed_ns={elapsed_ns} seconds={:.3}",
                peak as f64 / (1 << 20) as f64,
                elapsed_ns as f64 / 1e9
            );
            worst = worst.max(peak);
        }
    }
    assert!(
        worst <= CEILING,
        "a merge at the bounds held {worst} bytes, past the {CEILING}-byte ceiling"
    );
}
