//! Concurrent and deterministic regression tests for `Streams` identity
//! across `CanonicalCache.state` lock boundaries:
//! - Another client/root cutting in between `read_through` and `schedule_read_ahead`
//!   must not have its stream corrupted by `Streams::fetched`.
//! - Another stream/generation on the same root cutting in must not be corrupted.
//! - Stale async/sync completion or failure callbacks (`failed`, `mark_failed`,
//!   `stopped`) must not corrupt a newer generation stream on the same root even
//!   when its `until` equals the stale plan's `planned` boundary.

use crate::common;
use common::{fixture_built, Fixture, Store};
use layerfs_content::file::mapping::{emit_file_state, ExtentBuilder};
use layerfs_content::{
    AuthenticatedObjects, ConstructionPolicy, ContentError, ContentResult, ObjectId,
};
use layerfs_vfs::{BaseView, CanonicalCache, CanonicalClient};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc, Arc, Mutex,
};
use std::time::Duration;

const MIB: usize = 1024 * 1024;
const WINDOW: usize = 8 * MIB;
const STEP: u32 = 4096;
const READ: u32 = 128 * 1024;

fn noise(length: usize, seed: u64) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ seed.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

fn chunked_32k(store: &Store, bytes: &[u8]) -> ObjectId {
    let policy = ConstructionPolicy::frozen_default();
    let mut sink = store.clone();
    let mut builder = ExtentBuilder::new(&policy.capacities());
    for piece in bytes.chunks(32 * 1024) {
        builder.push_chunk(piece, None, &mut sink).unwrap();
    }
    let mapping = builder.finish(&mut sink).unwrap().root.unwrap();
    let root = emit_file_state(&mut sink, mapping).unwrap();
    store
        .lengths
        .lock()
        .unwrap()
        .insert(root, bytes.len() as u64);
    root
}

fn fragmented_4k(store: &Store, bytes: &[u8]) -> ObjectId {
    let policy = ConstructionPolicy::frozen_default();
    let mut sink = store.clone();
    let mut builder = ExtentBuilder::new(&policy.capacities());
    for piece in bytes.chunks(4096) {
        builder.push_chunk(piece, None, &mut sink).unwrap();
    }
    let mapping = builder.finish(&mut sink).unwrap().root.unwrap();
    let root = emit_file_state(&mut sink, mapping).unwrap();
    store
        .lengths
        .lock()
        .unwrap()
        .insert(root, bytes.len() as u64);
    root
}

type Hook = Arc<dyn Fn(&[ObjectId]) -> Option<ContentError> + Send + Sync>;
type DemandLog = Vec<(usize, Option<String>)>;

#[derive(Clone)]
struct ControlledStore {
    store: Store,
    most_ids: Arc<AtomicUsize>,
    demands: Arc<Mutex<DemandLog>>,
    hook: Arc<Mutex<Option<Hook>>>,
}

impl ControlledStore {
    fn new(store: Store) -> Self {
        Self {
            store,
            most_ids: Arc::new(AtomicUsize::new(usize::MAX)),
            demands: Arc::new(Mutex::new(Vec::new())),
            hook: Arc::new(Mutex::new(None)),
        }
    }
}

impl AuthenticatedObjects for ControlledStore {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let hook = self.hook.lock().unwrap().clone();
        if let Some(h) = hook {
            if let Some(err) = h(ids) {
                return Err(err);
            }
        }
        if ids.len() > self.most_ids.load(Ordering::Acquire) {
            return Err(ContentError::ProviderFailure {
                what: "controlled test demand limit",
            });
        }
        let values = self.store.read_canonical_batch(ids)?;
        self.demands
            .lock()
            .unwrap()
            .push((ids.len(), std::thread::current().name().map(str::to_owned)));
        Ok(values)
    }
}

fn open_view(f: &Fixture, cache: Arc<CanonicalCache>) -> (BaseView, ControlledStore) {
    let provider = ControlledStore::new(f.store.clone());
    let client = Arc::new(CanonicalClient::with_cache(
        Arc::new(provider.clone()),
        Some(Arc::new(f.store.clone())),
        cache,
    ));
    let base = BaseView::open(client, f.root, f.scope).unwrap();
    provider.demands.lock().unwrap().clear();
    (base, provider)
}

fn read_bytes(base: &BaseView, offset: u64, len: u32) -> ContentResult<Vec<u8>> {
    let mut out = Vec::with_capacity(len as usize);
    base.plan_read(8, offset, len)?.emit(&mut out)?;
    Ok(out)
}

/// Drop guard that signals a worker thread to stop even if the owning thread panics.
struct StopOnDrop(Arc<AtomicBool>);
impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[test]
fn async_schedule_does_not_corrupt_other_root_stream() {
    let f_a = fixture_built(noise(16 * MIB, 1), chunked_32k);
    let f_b = fixture_built(noise(16 * MIB, 2), chunked_32k);
    let cache = Arc::new(CanonicalCache::new(64 * MIB));
    let (base_a, _) = open_view(&f_a, cache.clone());
    let (base_b, prov_b) = open_view(&f_b, cache.clone());

    // Pre-warm all of root_A (16 MiB) and only the first 8 MiB + 8 KiB of root_B.
    for offset in (0..16 * MIB).step_by(READ as usize) {
        read_bytes(&base_a, offset as u64, READ).unwrap();
    }
    read_bytes(&base_b, 0, STEP).unwrap();
    read_bytes(&base_b, STEP as u64, STEP).unwrap();
    // Reject any read-ahead (> 32 chunks) on root_B while allowing single-chunk demand reads.
    prov_b.most_ids.store(32, Ordering::Release);

    let step = STEP as u64;
    let first_until = WINDOW as u64 + 2 * step;
    let max_pos = WINDOW as u64 - step;
    let plan_a_async = base_a.plan_read(8, WINDOW as u64, STEP).unwrap();

    for round in 0..300 {
        // Evict prior streams (most = 4 at 64 MiB) using 4 cached disjoint reads on root_B
        // in 40K..160K, outside root_B's previous failed window (8M+8K..16M+12K).
        for k in 1..=4_u64 {
            read_bytes(&base_b, k * 40 * 1024, STEP).unwrap();
        }
        // Set up Stream A: from=4K, until=8M+8K.
        read_bytes(&base_a, 0, STEP).unwrap();
        read_bytes(&base_a, step, STEP).unwrap();

        // Set up Stream B: from=4K, next=7M+4K, until=8M+8K (all cached).
        read_bytes(&base_b, 0, STEP).unwrap();
        read_bytes(&base_b, step, STEP).unwrap();
        read_bytes(&base_b, 7 * MIB as u64, STEP).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let _guard = StopOnDrop(stop.clone());
        let (started_tx, started_rx) = mpsc::channel();
        let mut handles = Vec::new();
        for _ in 0..4 {
            let plan_b = base_b.plan_read(8, 7 * MIB as u64, STEP).unwrap();
            let stop_worker = stop.clone();
            let tx = started_tx.clone();
            handles.push(std::thread::spawn(move || {
                let mut signaled = false;
                while !stop_worker.load(Ordering::Acquire) {
                    plan_b.shared().unwrap();
                    if !signaled {
                        let _ = tx.send(());
                        signaled = true;
                    }
                }
            }));
        }
        drop(started_tx);
        for _ in 0..4 {
            started_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("worker thread failed to start");
        }

        // Trigger ReadAheadPlan::Async(8M+8K..16M) on root_A while root_B concurrently
        // hammers `follow` on the shared CanonicalCache.
        plan_a_async.shared().unwrap();

        stop.store(true, Ordering::Release);
        for handle in handles {
            handle.join().unwrap();
        }

        // Wait for root_A's background prefetch slot to drain before next round.
        read_bytes(&base_a, first_until, STEP).unwrap();

        // Advance Stream B to its true boundary (8M-4K..8M+8K stays < 8M start so no Async).
        read_bytes(&base_b, max_pos, 3 * STEP).unwrap();
        // Crossing 8M+8K MUST trigger Sync read-ahead (> 32 chunks -> Err under most_ids=32).
        // If root_A's schedule_read_ahead corrupted Stream B's `until` to 16M, this read
        // skips read-ahead, demands 1 chunk, and unexpectedly returns Ok.
        let cross = read_bytes(&base_b, first_until, STEP);
        assert!(
            cross.is_err(),
            "round {round}: root_B stream was corrupted by root_A async schedule_read_ahead (expected Sync read-ahead refusal, got Ok)"
        );
    }
}

#[test]
fn async_schedule_does_not_corrupt_same_root_new_generation_stream() {
    let f = fixture_built(noise(32 * MIB, 3), chunked_32k);
    let cache = Arc::new(CanonicalCache::new(64 * MIB));
    let (base_1, _) = open_view(&f, cache.clone());
    let (base_2, prov_2) = open_view(&f, cache.clone());

    // Pre-warm 0..8M+8K (for Stream 2) and 16M..32M (for Stream 1), leaving 8M+8K..16M uncached.
    read_bytes(&base_1, 0, STEP).unwrap();
    read_bytes(&base_1, STEP as u64, STEP).unwrap();
    for offset in (16 * MIB..32 * MIB).step_by(READ as usize) {
        read_bytes(&base_1, offset as u64, READ).unwrap();
    }
    prov_2.most_ids.store(32, Ordering::Release);

    let step = STEP as u64;
    let first_until = WINDOW as u64 + 2 * step;
    let max_pos = WINDOW as u64 - step;
    let plan_1_async = base_1.plan_read(8, 24 * MIB as u64, STEP).unwrap();

    for round in 0..300 {
        // Evict prior streams (most = 4): 40K..160K are strictly outside the previous
        // round's failed Stream 2 window (8M+8K..16M+12K), Stream 1 (16M+8K..32M),
        // and the worker's sequential sweep (1M..8M).
        for k in 1..=4_u64 {
            read_bytes(&base_1, k * 40 * 1024, STEP).unwrap();
        }
        // Stream 1 (Gen A on root): 16M..24M+8K.
        read_bytes(&base_1, 16 * MIB as u64, STEP).unwrap();
        read_bytes(&base_1, 16 * MIB as u64 + step, STEP).unwrap();

        // Stream 2 (Gen B on the SAME root): 0..8M+8K, cursor at 1M+4K.
        read_bytes(&base_2, 0, STEP).unwrap();
        read_bytes(&base_2, step, STEP).unwrap();
        read_bytes(&base_2, MIB as u64, STEP).unwrap();

        let plans_2: Vec<_> = ((MIB as u64 + step)..max_pos)
            .step_by(STEP as usize)
            .map(|off| base_2.plan_read(8, off, STEP).unwrap())
            .collect();
        let stop = Arc::new(AtomicBool::new(false));
        let _guard = StopOnDrop(stop.clone());
        let (started_tx, started_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let stop_worker = stop.clone();

        let handle = std::thread::spawn(move || {
            let mut pos = MIB as u64 + step;
            let mut signaled = false;
            for plan in &plans_2 {
                if stop_worker.load(Ordering::Acquire) {
                    break;
                }
                plan.shared().unwrap();
                pos += step;
                if !signaled {
                    let _ = started_tx.send(());
                    signaled = true;
                }
            }
            if !signaled {
                let _ = started_tx.send(());
            }
            let _ = done_tx.send(pos);
        });

        started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("worker thread failed to start");

        // Trigger ReadAheadPlan::Async(24M+8K..32M) on Stream 1 while Stream 2 on the
        // SAME root concurrently hammers `follow`.
        plan_1_async.shared().unwrap();

        stop.store(true, Ordering::Release);
        let mut pos = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("worker thread failed to finish");
        handle.join().unwrap();

        // Step Stream 2 sequentially from `pos` up to `8M-4K` so every step matches
        // `start == next` even if Stream 2's `from` was overwritten to `16M+8K`.
        while pos < max_pos {
            let len = (max_pos - pos).min(READ as u64) as u32;
            read_bytes(&base_2, pos, len).unwrap();
            pos += u64::from(len);
        }
        // Read 8M-4K..8M+8K (`start == next < 8M`, no Async) to put `next = 8M+8K`.
        read_bytes(&base_2, max_pos, 3 * STEP).unwrap();
        // Crossing 8M+8K MUST trigger Sync read-ahead (> 32 chunks -> Err).
        let cross = read_bytes(&base_2, first_until, STEP);
        // Drain Stream 1's background prefetch slot before next round (or panic).
        read_bytes(&base_1, 24 * MIB as u64 + 2 * step, STEP).unwrap();
        assert!(
            cross.is_err(),
            "round {round}: same-root Stream 2 was corrupted by Stream 1 async schedule_read_ahead (expected Sync read-ahead refusal, got Ok)"
        );
    }
}

#[test]
fn stale_async_failure_does_not_corrupt_new_generation_same_root() {
    // 24 MiB cache => capacity >= 3*READ_AHEAD (Async enabled) and most = 1 stream.
    let f = fixture_built(noise(24 * MIB, 4), chunked_32k);
    let cache = Arc::new(CanonicalCache::new(3 * WINDOW));
    let (base, provider) = open_view(&f, cache.clone());

    // Gen 1: warm 0..8M+256K cleanly.
    read_bytes(&base, 0, READ).unwrap();
    read_bytes(&base, READ as u64, READ).unwrap();

    // Pause Gen 1's background prefetch worker inside its chunk fetch and fail it on release.
    let (worker_in_tx, worker_in_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let (t2_fetched_tx, t2_fetched_rx) = mpsc::channel::<()>();
    let worker_seen = Arc::new(AtomicBool::new(false));
    let t2_seen = Arc::new(AtomicBool::new(false));
    {
        let worker_seen = worker_seen.clone();
        let t2_seen = t2_seen.clone();
        let release_rx = release_rx.clone();
        *provider.hook.lock().unwrap() = Some(Arc::new(move |ids| {
            let name = std::thread::current().name().map(str::to_owned);
            if name.as_deref() == Some("layerfs-vfs-prefetch")
                && ids.len() > 32
                && !worker_seen.swap(true, Ordering::AcqRel)
            {
                let _ = worker_in_tx.send(());
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10));
                return Some(ContentError::ProviderFailure {
                    what: "injected stale async failure",
                });
            }
            if name.as_deref() == Some("gen2-sync-reader")
                && ids.len() > 32
                && !t2_seen.swap(true, Ordering::AcqRel)
            {
                let _ = t2_fetched_tx.send(());
            }
            None
        }));
    }

    // Gen 1 triggers Async(8M+256K..16M+256K), planned = 16M+256K.
    read_bytes(&base, WINDOW as u64, READ).unwrap();
    worker_in_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("background worker did not enter chunk fetch");

    // Start Gen 2 on the SAME root: 0..64K evicts Gen 1 (most = 1), 64K..128K sets
    // Gen 2.until = 8M+128K (all cached). Reading 8M..8M+128K advances Gen 2.next to
    // 8M+128K while Gen 1's active background job keeps try_schedule returning false.
    let half = READ / 2;
    read_bytes(&base, 0, half).unwrap();
    read_bytes(&base, half as u64, half).unwrap();
    read_bytes(&base, WINDOW as u64, READ).unwrap();

    // Thread 2 advances Gen 2 across 8M+128K..8M+256K (`start == next`), triggering
    // Sync(8M+128K..16M+256K) so Gen 2.until == 16M+256K == Gen 1's stale `planned`.
    let base_t2 = base.clone();
    let t2 = std::thread::Builder::new()
        .name("gen2-sync-reader".into())
        .spawn(move || {
            read_bytes(&base_t2, WINDOW as u64 + READ as u64, READ).unwrap();
        })
        .unwrap();

    t2_fetched_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("gen2 sync reader did not enter chunk fetch");
    // Release Gen 1's background worker so it fails and runs `Streams::failed(...)`
    // while Gen 2 has `until == 16M+256K`.
    let _ = release_tx.send(());
    t2.join().unwrap();

    // Wait for Gen 1's background prefetch job (covering 8M+256K..16M+256K) to finish
    // `Streams::failed` and clear its active slot by reading a cached slice inside that
    // range (12M..12M+4K stays far below 16M+256K - 4M, so no Async plan is emitted).
    let probe_start = 12 * MIB as u64;
    read_bytes(&base, probe_start, STEP).unwrap();

    // Clear provider hook & demands, then continue sequentially at 12M+4K..12M+128K
    // (`start == next`). If Gen 1's stale `failed` rolled Gen 2's `until` back to
    // 8M+256K, `end > until` triggers a spurious Sync read-ahead into 16M+256K..20M.
    *provider.hook.lock().unwrap() = None;
    provider.demands.lock().unwrap().clear();
    let got = read_bytes(&base, probe_start + STEP as u64, READ).unwrap();
    assert_eq!(
        got,
        f.bytes[probe_start as usize + STEP as usize
            ..probe_start as usize + STEP as usize + READ as usize]
    );
    let demands = provider.demands.lock().unwrap().clone();
    assert!(
        demands.is_empty(),
        "stale Gen 1 async failure rolled back Gen 2 `until`, causing spurious demands: {demands:?}"
    );
}

#[test]
fn stale_sync_failure_does_not_mark_new_generation_same_root_failed() {
    let f = fixture_built(noise(16 * MIB, 5), chunked_32k);
    let cache = Arc::new(CanonicalCache::new(3 * WINDOW));
    let (base, provider) = open_view(&f, cache.clone());

    // Gen 1 first read.
    read_bytes(&base, 0, READ).unwrap();

    let (t1_in_tx, t1_in_rx) = mpsc::channel::<()>();
    let (release_t1_tx, release_t1_rx) = mpsc::channel::<()>();
    let release_t1_rx = Arc::new(Mutex::new(release_t1_rx));
    let (t2_in_tx, t2_in_rx) = mpsc::channel::<()>();
    let t1_seen = Arc::new(AtomicBool::new(false));
    let t2_seen = Arc::new(AtomicBool::new(false));
    {
        let t1_seen = t1_seen.clone();
        let t2_seen = t2_seen.clone();
        let release_t1_rx = release_t1_rx.clone();
        *provider.hook.lock().unwrap() = Some(Arc::new(move |ids| {
            let name = std::thread::current().name().map(str::to_owned);
            if name.as_deref() == Some("gen1-sync-reader")
                && ids.len() > 32
                && !t1_seen.swap(true, Ordering::AcqRel)
            {
                let _ = t1_in_tx.send(());
                let _ = release_t1_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10));
                return Some(ContentError::ProviderFailure {
                    what: "injected stale sync failure",
                });
            }
            if name.as_deref() == Some("gen2-sync-reader")
                && ids.len() > 32
                && !t2_seen.swap(true, Ordering::AcqRel)
            {
                let _ = t2_in_tx.send(());
            }
            None
        }));
    }

    // Gen 1 starts Sync(128K..8M+256K) and blocks inside fetch.
    let base_t1 = base.clone();
    let t1 = std::thread::Builder::new()
        .name("gen1-sync-reader".into())
        .spawn(move || read_bytes(&base_t1, READ as u64, READ))
        .unwrap();

    t1_in_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("gen1 sync reader did not enter fetch");

    // Start Gen 2 on the SAME root: 0..128K evicts Gen 1 (most = 1).
    read_bytes(&base, 0, READ).unwrap();

    // Thread 2 runs Sync(128K..8M+256K) for Gen 2, succeeding and establishing
    // Gen 2.until = 8M+256K == Gen 1's planned.
    let base_t2 = base.clone();
    let t2 = std::thread::Builder::new()
        .name("gen2-sync-reader".into())
        .spawn(move || {
            read_bytes(&base_t2, READ as u64, READ).unwrap();
        })
        .unwrap();

    t2_in_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("gen2 sync reader did not enter fetch");
    let _ = release_t1_tx.send(());
    assert!(t1.join().unwrap().is_err(), "gen1 sync read must fail");
    t2.join().unwrap();

    // Now verify Gen 2 was NOT marked `failed`: reading 8M..8M+128K must schedule
    // Async prefetch on `layerfs-vfs-prefetch` for 8M+256K..16M.
    let (bg_ran_tx, bg_ran_rx) = mpsc::channel::<()>();
    let bg_seen = Arc::new(AtomicBool::new(false));
    {
        let bg_seen = bg_seen.clone();
        *provider.hook.lock().unwrap() = Some(Arc::new(move |ids| {
            if std::thread::current().name() == Some("layerfs-vfs-prefetch")
                && ids.len() > 32
                && !bg_seen.swap(true, Ordering::AcqRel)
            {
                let _ = bg_ran_tx.send(());
            }
            None
        }));
    }
    read_bytes(&base, WINDOW as u64, READ).unwrap();
    // Wait for any scheduled async prefetch covering 8M+256K..16M to finish.
    read_bytes(&base, WINDOW as u64 + 2 * READ as u64, READ).unwrap();
    assert!(
        bg_ran_rx.try_recv().is_ok(),
        "stale Gen 1 sync failure marked Gen 2 failed, suppressing Gen 2 async read-ahead"
    );
}

#[test]
fn stale_sync_stopped_does_not_shrink_new_generation_same_root() {
    // 4 KiB chunks: 8 MiB fits within AHEAD_PAGES, while one uncached read_ahead
    // cuts at AHEAD_IDS (1,023 chunks ≈ 4 MiB < 8 MiB).
    let f = fixture_built(noise(16 * MIB, 6), fragmented_4k);
    let cache = Arc::new(CanonicalCache::new(3 * WINDOW));
    let (base, provider) = open_view(&f, cache.clone());

    read_bytes(&base, 0, READ).unwrap();

    let (t1_in_tx, t1_in_rx) = mpsc::channel::<()>();
    let (release_t1_tx, release_t1_rx) = mpsc::channel::<()>();
    let release_t1_rx = Arc::new(Mutex::new(release_t1_rx));
    let (t2_in_tx, t2_in_rx) = mpsc::channel::<()>();
    let t1_seen = Arc::new(AtomicBool::new(false));
    let t2_seen = Arc::new(AtomicBool::new(false));
    {
        let t1_seen = t1_seen.clone();
        let t2_seen = t2_seen.clone();
        let release_t1_rx = release_t1_rx.clone();
        *provider.hook.lock().unwrap() = Some(Arc::new(move |ids| {
            let name = std::thread::current().name().map(str::to_owned);
            if name.as_deref() == Some("gen1-frag-reader")
                && ids.len() > 32
                && !t1_seen.swap(true, Ordering::AcqRel)
            {
                let _ = t1_in_tx.send(());
                let _ = release_t1_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10));
            }
            if name.as_deref() == Some("gen2-frag-reader")
                && ids.len() > 32
                && !t2_seen.swap(true, Ordering::AcqRel)
            {
                let _ = t2_in_tx.send(());
            }
            None
        }));
    }

    // Gen 1 plans Sync(128K..8M+256K), cuts at ~4 MiB (1,023 uncached chunks),
    // and blocks inside fetch_ahead.
    let base_t1 = base.clone();
    let t1 = std::thread::Builder::new()
        .name("gen1-frag-reader".into())
        .spawn(move || {
            read_bytes(&base_t1, READ as u64, READ).unwrap();
        })
        .unwrap();

    t1_in_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("gen1 fragmented reader did not enter fetch");

    // Pre-cache 128K..8M-128K via BaseContent::read (does not touch Streams or wait_read_ahead),
    // leaving 384 KiB (96 chunks, 32 < 96 < AHEAD_IDS) uncached at the end of Gen 2's window
    // so Gen 2 enters `fetch_ahead` with stop = 8M+256K and signals `t2_in_tx`.
    let root_bytes = base.inode(8).unwrap().value.content_root.to_bytes();
    let content = base.content(root_bytes).unwrap();
    let warm_len = WINDOW - 2 * READ as usize;
    let mut scratch = Vec::with_capacity(warm_len);
    content
        .read(READ as u64, warm_len as u64, &mut scratch)
        .unwrap();
    assert_eq!(scratch.len(), warm_len);

    // Start Gen 2 on the SAME root: 0..128K evicts Gen 1 (most = 1).
    read_bytes(&base, 0, READ).unwrap();
    let base_t2 = base.clone();
    let t2 = std::thread::Builder::new()
        .name("gen2-frag-reader".into())
        .spawn(move || {
            read_bytes(&base_t2, READ as u64, READ).unwrap();
        })
        .unwrap();

    t2_in_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("gen2 fragmented reader did not enter fetch");
    let _ = release_t1_tx.send(());
    t1.join().unwrap();
    t2.join().unwrap();

    // Read sequentially past Gen 1's ~4 MiB stop point (up to 5 MiB). All bytes in
    // 256K..8M+256K are cached: if Gen 1's `stopped(~4 MiB)` shrank Gen 2's `until`,
    // crossing ~4 MiB triggers a spurious Sync read-ahead into 8M+256K..12M.
    *provider.hook.lock().unwrap() = None;
    provider.demands.lock().unwrap().clear();
    let mut offset = 2 * READ as usize;
    while offset < 5 * MIB {
        let got = read_bytes(&base, offset as u64, READ).unwrap();
        assert_eq!(got, f.bytes[offset..offset + READ as usize]);
        offset += READ as usize;
    }
    let demands = provider.demands.lock().unwrap().clone();
    assert!(
        demands.is_empty(),
        "stale Gen 1 stopped(~4 MiB) shrank Gen 2 `until`, causing spurious demands: {demands:?}"
    );
}
