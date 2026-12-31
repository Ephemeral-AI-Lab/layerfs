//! `workspace.list` holds only a row's fields of each record it keeps: a
//! record's unknown fields are not kept, so what it holds stays within its
//! page budget however wide they are. Its own binary, as it counts the
//! process's allocations of one size.
use layerfs_home::disk::{paths, write_record};
use layerfs_protocol::sdk::SdkValue;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

/// The size of each record's unknown text, and of no other allocation.
const WIDE: usize = 48_001;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

struct Counted;
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if layout.size() == WIDE && !ptr.is_null() {
            PEAK.fetch_max(LIVE.fetch_add(1, SeqCst) + 1, SeqCst);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if layout.size() == WIDE {
            LIVE.fetch_sub(1, SeqCst);
        }
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOC: Counted = Counted;

#[test]
fn unknown_record_fields_are_not_held() {
    let home = std::env::temp_dir().join(format!("layerfs-list-held-{}", std::process::id()));
    std::fs::create_dir(&home).unwrap();
    layerfs_home::disk::open(&home).unwrap();
    for i in 0..32 {
        let file = paths::workspace_dir(&home, "s").join(format!("{i:064x}.json"));
        let record = SdkValue::map([
            ("name", SdkValue::Text(format!("w{i:03}"))),
            ("id", SdkValue::Text(format!("{i:064x}"))),
            ("store", SdkValue::text("store")),
            ("project", SdkValue::text("p")),
            ("extension", SdkValue::Text("x".repeat(WIDE))),
        ]);
        write_record(&file, &record).unwrap();
    }
    assert_eq!(LIVE.load(SeqCst), 0);
    PEAK.store(0, SeqCst);
    let args = SdkValue::map([
        ("sandboxes", SdkValue::List(vec![SdkValue::text("s")])),
        ("limit", SdkValue::Int(100)),
    ]);
    let page = layerfs_workspace::list::in_worker(&home, &args).unwrap();
    let peak = PEAK.load(SeqCst);
    std::fs::remove_dir_all(&home).unwrap();
    let Some(SdkValue::List(items)) = page.get("items") else {
        panic!("{page:?}");
    };
    assert_eq!(items.len(), 32);
    // the page budget's worth, and a few copies of the record being read
    assert!(peak <= 2 * 65536 / WIDE + 3, "{peak} unknown texts at once");
}
