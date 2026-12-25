//! A `commit.diff` page of large files stays within its limit of memory
//! (layerfs-project#448): it gathers up to 64 rows, but reads their contents
//! at most 128 KiB at a time. Its memo keeps the last 256 objects, as it did
//! when each row's contents were read alone; read all together, the page's
//! contents would be in memory twice. A binary of its own: it counts the
//! heap of the whole process.
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

#[allow(dead_code)]
#[path = "../support/installed_store.rs"]
mod installed;
#[allow(dead_code)]
#[path = "../support/sdk.rs"]
mod support;

use layerfs_protocol::sdk::SdkValue;
use support::{paths, write, Fixture};

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
struct Counted;
unsafe impl std::alloc::GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        let ptr = unsafe { std::alloc::System.alloc(layout) };
        if !ptr.is_null() {
            let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
            PEAK.fetch_max(live, Relaxed);
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        unsafe { std::alloc::System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Relaxed);
    }
}
#[global_allocator]
static ALLOCATOR: Counted = Counted;

const FILES: usize = 60;
const BYTES: usize = 120_000;
/// What a page may hold besides the contents its memo keeps: the pack, group
/// and value caches of one demand (3 MiB), 128 KiB of contents twice, the
/// decode arena, and the pages of a small tree.
const BESIDES: usize = 6 * 1024 * 1024;

/// Text no other file shares a part with, so that nothing is stored as a
/// difference or packed small.
fn text(seed: u64) -> String {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut text = String::with_capacity(BYTES + 17);
    while text.len() < BYTES {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        text.push_str(&format!("{state:016x}\n"));
    }
    text
}

#[test]
fn a_page_of_large_files_reads_their_contents_a_part_at_a_time() {
    let path = |n: usize| format!("f{n:03}");
    let fixture = Fixture::new("diff-page-memory", |source| {
        for n in 0..FILES {
            std::fs::write(source.join(path(n)), text(n as u64 + 1)).unwrap();
        }
        FILES
    });
    fixture.fork("work");
    for part in (0..FILES).collect::<Vec<_>>().chunks(20) {
        let changes = part
            .iter()
            .map(|n| write(&format!("/{}", path(*n)), text((n + 1_000) as u64)))
            .collect();
        fixture.apply("work", changes);
    }
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let page = fixture.call(
        "commit.diff",
        vec![
            ("from", SdkValue::text("main")),
            ("ref", SdkValue::text("work")),
            ("limit", SdkValue::Int(100)),
        ],
    );
    let peak = PEAK.load(Relaxed) - before;
    assert_eq!(paths(&page).len(), FILES);
    let contents = 2 * FILES * BYTES;
    println!("DIFF_PAGE_MEMORY contents={contents} peak={peak}");
    assert!(peak <= contents + BESIDES, "{peak} for {contents} bytes");
}
