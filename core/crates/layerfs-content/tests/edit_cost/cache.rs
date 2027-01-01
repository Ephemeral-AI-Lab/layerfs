//! Stored pages an edit reads: each is checked against its parent's entry, a
//! refusal ends the edit at its first demand, and the memo keeps the pages used
//! last.

use crate::support;

use std::cell::RefCell;

use layerfs_content::file::mapping::{
    emit_file_state, encode_node, ChildDescriptor, ExtentNode, ExtentSlice, NodeSummary, PageCache,
    READ_NAVIGATION_CACHE_PAGES, READ_NAVIGATION_WAVE,
};
use layerfs_content::{
    AuthenticatedObjects, ConstructedFile, ConstructionPolicy, ContentError, ContentResult, Edit,
    FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole,
};
use support::edits::{apply_edits, EditRequest};
use support::{
    disabled_scope,
    edits::{Edits, Parts},
    MemoryStore,
};

/// Bytes of one leaf page of the fixture.
const PAGE: u64 = 64 * 1_024;

/// Records the pages of each demand; refuses one page when told to.
struct Reader<'a> {
    store: &'a MemoryStore,
    demands: RefCell<Vec<Vec<ObjectId>>>,
    refusal: Option<(ObjectId, ContentError)>,
}
impl AuthenticatedObjects for Reader<'_> {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        self.demands.borrow_mut().push(ids.to_vec());
        match &self.refusal {
            Some((id, error)) if ids.contains(id) => Err(error.clone()),
            _ => self.store.read_canonical_batch(ids),
        }
    }
}

fn leaf(index: u64, extents: u32) -> Vec<u8> {
    let payload = ObjectId::for_bytes(&index.to_be_bytes());
    let node = ExtentNode::Leaf {
        subtree_logical_bytes: u64::from(extents) * 1_024,
        extents: (0..extents)
            .map(|entry| ExtentSlice::new(payload, (entry % 2) * 2_048, 1_024).unwrap())
            .collect(),
    };
    encode_node(&node, true).unwrap()
}
/// A file whose mapping root lists `leaves` with the bytes and extents given.
fn file(leaves: &[(Vec<u8>, u64, u64)]) -> (MemoryStore, ObjectId, Vec<ObjectId>) {
    let mut store = MemoryStore::new();
    let mut accept = |role, canonical: &[u8]| {
        let object = FinalizedObject::new(role, canonical.to_vec()).unwrap();
        let id = object.id();
        store.accept(object).unwrap();
        id
    };
    let (mut bytes, mut extents) = (0, 0);
    let mut children = Vec::new();
    for (canonical, length, count) in leaves {
        bytes += length;
        extents += count;
        children.push(ChildDescriptor {
            cumulative_logical_end: bytes,
            cumulative_extent_end: extents,
            child_object_id: accept(ObjectRole::ExtentLeaf, canonical),
        });
    }
    let ids = children.iter().map(|child| child.child_object_id).collect();
    let branch = ExtentNode::Branch {
        level: 1,
        subtree_logical_bytes: bytes,
        subtree_extent_count: extents,
        children,
    };
    let mapping = NodeSummary {
        id: accept(
            ObjectRole::ExtentBranch,
            &encode_node(&branch, true).unwrap(),
        ),
        bytes,
        extents,
        level: 1,
    };
    let root = emit_file_state(&mut store, mapping).unwrap();
    (store, root, ids)
}
/// Inserts three bytes at each place.
fn insert(
    reader: &Reader<'_>,
    root: ObjectId,
    at: &[u64],
    output: &mut MemoryStore,
) -> ContentResult<ConstructedFile> {
    let mut source = Parts::new();
    let edits = at.iter().map(|at| {
        source.push(vec![1, 2, 3]);
        Edit::insert(*at, 3)
    });
    let edits = edits.collect();
    apply(reader, root, edits, &source, output)
}
fn apply(
    reader: &Reader<'_>,
    root: ObjectId,
    edits: Vec<Edit>,
    source: &Parts,
    output: &mut MemoryStore,
) -> ContentResult<ConstructedFile> {
    let edits = Edits::new(reader.store.logical_len_probe(root), edits).unwrap();
    let policy = ConstructionPolicy::frozen_default();
    disabled_scope(|scope| {
        apply_edits(
            policy,
            &policy.capacities(),
            reader,
            EditRequest {
                root,
                edits: &edits,
                source,
            },
            output,
            scope.child("stored-pages"),
        )
    })
}

#[test]
fn a_page_unlike_its_parents_entry_ends_the_edit_at_its_one_demand() {
    let mut flagged = leaf(1, 64);
    flagged[13 + 12] = 1;
    for (page, bytes, extents, error) in [
        (
            leaf(1, 64),
            PAGE + 1,
            64,
            ContentError::InvalidRecord("extent summary"),
        ),
        (
            leaf(1, 64),
            PAGE,
            65,
            ContentError::InvalidRecord("extent summary"),
        ),
        (
            flagged,
            PAGE,
            64,
            ContentError::InvalidRecord("extent flags"),
        ),
        (
            leaf(1, 1),
            1_024,
            1,
            ContentError::NonCanonicalPagePartition,
        ),
    ] {
        let (store, root, leaves) = file(&[
            (leaf(0, 128), 2 * PAGE, 128),
            (page, bytes, extents),
            (leaf(2, 64), PAGE, 64),
        ]);
        let reader = Reader {
            store: &store,
            demands: RefCell::new(Vec::new()),
            refusal: None,
        };
        let mut output = MemoryStore::new();
        let refused = insert(&reader, root, &[2 * PAGE + 5], &mut output);
        assert_eq!(refused.unwrap_err(), error);
        let demands = reader.demands.borrow();
        assert_eq!(demands.len(), 3, "file state, mapping root and the pages");
        assert_eq!(demands[2], leaves);
        assert!(output.is_empty());
    }
}

#[test]
fn a_page_read_before_is_checked_against_each_parents_entry_without_another_demand() {
    let twice = leaf(1, 64);
    let (store, root, leaves) = file(&[
        (leaf(0, 128), 2 * PAGE, 128),
        (twice.clone(), PAGE, 64),
        (leaf(2, 128), 2 * PAGE, 128),
        (twice, PAGE + 1, 64),
    ]);
    let reader = Reader {
        store: &store,
        demands: RefCell::new(Vec::new()),
        refusal: None,
    };
    let mut output = MemoryStore::new();
    let edits = [2 * PAGE + 5, 5 * PAGE + 50];
    let refused = insert(&reader, root, &edits, &mut output);
    assert_eq!(
        refused.unwrap_err(),
        ContentError::InvalidRecord("extent summary")
    );
    assert_eq!(leaves[1], leaves[3]);
    let demands = reader.demands.borrow().concat();
    assert_eq!(demands.iter().filter(|id| **id == leaves[1]).count(), 1);
    let pages = [ObjectRole::ExtentLeaf, ObjectRole::ExtentBranch];
    assert!(output.roles().iter().all(|role| !pages.contains(role)));
}

#[test]
fn provider_refusal_and_absence_end_the_original_demand_once() {
    let (mut store, root, leaves) = file(&[
        (leaf(0, 64), PAGE, 64),
        (leaf(1, 64), PAGE, 64),
        (leaf(2, 64), PAGE, 64),
    ]);
    let original = ContentError::ProviderFailure {
        what: "original page refusal",
    };
    for absent in [false, true] {
        if absent {
            store.remove(leaves[1]);
        }
        let reader = Reader {
            store: &store,
            demands: RefCell::new(Vec::new()),
            refusal: (!absent).then(|| (leaves[1], original.clone())),
        };
        let mut output = MemoryStore::new();
        let refused = insert(&reader, root, &[PAGE + 5, 2 * PAGE + 9], &mut output);
        let expected = match absent {
            true => ContentError::MissingObject,
            false => original.clone(),
        };
        assert_eq!(refused.unwrap_err(), expected);
        assert_eq!(reader.demands.borrow().last(), Some(&leaves));
        assert_eq!(reader.demands.borrow().len(), 3);
        assert!(output.is_empty());
    }
}

#[test]
fn the_leaf_pages_of_coming_edits_are_read_together_and_each_once() {
    let pages: Vec<_> = (0..90).map(|page| (leaf(page, 64), PAGE, 64)).collect();
    let (store, root, leaves) = file(&pages);
    // One insert in each page but every third, at current-result positions.
    let edited = (0..90_u64).filter(|page| page % 3 != 2);
    let at = edited.enumerate();
    let at: Vec<u64> = at
        .map(|(before, page)| page * PAGE + 30_000 + 3 * before as u64)
        .collect();
    let reader = Reader {
        store: &store,
        demands: RefCell::new(Vec::new()),
        refusal: None,
    };
    let mut output = MemoryStore::new();
    insert(&reader, root, &at, &mut output).unwrap();
    // The file state, the mapping root, then every leaf in order: those the
    // edits do not lie in are joined to what the edits leave of the others.
    // Each leaf is read once, in waves of at most READ_NAVIGATION_WAVE pages.
    // The mapping root is read once more when the 64-page memo has dropped it:
    // 90 leaves and the root do not fit, and the advisory page hint of the
    // last pages descends from the root.
    let demands = reader.demands.borrow();
    assert_eq!(demands[0], vec![root]);
    let mapping = demands[1][0];
    assert_eq!(demands[1], vec![mapping]);
    assert_ne!(mapping, root);
    let leaf_reads: Vec<ObjectId> = demands[2..]
        .iter()
        .flatten()
        .copied()
        .filter(|id| *id != mapping)
        .collect();
    assert_eq!(leaf_reads, leaves);
    assert!(
        demands[2..]
            .iter()
            .filter(|demand| demand.as_slice() == [mapping])
            .count()
            <= 1,
        "the mapping root is re-read at most once: {:?}",
        demands.iter().map(Vec::len).collect::<Vec<_>>()
    );
    assert!(
        demands.len() <= 2 + leaves.len().div_ceil(READ_NAVIGATION_WAVE - 6) + 1,
        "{:?}",
        demands.iter().map(Vec::len).collect::<Vec<_>>()
    );
}

#[test]
fn the_old_pages_of_a_long_replacement_are_read_in_growing_demands_and_each_once() {
    let pages: Vec<_> = (0..100).map(|page| (leaf(page, 64), PAGE, 64)).collect();
    let (store, root, leaves) = file(&pages);
    // Its length changes, so no comparison asks for the payloads of the base.
    let (start, end) = (10 * PAGE + 5, 90 * PAGE + 5);
    let length = end - start + 100;
    let mut source = Parts::new();
    source.push((0..length).map(|at| ((at * at) >> 7) as u8).collect());
    let reader = Reader {
        store: &store,
        demands: RefCell::new(Vec::new()),
        refusal: None,
    };
    let mut output = MemoryStore::new();
    let edits = vec![Edit::new(start, end, length)];
    apply(&reader, root, edits, &source, &mut output).unwrap();
    // After the file state and the mapping root, the pages at both ends of the
    // range together, then those between them: 1, 2, 4, 8, 16, 32 and the rest.
    let demands = reader.demands.borrow();
    let sizes: Vec<_> = demands[2..].iter().map(Vec::len).collect();
    assert_eq!(sizes, [6, 1, 2, 4, 8, 16, 32, 14]);
    let mut read = demands[2..].concat();
    read.sort_unstable();
    let mut walked = leaves[9..92].to_vec();
    walked.sort_unstable();
    assert_eq!(read, walked);
}

#[test]
fn a_page_lent_between_later_pages_stays_while_they_come_and_go() {
    // #393: an edit's page reads (for the aligner and the positional page
    // hints) lend the held body through `shared_touch`, so a lent hit is a
    // use, as `get` is. A page reached between every later insert, such as the
    // root each hint descends from, outlives a whole cache of later pages; were
    // the hit only a peek, the page would be evicted at the cache's last insert
    // and demanded again.
    let page = |index: usize| {
        let bytes = format!("mapping page {index}").into_bytes();
        (ObjectId::for_bytes(&bytes), bytes)
    };
    let mut cache = PageCache::new();
    let (root, body) = page(0);
    cache.insert(root, body.clone());
    for index in 1..=READ_NAVIGATION_CACHE_PAGES {
        let (id, later) = page(index);
        cache.insert(id, later);
        assert_eq!(
            cache.shared_touch(root).as_deref(),
            Some(&body),
            "the lent page after {index} later pages"
        );
    }
    // The page evicted instead is the oldest one no hit touched.
    assert!(cache.peek(page(1).0).is_none());
    assert_eq!(
        (1..=READ_NAVIGATION_CACHE_PAGES)
            .filter(|index| cache.peek(page(*index).0).is_some())
            .count(),
        READ_NAVIGATION_CACHE_PAGES - 1
    );
}
