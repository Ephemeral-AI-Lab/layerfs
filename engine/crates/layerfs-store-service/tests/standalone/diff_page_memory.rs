//! A `commit.diff` page of large files stays within its limit of memory
//! (layerfs-project#448): it gathers up to 64 rows, but reads their contents
//! at most 128 KiB at a time. Its memo keeps the last 256 objects, as it did
//! when each row's contents were read alone; read all together, the page's
//! contents would be in memory twice. And `file.grep` of a long literal
//! needs a few times the literal, not an expression made of it (#412). A
//! binary of its own: it counts the heap of the whole process, for one test
//! after the other.
use std::sync::{
    atomic::{AtomicUsize, Ordering::Relaxed},
    Mutex, PoisonError,
};

#[allow(dead_code)]
#[path = "../support/installed_store.rs"]
mod installed;
#[allow(dead_code)]
#[path = "../support/sdk.rs"]
mod support;

use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::filesystem::text::grep::Options;
use support::{paths, write, Fixture};

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
// An odd length below a window identifies a full copy of this fixture.
const BINARY_LEN: usize = 120_017;
static FULL_BUFFERS: AtomicUsize = AtomicUsize::new(0);
struct Counted;
unsafe impl std::alloc::GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        let ptr = unsafe { std::alloc::System.alloc(layout) };
        if !ptr.is_null() {
            if layout.size() == BINARY_LEN {
                FULL_BUFFERS.fetch_add(1, Relaxed);
            }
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
static TURN: Mutex<()> = Mutex::new(());

/// What `run` answers, and the most bytes it held at once.
fn peak<T>(run: impl FnOnce() -> T) -> (T, usize) {
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let answer = run();
    (answer, PEAK.load(Relaxed) - before)
}

/// Rejecting a NUL in a preview must not reread the same bytes through
/// the scan. Count complete buffers, including the scan's own scratch.
#[test]
fn a_binary_preview_does_not_also_scan_the_file() {
    let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    let copies = |label, show| {
        let fixture = Fixture::new(label, |source| {
            std::fs::write(source.join("binary"), vec![0; BINARY_LEN]).unwrap();
            1
        });
        fixture.fork("work");
        FULL_BUFFERS.store(0, Relaxed);
        let refusal = fixture
            .try_call(
                "file.edit",
                vec![
                    ("branch", SdkValue::text("work")),
                    ("path", SdkValue::text("/binary")),
                    ("oldText", SdkValue::text("a")),
                    ("newText", SdkValue::text("b")),
                    ("showChanges", SdkValue::Bool(show)),
                ],
            )
            .unwrap_err();
        let buffers = FULL_BUFFERS.load(Relaxed);
        assert_eq!(refusal.code, "Binary");
        fixture.cleanup();
        buffers
    };
    let scan = copies("binary-scan", false);
    let preview = copies("binary-preview", true);
    assert!(
        scan > 0 && preview <= scan,
        "preview {preview}, scan {scan}"
    );
}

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
    let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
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
    let fields = vec![
        ("from", SdkValue::text("main")),
        ("ref", SdkValue::text("work")),
        ("limit", SdkValue::Int(100)),
    ];
    let (page, peak) = peak(|| fixture.call("commit.diff", fields));
    assert_eq!(paths(&page).len(), FILES);
    let contents = 2 * FILES * BYTES;
    println!("DIFF_PAGE_MEMORY contents={contents} peak={peak}");
    assert!(peak <= contents + BESIDES, "{peak} for {contents} bytes");
}

#[test]
fn a_long_literal_is_searched_for_without_an_expression_made_of_it() {
    let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    let fixture = Fixture::new("grep-literal-memory", |source| {
        std::fs::write(source.join("a"), "a small file\n").unwrap();
        1
    });
    let pattern = "abcdefg ".repeat(128 << 10);
    for fold in [false, true] {
        let fields = [
            ("branch", SdkValue::text("main")),
            ("pattern", SdkValue::text(&pattern)),
            ("ignoreCase", SdkValue::Bool(fold)),
        ];
        let (reply, call) = peak(|| fixture.call("file.grep", fields.to_vec()));
        assert!(support::items(&reply).is_empty());
        // As on PostgreSQL, where whole texts are searched first.
        let args = SdkValue::map(fields);
        let (_, options) = peak(|| Options::of(&args, &pattern, true).unwrap());
        println!("GREP_LITERAL_MEMORY fold={fold} call={call} options={options}");
        assert!(call <= 3 * pattern.len(), "{call} for the call");
        assert!(options <= pattern.len(), "{options} for its options");
    }
    fixture.cleanup();
}

/// The no-op still scans the whole file and reports every match. A table
/// of all offsets alone would occupy eight bytes per byte of input.
#[test]
fn dense_edits_count_across_windows_with_bounded_scratch() {
    let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    let sizes = [256 << 10, 1 << 20, 2 << 20];
    let fixture = Fixture::new("edit-offsets", |source| {
        for n in sizes {
            std::fs::write(source.join(n.to_string()), vec![b'x'; n]).unwrap();
        }
        sizes.len()
    });
    fixture.fork("work");
    let mut largest = 0;
    for n in sizes {
        let fields = vec![
            ("branch", SdkValue::text("work")),
            ("path", SdkValue::text(format!("/{n}"))),
            ("oldText", SdkValue::text("x")),
            ("newText", SdkValue::text("x")),
            ("replaceAll", SdkValue::Bool(true)),
        ];
        let (result, bytes) = peak(|| fixture.call("file.edit", fields));
        assert_eq!(result.get_text("kind"), Some("UpToDate"));
        assert_eq!(result.get_int("replaced"), Some(n as i64));
        eprintln!("{n} matches: {bytes} peak allocated bytes");
        largest = largest.max(bytes);
    }
    fixture.cleanup();
    // Allow the usual read caches plus two windows of offsets.
    assert!(
        largest <= BESIDES + 16 * layerfs_overlay::READ_WINDOW,
        "{largest}"
    );
}
