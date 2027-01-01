//! Deterministic multi-slice tests counting 16 MiB encode workspace creation
//! and release across success, two-object ticket-before-borrow, cancellation,
//! accept/provider failure, prepared-tail, concurrent Saves, and skipped Saves
//! (#519).
//!
//! Each scenario runs in a fresh child process so the process-global encode
//! worker pool, `IDLE_ENCODE`, and allocator counters start at zero.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Barrier,
};
use std::time::{Duration, Instant};

use layerfs_content::{FinalizedConsumer, FinalizedObject, ObjectId, ObjectRole};
use layerfs_storage::encoding::ENCODE_WORKSPACE_BYTES;
use layerfs_storage::port::PersistenceError;
use layerfs_storage::{Storage, StoragePolicy};

#[path = "support/memory_metadata.rs"]
mod metadata;
#[path = "support/mod.rs"]
mod support;

struct CountingAlloc;

static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static DEALLOCS: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK_LIVE: AtomicUsize = AtomicUsize::new(0);

fn note_alloc() {
    ALLOCS.fetch_add(1, Ordering::AcqRel);
    let live = LIVE.fetch_add(1, Ordering::AcqRel) + 1;
    PEAK_LIVE.fetch_max(live, Ordering::AcqRel);
}

fn note_dealloc() {
    DEALLOCS.fetch_add(1, Ordering::AcqRel);
    LIVE.fetch_sub(1, Ordering::AcqRel);
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() && layout.size() == ENCODE_WORKSPACE_BYTES {
            note_alloc();
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() && layout.size() == ENCODE_WORKSPACE_BYTES {
            note_alloc();
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let out = unsafe { System.realloc(ptr, layout, new_size) };
        if !out.is_null() {
            let was = layout.size() == ENCODE_WORKSPACE_BYTES;
            let now = new_size == ENCODE_WORKSPACE_BYTES;
            if !was && now {
                note_alloc();
            } else if was && !now {
                note_dealloc();
            }
        }
        out
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if layout.size() == ENCODE_WORKSPACE_BYTES {
            note_dealloc();
        }
        unsafe { System.dealloc(ptr, layout) };
    }
}

const SCENARIO_ENV: &str = "LFS_SAVE_SCRATCH_SCENARIO";
const FILE_BYTES: usize = 128 * 1024 - 1;
// Each 128 KiB WholeFile object is 131,094 canonical bytes, so 31 fit in the
// 4 MiB - 1 wave limit (4,063,914 B) and the 32nd drains the wave; 33 ensures
// each group triggers a wave drain plus carryover.
const OBJECTS_PER_WAVE: usize = 33;

fn max_workers() -> usize {
    std::thread::available_parallelism()
        .map_or(1, usize::from)
        .saturating_sub(2)
        .clamp(1, 8)
}

fn pool_enabled() -> bool {
    max_workers() >= 2
}

fn payloads(count: usize, seed: usize, size: usize) -> Vec<FinalizedObject> {
    support::noise_at(size.saturating_mul(seed), size * count)
        .chunks_exact(size)
        .map(|bytes| {
            FinalizedObject::new(
                ObjectRole::WholeFile,
                support::assembled_small_object(bytes),
            )
            .expect("whole-file object")
        })
        .collect()
}

fn reads_back(store: &Arc<metadata::MemoryMetadata>, objects: &[FinalizedObject]) {
    let storage = Storage::new(store.clone()).expect("reader storage");
    let reader = storage.reader().expect("reader");
    for chunk in objects.chunks(128) {
        let ids: Vec<_> = chunk.iter().map(FinalizedObject::id).collect();
        let got = reader.read_objects(&ids).expect("read objects");
        let expected: Vec<_> = chunk.iter().map(|o| o.canonical().to_vec()).collect();
        assert!(got == expected, "exported canonical bytes differ");
    }
    let state = store.state.lock().expect("store state");
    for object in objects {
        assert!(
            state.objects.contains_key(&object.id()),
            "missing object {}",
            object.id()
        );
    }
}

fn wait_live(target: usize) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while LIVE.load(Ordering::Acquire) != target && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        LIVE.load(Ordering::Acquire),
        target,
        "live 16 MiB regions (allocs={}, deallocs={}, peak={})",
        ALLOCS.load(Ordering::Acquire),
        DEALLOCS.load(Ordering::Acquire),
        PEAK_LIVE.load(Ordering::Acquire),
    );
}

fn last_profile(storage: &Storage) -> layerfs_storage::save::SaveProfile {
    let history = storage.save_work();
    history.recent[(history.completed as usize - 1) % 4].selection
}

fn run_in_child(test_name: &str, scenario: &str) {
    if std::env::var(SCENARIO_ENV).as_deref() == Ok(scenario) {
        return match scenario {
            "small_multi_slice" => check_multi_slice(2),
            "large_multi_slice" => check_multi_slice(20),
            "two_objects" => check_two_objects_ticket_before_borrow(),
            "cancel" => check_cancellation(),
            "fail_accept" => check_accept_failure(),
            "fail_provider" => check_provider_error_release(),
            "prepared_tail" => check_prepared_tail_release(),
            "concurrent" => check_concurrent_saves(),
            "small_and_dup" => check_small_and_duplicate_saves(),
            "paused_save_idle_pool" => check_paused_save_idle_pool(),
            other => panic!("unknown scenario {other}"),
        };
    }
    let output = std::process::Command::new(std::env::current_exe().expect("current_exe"))
        .args(["--exact", test_name, "--nocapture"])
        .env(SCENARIO_ENV, scenario)
        .output()
        .expect("spawn child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "scenario {scenario} failed:\n{stdout}\n{stderr}"
    );
}

fn check_multi_slice(waves: usize) {
    let store = Arc::new(metadata::MemoryMetadata::default());
    let storage = Storage::new(store.clone()).expect("storage");
    let objects = payloads(waves * OBJECTS_PER_WAVE, waves, FILE_BYTES);
    let save = storage.begin_save().expect("begin_save");
    let mut sink = save.captured_sink();
    for object in &objects {
        sink.accept(object.clone()).expect("accept");
    }
    let outcome = save.finish().expect("finish");
    assert_eq!(outcome.inserted, objects.len() as u64);
    if pool_enabled() {
        let profile = last_profile(&storage);
        assert!(
            profile.index.ahead_by_workers > 0,
            "waves={waves}: encode workers did not run ({:?})",
            profile.index
        );
    }
    wait_live(1);
    let allocs = ALLOCS.load(Ordering::Acquire);
    let deallocs = DEALLOCS.load(Ordering::Acquire);
    let cap = if pool_enabled() { max_workers() + 1 } else { 1 };
    assert!(
        (1..=cap).contains(&allocs),
        "waves={waves}: expected 1..={cap} 16 MiB allocs, got {allocs} (deallocs={deallocs})"
    );
    assert_eq!(
        deallocs,
        allocs - 1,
        "waves={waves}: every worker region released"
    );
    reads_back(&store, &objects);
}

fn check_two_objects_ticket_before_borrow() {
    let store = Arc::new(metadata::MemoryMetadata::default());
    store.state.lock().expect("state").policy = StoragePolicy::new(1, 512 * 1024, 8, 4);
    let storage = Storage::new(store.clone()).expect("storage");
    let objects = payloads(2, 7, 300 * 1024);
    let save = storage.begin_save().expect("begin_save");
    for object in &objects {
        save.accept(object.clone()).expect("accept");
    }
    let outcome = save.finish().expect("finish");
    assert_eq!(outcome.inserted, 2);
    wait_live(1);
    let allocs = ALLOCS.load(Ordering::Acquire);
    let limit = if pool_enabled() {
        1 + 2.min(max_workers())
    } else {
        1
    };
    assert!(
        allocs <= limit,
        "2-object slice allocated {allocs} 16 MiB regions, expected <= {limit}"
    );
    assert_eq!(DEALLOCS.load(Ordering::Acquire), allocs - 1);
    reads_back(&store, &objects);
    // Concurrent 2-object slice + multi-object Save complete without starvation
    // when cold workers skip work_budget-exhausted slices in Jobs::next_slice.
    let store2 = Arc::new(metadata::MemoryMetadata::default());
    store2.state.lock().expect("state").policy = StoragePolicy::new(1, 512 * 1024, 8, 4);
    let barrier = Arc::new(Barrier::new(2));
    let small_objs = payloads(2, 31, 300 * 1024);
    let wide_objs = payloads(OBJECTS_PER_WAVE, 37, FILE_BYTES);
    std::thread::scope(|scope| {
        let s = store2.clone();
        let b = barrier.clone();
        let objs = &small_objs;
        scope.spawn(move || {
            let st = Storage::new(s).expect("storage small");
            let sv = st.begin_save().expect("begin small");
            b.wait();
            for o in objs {
                sv.accept(o.clone()).expect("accept small");
            }
            sv.finish().expect("finish small");
        });
        let s = store2.clone();
        let b = barrier.clone();
        let objs = &wide_objs;
        scope.spawn(move || {
            let st = Storage::new(s).expect("storage wide");
            let sv = st.begin_save().expect("begin wide");
            b.wait();
            for o in objs {
                sv.accept(o.clone()).expect("accept wide");
            }
            sv.finish().expect("finish wide");
        });
    });
    wait_live(1);
    let total_allocs = ALLOCS.load(Ordering::Acquire);
    assert_eq!(DEALLOCS.load(Ordering::Acquire), total_allocs - 1);
    reads_back(&store2, &small_objs);
    reads_back(&store2, &wide_objs);
}

fn check_cancellation() {
    let store = Arc::new(metadata::MemoryMetadata::default());
    let storage = Storage::new(store.clone()).expect("storage");
    let first = payloads(2 * OBJECTS_PER_WAVE, 3, FILE_BYTES);
    {
        let save = storage.begin_save().expect("begin_save");
        for object in &first {
            save.accept(object.clone()).expect("accept");
        }
        // Dropped unfinished (cancellation).
    }
    wait_live(1);
    let after_cancel = ALLOCS.load(Ordering::Acquire);
    let cap = if pool_enabled() { max_workers() + 1 } else { 1 };
    assert!(after_cancel <= cap, "after_cancel={after_cancel}");
    assert_eq!(DEALLOCS.load(Ordering::Acquire), after_cancel - 1);
    // Wave 1 (31 objects) was published before cancellation; tail objects were not.
    let published = store.state.lock().expect("state").objects.len();
    assert!(
        published > 0 && published < first.len(),
        "expected partial publication on cancellation, got {published}/{}",
        first.len()
    );
    // Subsequent Save reuses IDLE_ENCODE and completes cleanly.
    let second = payloads(OBJECTS_PER_WAVE, 9, FILE_BYTES);
    let save = storage.begin_save().expect("begin_save");
    for object in &second {
        save.accept(object.clone()).expect("accept");
    }
    save.finish().expect("finish");
    wait_live(1);
    let after_second = ALLOCS.load(Ordering::Acquire);
    let max_total = if pool_enabled() {
        after_cancel + max_workers()
    } else {
        1
    };
    assert!(
        after_second <= max_total,
        "after_second={after_second} exceeded {max_total}"
    );
    assert_eq!(DEALLOCS.load(Ordering::Acquire), after_second - 1);
    reads_back(&store, &second);
}

fn check_accept_failure() {
    let store = Arc::new(metadata::MemoryMetadata::default());
    let storage = Storage::new(store.clone()).expect("storage");
    let objects = payloads(3 * OBJECTS_PER_WAVE, 5, FILE_BYTES);
    let save = storage.begin_save().expect("begin_save");
    let mut failed = false;
    for (idx, object) in objects.iter().enumerate() {
        if idx == 2 * OBJECTS_PER_WAVE {
            store.state.lock().expect("state").fail_register =
                Some(PersistenceError::BackendUnavailable);
        }
        if save.accept(object.clone()).is_err() {
            failed = true;
            break;
        }
    }
    assert!(failed, "expected publish failure on wave 3");
    // Worker regions release even while the failed Save stays alive:
    // only the Save thread region (and 1 F-043 idle region if workers ran) remain.
    let expected_live = if ALLOCS.load(Ordering::Acquire) >= 2 {
        2
    } else {
        1
    };
    wait_live(expected_live);
    drop(save);
    wait_live(1);
    let allocs = ALLOCS.load(Ordering::Acquire);
    let cap = if pool_enabled() { max_workers() + 1 } else { 1 };
    assert!(allocs <= cap, "allocs={allocs}");
    assert_eq!(DEALLOCS.load(Ordering::Acquire), allocs - 1);
}

fn check_provider_error_release() {
    let store = Arc::new(metadata::MemoryMetadata::default());
    let storage = Storage::new(store.clone()).expect("storage");
    let objects = payloads(2 * OBJECTS_PER_WAVE, 17, FILE_BYTES);
    let save = storage.begin_save().expect("begin_save");
    for object in &objects {
        save.accept(object.clone()).expect("accept");
    }
    // Missing object read makes the Save terminal and must release ahead_pool.
    let missing = ObjectId::from_bytes(&[0x42; 32]).expect("id");
    assert!(save.read_objects(&[missing]).is_err());
    let expected_live = if ALLOCS.load(Ordering::Acquire) >= 2 {
        2
    } else {
        1
    };
    wait_live(expected_live);
    drop(save);
    wait_live(1);
    let allocs = ALLOCS.load(Ordering::Acquire);
    let cap = if pool_enabled() { max_workers() + 1 } else { 1 };
    assert!(allocs <= cap, "allocs={allocs}");
    assert_eq!(DEALLOCS.load(Ordering::Acquire), allocs - 1);
}

fn check_prepared_tail_release() {
    let store = Arc::new(metadata::MemoryMetadata::default());
    let storage = Storage::new(store.clone()).expect("storage");
    let objects = payloads(2 * OBJECTS_PER_WAVE, 11, FILE_BYTES);
    let save = storage.begin_save().expect("begin_save");
    for object in &objects {
        save.accept(object.clone()).expect("accept");
    }
    let tail = save.finish_prepared().expect("finish_prepared");
    // Worker regions release right after final prepare, while tail lives.
    let expected_live = if ALLOCS.load(Ordering::Acquire) >= 2 {
        2
    } else {
        1
    };
    wait_live(expected_live);
    drop(tail);
    wait_live(1);
    let allocs_first = ALLOCS.load(Ordering::Acquire);
    let cap = if pool_enabled() { max_workers() + 1 } else { 1 };
    assert!(allocs_first <= cap, "allocs_first={allocs_first}");
    assert_eq!(DEALLOCS.load(Ordering::Acquire), allocs_first - 1);
    let repair = payloads(OBJECTS_PER_WAVE, 13, FILE_BYTES);
    let save = storage.begin_save().expect("begin_save");
    for object in &repair {
        save.accept(object.clone()).expect("accept");
    }
    save.finish().expect("finish");
    wait_live(1);
    reads_back(&store, &repair);
}

fn check_concurrent_saves() {
    let store = Arc::new(metadata::MemoryMetadata::default());
    let writers = 4;
    let waves_each = 4;
    let barrier = Arc::new(Barrier::new(writers));
    let sets: Vec<Vec<FinalizedObject>> = (0..writers)
        .map(|w| payloads(waves_each * OBJECTS_PER_WAVE, 100 + w * 10, FILE_BYTES))
        .collect();
    let worker_encoded = std::sync::atomic::AtomicU64::new(0);
    std::thread::scope(|scope| {
        for objects in &sets {
            let store = store.clone();
            let barrier = barrier.clone();
            let worker_encoded = &worker_encoded;
            scope.spawn(move || {
                let storage = Storage::new(store).expect("storage");
                let save = storage.begin_save().expect("begin_save");
                for (idx, object) in objects.iter().enumerate() {
                    save.accept(object.clone()).expect("accept");
                    if idx == OBJECTS_PER_WAVE {
                        barrier.wait();
                    }
                }
                save.finish().expect("finish");
                worker_encoded.fetch_add(
                    last_profile(&storage).index.ahead_by_workers,
                    Ordering::Relaxed,
                );
            });
        }
    });
    if pool_enabled() {
        assert!(
            worker_encoded.load(Ordering::Acquire) > 0,
            "expected concurrent Saves to use encode workers"
        );
    }
    wait_live(1);
    let allocs = ALLOCS.load(Ordering::Acquire);
    let peak = PEAK_LIVE.load(Ordering::Acquire);
    let cap = if pool_enabled() {
        writers + max_workers()
    } else {
        writers
    };
    assert!(
        peak <= cap,
        "peak={peak} exceeded writers+max_workers={cap}"
    );
    assert!(
        allocs <= cap,
        "allocs={allocs} exceeded writers+max_workers={cap}"
    );
    assert_eq!(DEALLOCS.load(Ordering::Acquire), allocs - 1);
    for objects in &sets {
        reads_back(&store, objects);
    }
}

fn check_small_and_duplicate_saves() {
    let store = Arc::new(metadata::MemoryMetadata::default());
    store.state.lock().expect("state").policy = StoragePolicy::new(1, 1024 * 1024, 8, 4);
    let storage = Storage::new(store.clone()).expect("storage");
    let small = payloads(3, 1, FILE_BYTES);
    let save = storage.begin_save().expect("begin_save");
    for object in &small {
        save.accept(object.clone()).expect("accept");
    }
    save.finish().expect("finish");
    let single_large = payloads(1, 2, 600 * 1024);
    let save = storage.begin_save().expect("begin_save");
    save.accept(single_large[0].clone()).expect("accept");
    save.finish().expect("finish");
    let dup = FinalizedObject::new(
        ObjectRole::WholeFile,
        support::assembled_small_object(&vec![0xff_u8; FILE_BYTES]),
    )
    .expect("dup");
    let save = storage.begin_save().expect("begin_save");
    for _ in 0..100 {
        save.accept(dup.clone()).expect("accept");
    }
    save.finish().expect("finish");
    assert_eq!(ALLOCS.load(Ordering::Acquire), 1);
    assert_eq!(PEAK_LIVE.load(Ordering::Acquire), 1);
    assert_eq!(LIVE.load(Ordering::Acquire), 1);
    reads_back(&store, &small);
    reads_back(&store, &single_large);
    reads_back(&store, std::slice::from_ref(&dup));
}

#[test]
fn small_multi_slice_reuses_regions() {
    run_in_child("small_multi_slice_reuses_regions", "small_multi_slice");
}

#[test]
fn large_multi_slice_keeps_region_creations_constant() {
    run_in_child(
        "large_multi_slice_keeps_region_creations_constant",
        "large_multi_slice",
    );
}

#[test]
fn two_object_slice_claims_before_borrowing() {
    run_in_child("two_object_slice_claims_before_borrowing", "two_objects");
}

#[test]
fn cancelled_save_releases_worker_regions() {
    run_in_child("cancelled_save_releases_worker_regions", "cancel");
}

#[test]
fn failed_accept_releases_worker_regions_before_drop() {
    run_in_child(
        "failed_accept_releases_worker_regions_before_drop",
        "fail_accept",
    );
}

#[test]
fn provider_error_releases_worker_regions_before_drop() {
    run_in_child(
        "provider_error_releases_worker_regions_before_drop",
        "fail_provider",
    );
}

#[test]
fn prepared_tail_releases_worker_regions_after_prepare() {
    run_in_child(
        "prepared_tail_releases_worker_regions_after_prepare",
        "prepared_tail",
    );
}

#[test]
fn concurrent_saves_share_bounded_worker_regions() {
    run_in_child(
        "concurrent_saves_share_bounded_worker_regions",
        "concurrent",
    );
}

#[test]
fn small_and_duplicate_saves_allocate_only_save_region() {
    run_in_child(
        "small_and_duplicate_saves_allocate_only_save_region",
        "small_and_dup",
    );
}

fn check_paused_save_idle_pool() {
    let store = Arc::new(metadata::MemoryMetadata::default());
    let storage_a = Storage::new(store.clone()).expect("storage_a");
    let wave_a = payloads(4 * OBJECTS_PER_WAVE, 21, FILE_BYTES);
    let save_a = storage_a.begin_save().expect("save_a");
    for object in &wave_a[..3 * OBJECTS_PER_WAVE] {
        save_a.accept(object.clone()).expect("accept a1");
    }
    // Wait until workers finish wave 3 and settle into suspended sleep.
    let mut stable_since = Instant::now();
    let mut last_live = LIVE.load(Ordering::Acquire);
    let wait_deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < wait_deadline {
        std::thread::sleep(Duration::from_millis(2));
        let now_live = LIVE.load(Ordering::Acquire);
        if now_live != last_live {
            last_live = now_live;
            stable_since = Instant::now();
        } else if stable_since.elapsed() >= Duration::from_millis(25)
            && (!pool_enabled()
                || now_live >= 3
                || Instant::now() + Duration::from_millis(250) >= wait_deadline)
        {
            break;
        }
    }
    let before_small = LIVE.load(Ordering::Acquire);
    if pool_enabled() {
        assert!(
            before_small >= 2,
            "expected Save A to retain at least one worker region before small Saves, got live={before_small}"
        );
    }
    let small_writers = 4;
    let barrier = Arc::new(Barrier::new(small_writers));
    let small_sets: Vec<Vec<FinalizedObject>> = (0..small_writers)
        .map(|w| payloads(2, 200 + w, 64 * 1024))
        .collect();
    std::thread::scope(|scope| {
        for objects in &small_sets {
            let store = store.clone();
            let barrier = barrier.clone();
            scope.spawn(move || {
                let storage = Storage::new(store).expect("storage_small");
                let save = storage.begin_save().expect("save_small");
                barrier.wait();
                for object in objects {
                    save.accept(object.clone()).expect("accept small");
                }
                save.finish().expect("finish small");
            });
        }
    });
    // With sleeping workers suspended from IDLE_ENCODE.lent, the 4 finishing
    // small Saves keep at most 1 idle region in IDLE_ENCODE (instead of up to
    // 4 when suspended borrows are counted as lent).
    let expected_cap = before_small + 1;
    let live_after_small = LIVE.load(Ordering::Acquire);
    assert!(
        live_after_small <= expected_cap,
        "paused Save A amplified IDLE_ENCODE: before_small={before_small}, live={live_after_small} > cap={expected_cap}"
    );
    for object in &wave_a[3 * OBJECTS_PER_WAVE..] {
        save_a.accept(object.clone()).expect("accept a2");
    }
    save_a.finish().expect("finish a");
    if pool_enabled() {
        let profile = last_profile(&storage_a);
        assert!(
            profile.index.ahead_by_workers > 0,
            "expected Save A to use encode workers ({:?})",
            profile.index
        );
    }
    wait_live(1);
    let allocs = ALLOCS.load(Ordering::Acquire);
    assert_eq!(DEALLOCS.load(Ordering::Acquire), allocs - 1);
    reads_back(&store, &wave_a);
}

#[test]
fn paused_save_does_not_amplify_idle_encode_pool() {
    run_in_child(
        "paused_save_does_not_amplify_idle_encode_pool",
        "paused_save_idle_pool",
    );
}
