//! A full directory memo must not allocate even an empty entry for a new directory.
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
