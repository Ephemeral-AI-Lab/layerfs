//! #1958: mounted sequential chunk read-ahead (`FIRST_RAMP` and
//! `start_behind`) enters bounded probation (`capacity / 4`) with steps
//! bounded to keep two in-flight steps inside probation, so sequential scans
//! do not evict hot demand-resident objects from the normal LRU and do not
//! self-evict unread chunks on either 16 MiB or 64 MiB caches, while inline
//! non-mounted read-ahead keeps its normal-LRU behavior and failed background
//! batches cache nothing.
use crate::common;
use common::{fixture_with, Fixture, Store};
use layerfs_content::{AuthenticatedObjects, ContentError, ContentResult, ObjectId};
use layerfs_vfs::{BaseView, CanonicalCache, CanonicalClient};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MIB: usize = 1024 * 1024;
const READ: u32 = 128 * 1024;

#[derive(Clone)]
struct CombinedStore {
    fixture: Store,
    hot: Arc<BTreeMap<ObjectId, Vec<u8>>>,
    hot_demands: Arc<AtomicUsize>,
    fresh_demands: Arc<AtomicUsize>,
    seen_scan: Arc<Mutex<BTreeSet<ObjectId>>>,
    repeated_scan: Arc<AtomicUsize>,
    fail_fresh: Arc<AtomicBool>,
    is_fresh: bool,
}

impl AuthenticatedObjects for CombinedStore {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        if self.is_fresh {
            self.fresh_demands.fetch_add(1, Ordering::SeqCst);
            if self.fail_fresh.load(Ordering::SeqCst) {
                return Err(ContentError::ProviderFailure {
                    what: "test background failure",
                });
            }
        }
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(body) = self.hot.get(id) {
                self.hot_demands.fetch_add(1, Ordering::SeqCst);
                out.push(body.clone());
            } else {
                let mut seen = self.seen_scan.lock().unwrap();
                if !seen.insert(*id) {
                    self.repeated_scan.fetch_add(1, Ordering::SeqCst);
                }
                drop(seen);
                out.extend(self.fixture.read_canonical_batch(&[*id])?);
            }
        }
        Ok(out)
    }
}

fn noise(bytes: usize, seed0: u64) -> Vec<u8> {
    let mut seed = seed0;
    let mut out = vec![0_u8; bytes];
    for chunk in out.chunks_exact_mut(8) {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        chunk.copy_from_slice(&seed.to_le_bytes());
    }
    out
}

fn hot_objects(count: usize, size: usize) -> (BTreeMap<ObjectId, Vec<u8>>, Vec<ObjectId>) {
    let mut map = BTreeMap::new();
    let mut ids = Vec::with_capacity(count);
    for i in 0..count {
        let mut body = vec![0xA5u8; size];
        body[..8].copy_from_slice(&(i as u64).to_le_bytes());
        let id = ObjectId::for_bytes(&body);
        ids.push(id);
        map.insert(id, body);
    }
    (map, ids)
}

fn open_pair(
    f: &Fixture,
    hot: BTreeMap<ObjectId, Vec<u8>>,
    cache_bytes: usize,
    with_fresh: bool,
) -> (
    BaseView,
    Arc<CanonicalClient>,
    CombinedStore,
    Arc<CanonicalCache>,
) {
    let hot = Arc::new(hot);
    let hot_demands = Arc::new(AtomicUsize::new(0));
    let fresh_demands = Arc::new(AtomicUsize::new(0));
    let seen_scan = Arc::new(Mutex::new(BTreeSet::new()));
    let repeated_scan = Arc::new(AtomicUsize::new(0));
    let fail_fresh = Arc::new(AtomicBool::new(false));
    let main_store = CombinedStore {
        fixture: f.store.clone(),
        hot: Arc::clone(&hot),
        hot_demands: Arc::clone(&hot_demands),
        fresh_demands: Arc::clone(&fresh_demands),
        seen_scan: Arc::clone(&seen_scan),
        repeated_scan: Arc::clone(&repeated_scan),
        fail_fresh: Arc::clone(&fail_fresh),
        is_fresh: false,
    };
    let cache = Arc::new(CanonicalCache::new(cache_bytes));
    let closing = Arc::new(AtomicBool::new(false));
    let client = if with_fresh {
        let fresh_store = CombinedStore {
            is_fresh: true,
            ..main_store.clone()
        };
        CanonicalClient::with_cache(
            Arc::new(main_store.clone()),
            Some(Arc::new(f.store.clone())),
            Arc::clone(&cache),
        )
        .with_fresh_source(
            Arc::new(move || -> Arc<dyn AuthenticatedObjects + Send + Sync> {
                Arc::new(fresh_store.clone())
            }),
            closing,
        )
    } else {
        CanonicalClient::with_cache(
            Arc::new(main_store.clone()),
            Some(Arc::new(f.store.clone())),
            Arc::clone(&cache),
        )
    };
    let client = Arc::new(client);
    let base = BaseView::open(Arc::clone(&client), f.root, f.scope).unwrap();
    (base, client, main_store, cache)
}

fn scan_sequential(base: &BaseView, bytes: &[u8]) {
    let mut offset = 0usize;
    while offset < bytes.len() {
        let mut out = Vec::new();
        base.plan_read(8, offset as u64, READ)
            .unwrap()
            .emit(&mut out)
            .unwrap();
        assert!(!out.is_empty());
        assert_eq!(out, bytes[offset..offset + out.len()], "at {offset}");
        offset += out.len();
    }
}

/// Waits (bounded) until every background fetch that holds an `Arc` clone of
/// `cache` has finished and dropped it.
fn await_ended(cache: &Arc<CanonicalCache>, holders: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Arc::strong_count(cache) > holders {
        assert!(Instant::now() < deadline, "background fetch did not finish");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn background_readahead_preserves_hot_demand_working_set_under_pressure() {
    // 64 MiB cache (matches layerfs-daemon) -> 16 MiB probation cap, 48 MiB
    // normal-LRU protection. 20 MiB hot set (200 x 100 KiB) + 56 MiB scan.
    let f = fixture_with(noise(56 * MIB, 0x1958));
    let (hot_map, hot_ids) = hot_objects(200, 100 * 1024);
    let (base, client, store, cache) = open_pair(&f, hot_map, 64 * MIB, true);
    let holders = Arc::strong_count(&cache);

    for id in &hot_ids {
        assert_eq!(client.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    assert_eq!(store.hot_demands.load(Ordering::SeqCst), hot_ids.len());
    store.hot_demands.store(0, Ordering::SeqCst);

    // Sequentially scan 56 MiB; total resident demand (20 MiB + 56 MiB) exceeds
    // the 64 MiB cache, forcing probation eviction under pressure.
    scan_sequential(&base, &f.bytes);
    await_ended(&cache, holders);
    let work = cache.diagnostics().unwrap();
    assert!(work.background_read_aheads >= 2, "{work:?}");
    assert_eq!(work.read_ahead_failures, 0, "{work:?}");
    assert!(work.evictions > 0, "scan must exercise cache pressure");
    assert_eq!(
        store.repeated_scan.load(Ordering::SeqCst),
        0,
        "probation must not self-evict unread scan chunks"
    );

    // Reread all 200 hot demand objects: every one must still hit normal LRU.
    for id in &hot_ids {
        assert_eq!(client.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    assert_eq!(
        store.hot_demands.load(Ordering::SeqCst),
        0,
        "background chunk readahead must not evict hot demand objects"
    );
}

#[test]
fn background_readahead_preserves_40_mib_hot_set_across_80_mib_scan_on_64_mib_cache() {
    // 64 MiB cache with 40 MiB hot set (inside 48 MiB normal-LRU protection)
    // and an 80 MiB sequential file (> SHORT_FILE = 64 MiB, exercising the
    // probation-capped 7 MiB background step).
    let f = fixture_with(noise(80 * MIB, 0x4958));
    let (hot_map, hot_ids) = hot_objects(400, 100 * 1024);
    let (base, client, store, cache) = open_pair(&f, hot_map, 64 * MIB, true);
    let holders = Arc::strong_count(&cache);

    for id in &hot_ids {
        assert_eq!(client.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    store.hot_demands.store(0, Ordering::SeqCst);

    scan_sequential(&base, &f.bytes);
    await_ended(&cache, holders);
    let work = cache.diagnostics().unwrap();
    assert!(work.background_read_aheads >= 8, "{work:?}");
    assert_eq!(work.read_ahead_failures, 0, "{work:?}");
    assert!(work.evictions > 0, "{work:?}");
    assert_eq!(
        store.repeated_scan.load(Ordering::SeqCst),
        0,
        "7 MiB step must fit two in-flight steps inside 16 MiB probation without rereads"
    );

    for id in &hot_ids {
        assert_eq!(client.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    assert_eq!(
        store.hot_demands.load(Ordering::SeqCst),
        0,
        "40 MiB hot set must survive 80 MiB scan on 64 MiB cache"
    );
}

#[test]
fn background_readahead_preserves_hot_set_on_16_mib_cache() {
    // 16 MiB cache (matches StoreService) -> 4 MiB probation cap, 12 MiB
    // normal-LRU protection. 10 MiB hot set (100 x 100 KiB) + 32 MiB scan.
    let f = fixture_with(noise(32 * MIB, 0x5958));
    let (hot_map, hot_ids) = hot_objects(100, 100 * 1024);
    let (base, client, store, cache) = open_pair(&f, hot_map, 16 * MIB, true);
    let holders = Arc::strong_count(&cache);

    for id in &hot_ids {
        assert_eq!(client.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    store.hot_demands.store(0, Ordering::SeqCst);

    scan_sequential(&base, &f.bytes);
    await_ended(&cache, holders);
    let work = cache.diagnostics().unwrap();
    assert!(work.background_read_aheads >= 4, "{work:?}");
    assert_eq!(work.read_ahead_failures, 0, "{work:?}");
    assert!(work.evictions > 0, "{work:?}");
    assert_eq!(
        store.repeated_scan.load(Ordering::SeqCst),
        0,
        "16 MiB cache scan must not self-evict unread chunks from 4 MiB probation"
    );

    for id in &hot_ids {
        assert_eq!(client.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    assert_eq!(
        store.hot_demands.load(Ordering::SeqCst),
        0,
        "10 MiB hot set must survive 32 MiB scan on 16 MiB cache"
    );
}

#[test]
fn empty_16_mib_cache_single_pass_scan_has_no_premature_rereads() {
    // Empty 16 MiB cache scanning a 40 MiB file (> SHORT_SERVED = 33 MiB,
    // verifying probation cap keeps background steps within 4 MiB probation).
    let f = fixture_with(noise(40 * MIB, 0x6958));
    let (base, _client, store, cache) = open_pair(&f, BTreeMap::new(), 16 * MIB, true);
    let holders = Arc::strong_count(&cache);

    scan_sequential(&base, &f.bytes);
    await_ended(&cache, holders);
    let work = cache.diagnostics().unwrap();
    assert!(work.background_read_aheads >= 8, "{work:?}");
    assert_eq!(work.read_ahead_failures, 0, "{work:?}");
    assert!(work.evictions > 0, "{work:?}");
    assert_eq!(
        store.repeated_scan.load(Ordering::SeqCst),
        0,
        "single-pass scan on empty 16 MiB cache must fetch each chunk once"
    );
}

#[test]
fn failed_background_readahead_caches_nothing_and_preserves_hot_set() {
    let f = fixture_with(noise(32 * MIB, 0x2958));
    let (hot_map, hot_ids) = hot_objects(16, 64 * 1024);
    let (base, client, store, cache) = open_pair(&f, hot_map, 16 * MIB, true);
    let holders = Arc::strong_count(&cache);
    store.fail_fresh.store(true, Ordering::SeqCst);

    for id in &hot_ids {
        assert_eq!(client.read_canonical(*id).unwrap().len(), 64 * 1024);
    }
    store.hot_demands.store(0, Ordering::SeqCst);

    // Read enough to trigger background fetch (which fails) while inline reads succeed.
    scan_sequential(&base, &f.bytes[..6 * MIB]);
    await_ended(&cache, holders);
    let work = cache.diagnostics().unwrap();
    assert!(work.read_ahead_failures >= 1, "{work:?}");

    for id in &hot_ids {
        assert_eq!(client.read_canonical(*id).unwrap().len(), 64 * 1024);
    }
    assert_eq!(store.hot_demands.load(Ordering::SeqCst), 0);
}

#[test]
fn inline_readahead_without_fresh_source_keeps_normal_lru_behavior() {
    let f = fixture_with(noise(24 * MIB, 0x3958));
    let (hot_map, hot_ids) = hot_objects(40, 100 * 1024);
    let (base, client, store, cache) = open_pair(&f, hot_map, 16 * MIB, false);

    for id in &hot_ids {
        assert_eq!(client.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    store.hot_demands.store(0, Ordering::SeqCst);

    // Without a fresh source, read-ahead runs inline (`probation == false`) via normal LRU.
    scan_sequential(&base, &f.bytes);
    let work = cache.diagnostics().unwrap();
    assert_eq!(work.background_read_aheads, 0, "{work:?}");
    assert!(work.evictions > 0, "{work:?}");
    for id in &hot_ids {
        assert_eq!(client.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    assert!(
        store.hot_demands.load(Ordering::SeqCst) > 0,
        "inline non-background read-ahead retains normal-LRU eviction semantics"
    );
}
