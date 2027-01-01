//! Pages an edit opens and builds against the number of edits and the length of
//! the file: counts only, no timing.
use crate::support;
use layerfs_content::file::EditCounters;
use layerfs_content::{ConstructionPolicy, Edit};
use support::edits::{apply_edits, EditRequest};
use support::{
    build_file, disabled_scope,
    edits::{Edits, Parts},
    noise, MemoryStore,
};

const K: usize = 1024;

/// Work of `count` overwrites of 16 KiB, one every 64 KiB, on `length` bytes.
fn work(length: usize, count: usize) -> EditCounters {
    let base = noise(length);
    let (store, built) = build_file(&base);
    let mut source = Parts::new();
    let mut edits = Vec::new();
    for index in 0..count {
        let at = (64 * K + index * 64 * K) as u64;
        edits.push(Edit::overwrite(at, at + 16 * K as u64));
        let mut bytes = noise(16 * K);
        bytes[..8].copy_from_slice(&(index as u64).to_be_bytes());
        source.push(bytes);
    }
    let edits = Edits::new(length as u64, edits).unwrap();
    let policy = ConstructionPolicy::frozen_default();
    let mut objects = MemoryStore::new();
    disabled_scope(|scope| {
        apply_edits(
            policy,
            &policy.capacities(),
            &store,
            EditRequest {
                root: built.root,
                edits: &edits,
                source: &source,
            },
            &mut objects,
            scope.child("scaling"),
        )
    })
    .unwrap()
    .counters
}

#[test]
fn opened_pages_follow_the_edits_and_not_the_length_or_the_edits_before() {
    let mut rows = Vec::new();
    for (length, count) in [
        (12 * K * K, 8),
        (12 * K * K, 32),
        (12 * K * K, 128),
        (48 * K * K, 32),
        (48 * K * K, 128),
        (48 * K * K, 512),
    ] {
        let work = work(length, count);
        println!(
            "EDIT_SCALING length={length} edits={count} opened={} per_edit={} {work:?}",
            work.nodes_read,
            work.nodes_read / count as u64
        );
        rows.push((count as u64, work.nodes_read));
    }
    // The same edits on four times the bytes open the same pages, within the
    // pages a longer mapping adds.
    for (short, long) in [(1, 3), (2, 4)] {
        assert_eq!(rows[short].0, rows[long].0);
        assert!(
            rows[long].1 <= rows[short].1 + rows[short].1 / 50,
            "{rows:?}"
        );
    }
    // One edit costs the pages on its own paths, the page before and after on
    // each level and the alignment's window, not the pages of the mapping: on
    // four times the bytes the same edits open the same pages (above). As the
    // edits add extents the mapping grows taller, so a page per edit rises
    // from 20 (8 edits) through 22 (32) to 24 (128) and stops: 512 edits on
    // 48 MiB open 24 pages per edit, and 128 edits open 24 too. The measured
    // rows are (8,159), (32,687), (128,3011), (32,687), (128,3040), (512,12273).
    let per_edit = |row: (u64, u64)| row.1.div_ceil(row.0);
    let (first, last) = (per_edit(rows[0]), per_edit(rows[5]));
    assert!(last <= per_edit(rows[2]) + 1, "{rows:?}");
    assert!(
        rows.iter().all(|row| per_edit(*row) <= first + 4),
        "{rows:?}"
    );
}
