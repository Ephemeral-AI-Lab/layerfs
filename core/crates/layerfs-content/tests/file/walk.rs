//! The mapping walk's navigation calls: grouped by level, filled across
//! branches, read ahead by a cursor, and never repeated for a page (#272).

use crate::support::{disabled_scope, MemoryStore};

use layerfs_content::file::mapping::{
    decode_file_state, decode_node, emit_file_state, ChildDescriptor, ExtentBuilder, ExtentNode,
    FileState, PageCache, RangeCursor, ReadCounters, ReadStream, MAX_ENTRIES,
};
use layerfs_content::object::ObjectId;
use layerfs_content::{read_range, ConstructionPolicy, ContentError};

/// A file of one-byte extents with the byte at `index` given by `byte`.
fn one_byte_extents(count: usize, byte: impl Fn(usize) -> u8) -> (MemoryStore, ObjectId, Vec<u8>) {
    let policy = ConstructionPolicy::frozen_default();
    let mut store = MemoryStore::new();
    let mut builder = ExtentBuilder::new(&policy.capacities());
    let expected: Vec<u8> = (0..count).map(byte).collect();
    for byte in &expected {
        builder
            .push_chunk(std::slice::from_ref(byte), None, &mut store)
            .unwrap();
    }
    let build = builder.finish(&mut store).unwrap();
    let root = emit_file_state(&mut store, build.root.unwrap()).unwrap();
    (store, root, expected)
}

fn state_of(store: &MemoryStore, root: ObjectId) -> FileState {
    decode_file_state(store.canonical(root).unwrap()).unwrap()
}

/// The children of branch page `id`.
fn children(store: &MemoryStore, id: ObjectId) -> Vec<ChildDescriptor> {
    match decode_node(store.canonical(id).unwrap()).unwrap() {
        ExtentNode::Branch { children, .. } => children,
        other => panic!("a branch, found level {}", other.level()),
    }
}

/// 16,385 one-byte extents: a root over two branches. Answers the store, the
/// file, its bytes, the first byte of the second branch and that branch's
/// leaves, after checking the leaves either side of it are full.
fn two_branches() -> (MemoryStore, ObjectId, Vec<u8>, u64, usize) {
    let extents = 16_385_usize;
    let (store, root, expected) = one_byte_extents(extents, |index| (index % 251) as u8);
    let state = state_of(&store, root);
    let top = children(&store, state.mapping_root);
    assert_eq!((state.tree_level, top.len()), (2, 2));
    let leaf = MAX_ENTRIES as u64;
    let split = top[0].cumulative_logical_end;
    assert!(
        split % leaf == 0 && split >= 12 * leaf && extents as u64 - split >= 31 * leaf,
        "full leaves on both sides of the split at {split}"
    );
    let second = children(&store, top[1].child_object_id).len();
    (store, root, expected, split, second)
}

fn reads(counters: &ReadCounters) -> (u64, u64, u64) {
    (
        counters.nodes_read,
        counters.node_batches_read,
        counters.max_node_batch,
    )
}

/// A walk asks for no more navigation calls than a level-by-level read.
///
/// A range from the tenth-last leaf of the first branch to the twentieth leaf
/// of the second reaches 30 leaves. The walk fetches both branches in one call;
/// the leaf call that ends with the first branch's children is filled from the
/// second branch, whose page it already holds, so the 30 leaves come in one
/// call, as a level read groups them.
#[test]
fn a_leaf_call_ending_with_its_parent_is_filled_from_the_next_branch() {
    let (store, root, expected, split, _) = two_branches();
    let leaf = MAX_ENTRIES as u64;
    let range = split - 10 * leaf..split + 20 * leaf;
    let mut out = Vec::new();
    let counters = disabled_scope(|scope| {
        read_range(&store, root, range.clone(), &mut out, scope.child("read"))
    })
    .unwrap();
    assert_eq!(out, expected[range.start as usize..range.end as usize]);
    assert_eq!(reads(&counters), (1 + 2 + 30, 3, 30), "{counters:?}");
}

/// A cursor that skips between ranges reads no page twice and skips unread the
/// pages it did not fetch ahead.
///
/// Read ahead to the end in three ranges: two leaves twelve before the split,
/// two leaves past a five-leaf gap in the second branch, and one leaf thirty
/// past the split. The first leaf call takes the first branch's last twelve
/// leaves and, by sibling fill, the second branch's first twenty. The second
/// range is served from those. The third skips ten leaves it never fetched and
/// takes the rest of the second branch in one call.
#[test]
fn a_cursor_skipping_between_ranges_reads_each_page_once() {
    let (store, root, expected, split, second) = two_branches();
    let state = state_of(&store, root);
    let leaf = MAX_ENTRIES as u64;
    let ranges = [
        split - 12 * leaf..split - 10 * leaf,
        split + 5 * leaf + 3..split + 7 * leaf,
        split + 30 * leaf..split + 31 * leaf,
    ];
    let mut pages = PageCache::new();
    let mut out = Vec::new();
    let mut wanted = Vec::new();
    let counters = disabled_scope(|scope| {
        let mut cursor = RangeCursor::new(&store, state, &mut pages, scope)?;
        cursor.read_ahead_to(state.logical_len);
        let mut counters = None;
        for range in &ranges {
            counters = Some(cursor.read_segment(range.clone(), &mut out, &mut pages)?);
            wanted.extend_from_slice(&expected[range.start as usize..range.end as usize]);
        }
        Ok::<_, ContentError>(counters.unwrap())
    })
    .unwrap();
    assert_eq!(out, wanted);
    let last = (second - 30).min(32) as u64;
    assert_eq!(reads(&counters), (1 + 2 + 32 + last, 4, 32), "{counters:?}");
}

/// A page the mapping names more than once is read once: its later entries are
/// served from the page cache, and a read-ahead call names a page once.
#[test]
fn a_page_named_by_many_entries_is_read_once() {
    let leaves = 40;
    let (store, root, expected) =
        one_byte_extents(leaves * MAX_ENTRIES, |index| (index % MAX_ENTRIES) as u8);
    let state = state_of(&store, root);
    let top = children(&store, state.mapping_root);
    assert_eq!(top.len(), leaves);
    assert!(top
        .iter()
        .all(|child| child.child_object_id == top[0].child_object_id));
    let mut out = Vec::new();
    let whole = disabled_scope(|scope| {
        read_range(
            &store,
            root,
            0..state.logical_len,
            &mut out,
            scope.child("read"),
        )
    })
    .unwrap();
    assert_eq!(out, expected);
    assert_eq!(reads(&whole), (2, 2, 1), "{whole:?}");
    let mut pages = PageCache::new();
    let mut out = Vec::new();
    let step = 3 * MAX_ENTRIES as u64 + 1;
    let counters = disabled_scope(|scope| {
        let mut cursor = RangeCursor::new(&store, state, &mut pages, scope)?;
        cursor.read_ahead_to(state.logical_len);
        let mut counters = None;
        for start in (0..state.logical_len).step_by(step as usize) {
            let end = (start + step).min(state.logical_len);
            counters = Some(cursor.read_segment(start..end, &mut out, &mut pages)?);
        }
        Ok::<_, ContentError>(counters.unwrap())
    })
    .unwrap();
    assert_eq!(out, expected);
    assert_eq!(reads(&counters), (2, 2, 1), "{counters:?}");
}

/// A read stream kept between reads acquires each mapping page once (#413).
///
/// 40 full leaves under one root, read in windows of 100 extents. Read one
/// range at a time, every window walks from the root again: at least two
/// pages a window. Through one `ReadStream` the whole pass reads the root and
/// each leaf once. Every window's bytes are the file's either way, and a
/// window before the stream's position is refused.
#[test]
fn a_read_stream_reads_each_page_once_across_its_reads() {
    let leaves = 40;
    let (store, root, expected) =
        one_byte_extents(leaves * MAX_ENTRIES, |index| (index % 251) as u8);
    let state = state_of(&store, root);
    assert_eq!(state.tree_level, 1);
    let step = 100_u64;
    let windows: Vec<_> = (0..state.logical_len)
        .step_by(step as usize)
        .map(|start| start..(start + step).min(state.logical_len))
        .collect();
    let (mut apart, mut streamed) = (0_u64, 0_u64);
    let mut stream = ReadStream::new(state);
    for window in &windows {
        let wanted = &expected[window.start as usize..window.end as usize];
        let mut one = Vec::new();
        let counters = disabled_scope(|scope| {
            read_range(&store, root, window.clone(), &mut one, scope.child("read"))
        })
        .unwrap();
        apart += counters.nodes_read;
        let mut kept = Vec::new();
        let counters =
            disabled_scope(|scope| stream.read(&store, window.clone(), &mut kept, scope)).unwrap();
        streamed += counters.nodes_read;
        assert_eq!((one.as_slice(), kept.as_slice()), (wanted, wanted));
    }
    assert_eq!(streamed as usize, leaves + 1);
    assert!(apart as usize >= 2 * windows.len(), "{apart}");
    assert_eq!(stream.next(), state.logical_len);
    let refused = disabled_scope(|scope| stream.read(&store, 0..1, &mut Vec::new(), scope));
    assert!(matches!(refused, Err(ContentError::InvalidRange { .. })));
}

/// A cursor's ranges resume one walk, and a cursor told to read ahead fetches
/// later ranges' pages in the calls it already makes.
///
/// 40 full leaves read in ranges of two leaves: without read-ahead each range
/// fetches its own two leaves, one call each; with read-ahead to the end the
/// first range fetches 32 leaves and the seventeenth the last 8. Neither reads
/// the root again or any page twice.
#[test]
fn a_cursor_reading_ahead_fetches_later_ranges_pages_in_full_calls() {
    let leaves = 40;
    let (store, root, expected) =
        one_byte_extents(leaves * MAX_ENTRIES, |index| (index % 251) as u8);
    let state = state_of(&store, root);
    assert_eq!(state.tree_level, 1);
    let step = (2 * MAX_ENTRIES) as u64;
    for (ahead, calls) in [(false, 1 + leaves / 2), (true, 3)] {
        let mut pages = PageCache::new();
        let mut out = Vec::new();
        let counters = disabled_scope(|scope| {
            let mut cursor = RangeCursor::new(&store, state, &mut pages, scope)?;
            if ahead {
                cursor.read_ahead_to(state.logical_len);
            }
            let mut counters = None;
            for start in (0..state.logical_len).step_by(step as usize) {
                let end = (start + step).min(state.logical_len);
                counters = Some(cursor.read_segment(start..end, &mut out, &mut pages)?);
            }
            Ok::<_, ContentError>(counters.unwrap())
        })
        .unwrap();
        assert_eq!(out, expected);
        assert_eq!(counters.nodes_read as usize, leaves + 1, "{counters:?}");
        assert_eq!(counters.node_batches_read as usize, calls, "{counters:?}");
    }
}
