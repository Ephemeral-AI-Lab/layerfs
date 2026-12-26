//! Mapping pages a provider keeps decoded (layerfs-project#412): a read that
//! meets a kept page neither reads nor decodes it again, and answers or
//! refuses exactly as it does without it.

use crate::support::edits::{Edits, Parts};
use crate::support::{disabled_scope, read_back, MemoryStore};
use layerfs_content::file::mapping::{
    decode_file_state, emit_file_state, encode_chunk_object, encode_file_state, encode_node,
    profile_id, ChildDescriptor, ExtentBuilder, ExtentNode, ExtentSlice, FileState, ReadStream,
    MAX_ENTRIES,
};
use layerfs_content::filesystem::tree::pages::decoded::{
    mapping_pages, DecodedPages, DECODED_PAGE_BYTES,
};
use layerfs_content::{
    apply_edits, read_range, AuthenticatedObjects, ConstructionPolicy, ContentError, ContentResult,
    Edit, EditRequest, FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
};
use std::ops::Range;

/// A store that keeps decoded pages, as a daemon's shared cache does.
struct Keeping<'a> {
    store: &'a MemoryStore,
    decoded: DecodedPages,
}
impl<'a> Keeping<'a> {
    fn new(store: &'a MemoryStore, budget: usize) -> Self {
        Self {
            store,
            decoded: DecodedPages::new(budget),
        }
    }
}
impl AuthenticatedObjects for Keeping<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.store.read_canonical_batch(ids)
    }
    fn decoded_pages(&self) -> Option<&DecodedPages> {
        Some(&self.decoded)
    }
}

/// The bytes of `range` and how many mapping pages the store was asked for.
fn read(
    reader: &dyn AuthenticatedObjects,
    root: ObjectId,
    range: Range<u64>,
) -> ContentResult<(Vec<u8>, u64)> {
    let mut out = Vec::new();
    disabled_scope(|scope| read_range(reader, root, range, &mut out, scope.child("read")))
        .map(|counters| (out, counters.nodes_read))
}

/// A file of one-byte extents.
fn one_byte_extents(count: usize) -> (MemoryStore, ObjectId, Vec<u8>) {
    let mut store = MemoryStore::new();
    let mut builder = ExtentBuilder::new(&ConstructionPolicy::frozen_default().capacities());
    let bytes: Vec<u8> = (0..count).map(|index| (index % 251) as u8).collect();
    for byte in &bytes {
        builder
            .push_chunk(std::slice::from_ref(byte), None, &mut store)
            .unwrap();
    }
    let mapping = builder.finish(&mut store).unwrap().root.unwrap();
    let root = emit_file_state(&mut store, mapping).unwrap();
    (store, root, bytes)
}

/// Charged bytes of a kept page with `count` entries of type `T`.
fn charge<T>(count: usize) -> usize {
    128 + count * std::mem::size_of::<T>()
}

/// A tree of three levels: the first read of a byte asks for the page of
/// each level, the same read again for none, and one in the leaf before for
/// that leaf alone. A page read ahead of its use is not wanted if it is kept.
#[test]
fn a_kept_page_is_not_read_again() {
    let (store, root, bytes) = one_byte_extents(16_385);
    let reader = Keeping::new(&store, DECODED_PAGE_BYTES);
    for (range, pages) in [
        (5_000..5_100, 3),
        (5_000..5_100, 0),
        (4_900..4_990, 1),
        (4_900..5_100, 0),
    ] {
        let expected = bytes[range.start as usize..range.end as usize].to_vec();
        assert_eq!(read(&reader, root, range).unwrap(), (expected, pages));
    }
    let work = reader.decoded.work();
    assert_eq!((work.misses, work.pages, work.evictions), (4, 4, 0));
    assert_eq!(work.charged, work.mapping_bytes);

    let state = decode_file_state(store.canonical(root).unwrap()).unwrap();
    let absent = ObjectId::for_bytes(b"not a page");
    let lacks = reader
        .decoded
        .lacks_mappings(vec![state.mapping_root, absent]);
    assert_eq!(lacks.unwrap(), vec![absent]);
    let page = mapping_pages(&reader, &[(state.mapping_root, true)]).unwrap();
    assert_eq!(page[0].logical_len(), state.logical_len);
    assert_eq!(reader.decoded.work().misses, 4);
}

/// A read that fetches one leaf leaves out those after it that are kept. They
/// count as used then, so that the leaves it fetches do not push them out: a
/// file a little longer than the share is read again in as many calls as the
/// first time, for fewer pages.
#[test]
fn a_kept_leaf_is_not_fetched_with_the_one_before_it() {
    let (store, root, bytes) = one_byte_extents(16_385);
    let reader = Keeping::new(&store, DECODED_PAGE_BYTES);
    for (range, pages) in [
        (5_120..7_680, 22),
        (4_992..7_680, 1),
        (4_992..7_680, 0),
        (4_096..8_192, 11),
    ] {
        let (out, asked) = read(&reader, root, range.clone()).unwrap();
        assert!(out == bytes[range.start as usize..range.end as usize]);
        assert_eq!(asked, pages, "{range:?}");
    }

    let (store, root, bytes) = one_byte_extents(80 * MAX_ENTRIES);
    let share = charge::<ChildDescriptor>(80) + 70 * charge::<ExtentSlice>(MAX_ENTRIES);
    let reader = Keeping::new(&store, 8 * share);
    let whole = || {
        let (mut out, range) = (Vec::new(), 0..bytes.len() as u64);
        let read =
            disabled_scope(|scope| read_range(&reader, root, range, &mut out, scope.child("read")));
        assert!(out == bytes);
        let work = read.unwrap();
        (work.nodes_read, work.node_batches_read)
    };
    assert_eq!([whole(), whole(), whole()], [(81, 4), (31, 4), (31, 4)]);
}

/// Mapping pages have an eighth of the budget and release the one used
/// longest ago within it.
#[test]
fn mapping_pages_stay_in_their_share_and_release_their_oldest() {
    let (store, root, bytes) = one_byte_extents(40 * MAX_ENTRIES);
    let share = charge::<ChildDescriptor>(40) + 3 * charge::<ExtentSlice>(MAX_ENTRIES);
    let reader = Keeping::new(&store, 8 * share);
    let leaf = |index: u64| {
        let start = index * MAX_ENTRIES as u64;
        let (out, pages) = read(&reader, root, start..start + 9).unwrap();
        assert_eq!(out, bytes[start as usize..][..9]);
        assert!(reader.decoded.work().mapping_bytes <= share);
        pages
    };
    assert_eq!([leaf(0), leaf(1), leaf(2)], [2, 1, 1]);
    assert_eq!(reader.decoded.work().mapping_bytes, share);
    // The root is used by every read, and leaf 0 now after leaf 1.
    assert_eq!([leaf(0), leaf(3)], [0, 1]);
    assert_eq!([leaf(0), leaf(2), leaf(3), leaf(1)], [0, 0, 0, 1]);
    assert_eq!(reader.decoded.work().evictions, 2);

    // No share, or one smaller than a page, keeps none.
    for budget in [0, 8 * charge::<ChildDescriptor>(39)] {
        let reader = Keeping::new(&store, budget);
        assert_eq!(read(&reader, root, 0..9).unwrap().1, 2);
        assert_eq!(read(&reader, root, 0..9).unwrap().1, 2);
        assert_eq!(reader.decoded.work().pages, 0);
    }
}

fn hold(store: &mut MemoryStore, role: ObjectRole, canonical: Vec<u8>) -> ObjectId {
    let object = FinalizedObject::new(role, canonical).unwrap();
    let id = object.id();
    store.accept(object).unwrap();
    id
}

/// A leaf of `count` four-byte extents that no other leaf shares.
fn leaf(store: &mut MemoryStore, count: u32, mark: u32) -> (ObjectId, FileState) {
    let extents: Vec<_> = (0..count)
        .map(|index| {
            let chunk = (mark + index).to_be_bytes();
            let canonical = encode_chunk_object(&chunk).unwrap();
            ExtentSlice::new(hold(store, ObjectRole::Chunk, canonical), 0, 4).unwrap()
        })
        .collect();
    let bytes = u64::from(count) * 4;
    let page = ExtentNode::Leaf {
        subtree_logical_bytes: bytes,
        extents,
    };
    let id = hold(
        store,
        ObjectRole::ExtentLeaf,
        encode_node(&page, true).unwrap(),
    );
    let state = FileState {
        logical_len: bytes,
        extent_count: u64::from(count),
        tree_level: 0,
        profile_id: profile_id(),
        mapping_root: id,
    };
    (id, state)
}

/// A file of one branch over `leaves`: each an identity, its bytes and its
/// extents as the branch states them.
fn branch(store: &mut MemoryStore, leaves: &[(ObjectId, u64, u64)]) -> ObjectId {
    let (mut bytes, mut extents) = (0, 0);
    let children = leaves
        .iter()
        .map(|(id, length, count)| {
            bytes += length;
            extents += count;
            ChildDescriptor {
                cumulative_logical_end: bytes,
                cumulative_extent_end: extents,
                child_object_id: *id,
            }
        })
        .collect();
    let page = ExtentNode::Branch {
        level: 1,
        subtree_logical_bytes: bytes,
        subtree_extent_count: extents,
        children,
    };
    let mapping_root = hold(
        store,
        ObjectRole::ExtentBranch,
        encode_node(&page, true).unwrap(),
    );
    let state = FileState {
        logical_len: bytes,
        extent_count: extents,
        tree_level: 1,
        profile_id: profile_id(),
        mapping_root,
    };
    hold(
        store,
        ObjectRole::FileState,
        encode_file_state(state).unwrap(),
    )
}

/// One page met in several places: as the root of a file, below a branch,
/// too short to stand there, and under summaries that contradict it. Which
/// read decoded it first and which found it kept changes no answer.
#[test]
fn a_kept_page_is_checked_in_every_place_it_is_met() {
    let mut store = MemoryStore::new();
    let (short, short_state) = leaf(&mut store, 3, 0);
    let (full, full_state) = leaf(&mut store, 128, 1_000);
    let (other, _) = leaf(&mut store, 128, 2_000);
    let mut state = |change: fn(&mut FileState)| {
        let mut state = full_state;
        change(&mut state);
        let canonical = encode_file_state(state).unwrap();
        hold(&mut store, ObjectRole::FileState, canonical)
    };
    let as_root = state(|_| ());
    let longer = state(|state| state.logical_len += 4);
    let more = state(|state| state.extent_count += 1);
    let higher = state(|state| state.tree_level += 1);
    let canonical = encode_file_state(short_state).unwrap();
    let short_root = hold(&mut store, ObjectRole::FileState, canonical);
    let below = branch(&mut store, &[(full, 512, 128), (other, 512, 128)]);
    let too_short = branch(&mut store, &[(full, 512, 128), (short, 12, 3)]);
    let long_child = branch(&mut store, &[(full, 516, 128), (other, 512, 128)]);
    let more_child = branch(&mut store, &[(full, 512, 129), (other, 512, 128)]);

    let coverage = "Err(InvalidRecord(\"mapping coverage\"))";
    let cases = [
        (as_root, 0..512, "Ok"),
        (short_root, 0..12, "Ok"),
        (below, 0..1_024, "Ok"),
        (too_short, 0..512, "Ok"),
        (too_short, 500..524, "Err(NonCanonicalPagePartition)"),
        (longer, 0..4, coverage),
        (more, 0..4, coverage),
        (higher, 0..4, coverage),
        (long_child, 0..4, coverage),
        (more_child, 0..4, coverage),
    ];
    for first in 0..cases.len() {
        let kept = Keeping::new(&store, DECODED_PAGE_BYTES);
        for turn in 0..2 * cases.len() {
            let (root, range, answer) = &cases[(first + turn) % cases.len()];
            let bytes = |read: ContentResult<(Vec<u8>, u64)>| read.map(|(bytes, _)| bytes);
            let with = format!("{:?}", bytes(read(&kept, *root, range.clone())));
            let without = format!("{:?}", bytes(read(&store, *root, range.clone())));
            assert_eq!(with, without, "{range:?} of {root}");
            assert!(with.starts_with(answer), "{range:?}: {with} for {answer}");
        }
        assert!(kept.decoded.work().hits > 0);
    }
}

/// A fixed xorshift stream: the cases are the same on every run.
struct Random(u64);
impl Random {
    fn below(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % bound as u64) as usize
    }
    fn bytes(&mut self, length: usize) -> Vec<u8> {
        (0..length).map(|_| self.below(256) as u8).collect()
    }
}

/// Files of one page and of three levels, with chunks and whole leaves that
/// repeat, and forty more made of them by random edits.
fn random_files(random: &mut Random) -> (MemoryStore, Vec<(ObjectId, Vec<u8>)>) {
    let policy = ConstructionPolicy::frozen_default();
    let mut store = MemoryStore::new();
    let mut files = Vec::new();
    for extents in [100, 129, 2_000, 16_500] {
        let chunks: Vec<Vec<u8>> = (0..300)
            .map(|_| {
                let length = 1 + random.below(90_000 / extents.min(2_000));
                random.bytes(length)
            })
            .collect();
        let mut builder = ExtentBuilder::new(&policy.capacities());
        let mut bytes = Vec::new();
        for index in 0..extents {
            // Half the files' extents in one repeating order.
            let pick = if index < extents / 2 {
                index % 256
            } else {
                random.below(300)
            };
            builder.push_chunk(&chunks[pick], None, &mut store).unwrap();
            bytes.extend_from_slice(&chunks[pick]);
        }
        let mapping = builder.finish(&mut store).unwrap().root.unwrap();
        files.push((emit_file_state(&mut store, mapping).unwrap(), bytes));
    }
    for _ in 0..40 {
        let (root, base) = files[random.below(files.len())].clone();
        let (mut bytes, mut edits, mut parts) = (base.clone(), Vec::new(), Parts::new());
        let mut from = 0;
        for _ in 0..1 + random.below(4) {
            let start = from + random.below(bytes.len() - from + 1);
            let removed = random.below(20_000).min(bytes.len() - start);
            let length = random.below(20_000);
            let part = random.bytes(length);
            edits.push(Edit::new(
                start as u64,
                (start + removed) as u64,
                part.len() as u64,
            ));
            bytes.splice(start..start + removed, part.iter().copied());
            from = start + part.len();
            parts.push(part);
        }
        let edits = Edits::new(base.len() as u64, edits).unwrap();
        let mut output = MemoryStore::new();
        let edited = disabled_scope(|scope| {
            let request = EditRequest {
                root,
                edits: &edits,
                source: &parts,
            };
            let scope = scope.child("edit");
            apply_edits(
                policy,
                &policy.capacities(),
                &store,
                request,
                &mut output,
                scope,
            )
        })
        .unwrap();
        store.absorb(&output);
        assert_eq!(read_back(&store, edited.root).unwrap(), bytes);
        files.push((edited.root, bytes));
    }
    (store, files)
}

/// Random reads of those files, apart and as streams kept between reads,
/// through budgets that keep nothing, a page, a few and all of them: every
/// answer is the file's bytes, and a range past its end is refused the same.
#[test]
fn random_reads_answer_the_same_with_kept_pages() {
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let (store, files) = random_files(&mut random);
    for budget in [0, 8 * 1_000, 8 * 30_000, DECODED_PAGE_BYTES] {
        let reader = Keeping::new(&store, budget);
        let mut streams: Vec<Option<ReadStream>> = files.iter().map(|_| None).collect();
        for _ in 0..1_500 {
            let at = random.below(files.len());
            let (root, bytes) = &files[at];
            let start = random.below(bytes.len() + 1);
            let most = [1, 100, 5_000, 200_000][random.below(4)];
            let end = start + random.below(most + 1);
            let range = start as u64..end as u64;
            let answer = read(&reader, *root, range.clone());
            let Some(expected) = bytes.get(start..end) else {
                assert!(matches!(answer, Err(ContentError::InvalidRange { .. })));
                continue;
            };
            assert!(answer.unwrap().0 == expected, "{range:?} of file {at}");

            // The same range through the file's stream, begun again if the
            // range lies before it; only a chunked file has one.
            let Ok(state) = decode_file_state(store.canonical(*root).unwrap()) else {
                continue;
            };
            let stream = match &mut streams[at] {
                Some(stream) if stream.next() <= range.start => stream,
                slot => slot.insert(ReadStream::new(state)),
            };
            let mut out = Vec::new();
            disabled_scope(|scope| stream.read(&reader, range.clone(), &mut out, scope)).unwrap();
            assert!(out == expected, "{range:?} of file {at} as a stream");
        }
        let work = reader.decoded.work();
        assert!(work.mapping_bytes <= budget / 8);
        assert_eq!(work.hits > 0, budget > 0, "{work:?}");
    }
}
