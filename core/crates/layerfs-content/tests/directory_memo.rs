//! Allocation checks for the directory memo and grouped lookups.
mod support;
use layerfs_content::compare::DirectoryMemo;
use layerfs_content::filesystem::{DirectoryRoot, PathName};
use layerfs_content::ObjectId;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

struct Counting;

// SAFETY: this allocator only observes allocations from the calling thread.
// All allocation and deallocation operations are forwarded unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
        // SAFETY: the caller's layout is passed unchanged to the system allocator.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: the system allocator allocated this pointer with this layout.
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[test]
fn a_full_memo_adds_no_directory() {
    let mut memo = DirectoryMemo::new(1);
    let name = PathName::new("a").unwrap();
    let first = DirectoryRoot(ObjectId::for_bytes(b"first"));
    assert!(memo.insert(first, name.clone(), Some(1)));
    assert!(memo.insert(first, name.clone(), Some(1)), "already kept");
    for n in 0..64u8 {
        let other = DirectoryRoot(ObjectId::for_bytes(&[n]));
        let missed = name.clone();
        let before = ALLOCATIONS.get();
        let kept = memo.insert(other, missed, None);
        let after = ALLOCATIONS.get();
        assert!(!kept);
        assert_eq!(after, before, "miss {n} allocated in a full memo");
        assert_eq!(memo.get(other, &name), None);
    }
    assert_eq!(memo.len(), 1);
    assert_eq!(memo.get(first, &name), Some(Some(1)));
}

#[test]
fn a_full_memo_does_not_clone_a_missed_path_component() {
    use layerfs_content::compare::{AcrossWork, PathAcross, PathAnswer};
    use layerfs_content::filesystem::FilesystemRootId;

    let session = support::filesystem::Session::new(1).unwrap();
    let roots = [FilesystemRootId(session.root)];
    let count = |name: &str| {
        let mut path = PathAcross::new(vec![PathName::new(name).unwrap()], true);
        let mut memo = DirectoryMemo::new(0);
        let mut work = AcrossWork::default();
        let before = ALLOCATIONS.get();
        let found = path
            .resolve(&session.store, &roots, &mut memo, &mut work)
            .unwrap();
        let allocations = ALLOCATIONS.get() - before;
        assert_eq!(found[0].answer, PathAnswer::Absent);
        assert!(memo.is_empty());
        (allocations, work)
    };
    assert_eq!(count("a"), count(&"b".repeat(255)));
}

#[test]
fn grouped_lookups_borrow_long_names() {
    use layerfs_content::filesystem::tree::entries::TreeTable;

    let session = support::filesystem::Session::new(1).unwrap();
    let tree = TreeTable::from_root(session.value);
    // The directory is empty, so only the request names differ in length.
    // A clone of an inline name allocates nothing, a longer one allocates.
    let count = |len, name: &str| {
        let names = vec![(1, PathName::new(name).unwrap()); len];
        let before = ALLOCATIONS.get();
        let found = tree.lookups(&session.store, &names).unwrap();
        let allocations = ALLOCATIONS.get() - before;
        assert_eq!(found, vec![None; len]);
        allocations
    };
    for len in [1, 255, 256, 257, 1_024] {
        assert_eq!(count(len, "a"), count(len, &"b".repeat(255)), "{len} names");
    }
}

#[test]
fn listing_uses_the_same_allocations_as_already_contiguous_names() {
    use layerfs_content::filesystem::tree::directory::{
        encode_directory_page, lookup_many, DirectoryPage, DirectoryReadWork, ListingPage,
    };
    use layerfs_content::{AuthenticatedObjects, ContentResult};

    struct Leaf(Vec<u8>);
    impl AuthenticatedObjects for Leaf {
        fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
            assert_eq!(ids.len(), 1);
            Ok(vec![self.0.clone()])
        }
    }

    let names: Vec<_> = (0..64)
        .map(|i| PathName::new(&format!("name-longer-than-inline-{i:02}")).unwrap())
        .collect();
    let listing = ListingPage {
        entries: names.iter().cloned().zip(1..).collect(),
        continuation: names.last().cloned(),
    };
    let entries = names.iter().step_by(2).cloned().zip(100..).collect();
    let reader = Leaf(encode_directory_page(&DirectoryPage::Leaf { entries }).unwrap());
    let root = DirectoryRoot(ObjectId::for_bytes(&reader.0));
    let mut direct = DirectoryReadWork::default();
    let mut borrowed = DirectoryReadWork::default();
    let start = ALLOCATIONS.get();
    let expected = lookup_many(&reader, root, &names, &mut direct).unwrap();
    let middle = ALLOCATIONS.get();
    let actual = listing.lookup_in(&reader, root, &mut borrowed).unwrap();
    let end = ALLOCATIONS.get();
    assert_eq!(actual, expected);
    assert_eq!(borrowed, direct);
    assert_eq!(end - middle, middle - start);
}

#[test]
fn checking_resident_rows_allocates_only_the_source_cursors() {
    use layerfs_content::filesystem::construction::input::RowSource;
    use layerfs_content::filesystem::{check_input, scope_for_seed, FilesystemInput};

    let input = FilesystemInput {
        base: None,
        scope: scope_for_seed([3; 32]),
        root_serial: 1,
        directories: &[],
        inodes: &[],
        new_inodes: &[1],
        resources: Default::default(),
    };
    let before = ALLOCATIONS.get();
    drop(input.directories().unwrap());
    drop(input.inodes().unwrap());
    drop(input.new_inodes().unwrap());
    let opened = ALLOCATIONS.get();
    check_input(&input).unwrap();
    let checked = ALLOCATIONS.get();
    assert_eq!(checked - opened, opened - before);
}

#[test]
fn a_warm_serial_walk_allocates_nothing_between_leaves() {
    use layerfs_content::filesystem::tree::directory::{build_directory, visit_serials};
    use layerfs_content::filesystem::tree::pages::decoded::{DecodedPages, DECODED_PAGE_BYTES};
    use layerfs_content::{AuthenticatedObjects, ContentResult};
    use support::filesystem::{with_objects, TreeStore};

    struct Cached(TreeStore, DecodedPages);
    impl AuthenticatedObjects for Cached {
        fn decoded_pages(&self) -> Option<&DecodedPages> {
            Some(&self.1)
        }
        fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
            self.0.read_canonical_batch(ids)
        }
    }

    let mut reader = Cached(TreeStore::new(), DecodedPages::new(DECODED_PAGE_BYTES));
    let (root, _) = with_objects(&mut reader.0, |objects| {
        let names = (1..=1_500).map(|i| Ok((PathName::new(&format!("entry-{i:05}"))?, i)));
        build_directory(objects, names)
    })
    .unwrap();
    visit_serials(&reader, root, |_| Ok(())).unwrap();
    let warm = reader.1.work();
    assert!(warm.pages > 2);

    // The single branch has queued all leaf summaries before the first row.
    let mut first = None;
    let mut count = 0;
    visit_serials(&reader, root, |serial| {
        first.get_or_insert_with(|| ALLOCATIONS.get());
        count += 1;
        assert_eq!(serial, count);
        Ok(())
    })
    .unwrap();
    assert_eq!(Some(ALLOCATIONS.get()), first);
    assert_eq!(count, 1_500);
    let after = reader.1.work();
    assert_eq!(after.hits - warm.hits, warm.pages as u64);
    assert_eq!(after.misses, warm.misses);
}
