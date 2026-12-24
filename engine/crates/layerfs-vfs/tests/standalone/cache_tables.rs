//! The object cache gives back the memory of evicted entries. It finds bodies
//! and file lengths in hash tables, and such a table keeps by itself the size
//! its entries once needed. Here one kind of entry fills the allowance of a
//! daemon and the other kind then evicts all of them: the cache must hold no
//! more than one that was filled with the second kind alone. A counting global
//! allocator observes that from outside; nothing else runs in this program.
use layerfs_content::{AuthenticatedObjects, ContentResult, ObjectId};
use layerfs_vfs::{CanonicalClient, FileLengths, WorkspaceResult};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::{
        atomic::{AtomicU32, AtomicUsize, Ordering},
        Arc,
    },
};

/// Counts the bytes in use; every other behaviour is the system allocator's.
struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);

// SAFETY: the counter is the only addition; allocation itself is forwarded
// unchanged to the system allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size(), Ordering::Relaxed);
        // SAFETY: forwarded unchanged.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: forwarded unchanged.
        unsafe { System.dealloc(pointer, layout) }
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        LIVE.fetch_add(new_size, Ordering::Relaxed);
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: forwarded unchanged.
        unsafe { System.realloc(pointer, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const ALLOWANCE: usize = 64 * 1024 * 1024;
/// What the two caches may differ by. A table of either kind that kept its
/// size would be 6 MiB or 25 MiB.
const SLACK: usize = 1024 * 1024;

/// Answers every length, and the body whose number was asked for last.
#[derive(Default)]
struct Upstream(AtomicU32);
fn body(n: u32) -> Vec<u8> {
    let mut body = vec![b'b'; 500];
    body[496..].copy_from_slice(&n.to_be_bytes());
    body
}
impl AuthenticatedObjects for Upstream {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        assert_eq!(ids.len(), 1);
        Ok(vec![body(self.0.load(Ordering::Relaxed))])
    }
}
impl FileLengths for Upstream {
    fn file_length(&self, _: ObjectId) -> WorkspaceResult<u64> {
        Ok(7)
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Lengths,
    Bodies,
}
/// The bytes a cache holds after it was filled with each kind in turn, more
/// entries than its allowance has room for.
fn held(kinds: &[Kind]) -> usize {
    let before = LIVE.load(Ordering::Relaxed);
    let upstream = Arc::new(Upstream::default());
    let client = CanonicalClient::with_lengths(upstream.clone(), upstream.clone(), ALLOWANCE);
    for kind in kinds {
        match kind {
            Kind::Lengths => {
                for n in 0..300_000_u32 {
                    let id = ObjectId::for_bytes(&n.to_be_bytes());
                    assert_eq!(client.file_length(id).unwrap(), 7);
                }
            }
            Kind::Bodies => {
                for n in 0..120_000 {
                    upstream.0.store(n, Ordering::Relaxed);
                    let id = ObjectId::for_bytes(&body(n));
                    client.read_canonical_batch(&[id]).unwrap();
                }
            }
        }
        // It is full, and holds this kind alone.
        let work = client.diagnostics().unwrap();
        assert!(work.charged_cache_bytes > ALLOWANCE - 1_024, "{work:?}");
        let (bodies, lengths) = (work.cached_objects != 0, work.file_lengths != 0);
        assert_eq!(
            (bodies, lengths),
            (*kind == Kind::Bodies, *kind == Kind::Lengths)
        );
    }
    LIVE.load(Ordering::Relaxed) - before
}

#[test]
fn a_cache_gives_back_the_memory_of_evicted_entries() {
    for (first, second) in [(Kind::Lengths, Kind::Bodies), (Kind::Bodies, Kind::Lengths)] {
        let (alone, after) = (held(&[second]), held(&[first, second]));
        println!("CACHE_TABLES {second:?} alone={alone} after {first:?}={after}");
        assert!(
            after <= alone + SLACK,
            "{after} bytes for {second:?}, {alone} without {first:?}"
        );
        assert!(alone <= ALLOWANCE + SLACK, "{alone} bytes for {second:?}");
    }
}
