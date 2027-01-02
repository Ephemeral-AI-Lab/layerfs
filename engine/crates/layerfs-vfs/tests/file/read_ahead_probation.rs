//! #1958: mounted sequential chunk reads (first ramp, background steps, inline
//! fallback, and continuing waves/navigation) use bounded probation and scan
//! intent without promoting single-pass scans or polluting the demand LRU.
use crate::common;
use common::{fixture_with, Fixture, Store};
use layerfs_content::{AuthenticatedObjects, ContentError, ContentResult, ObjectId};
use layerfs_vfs::{BaseView, CanonicalCache, CanonicalClient, SiblingReads};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MIB: usize = 1024 * 1024;
const READ: u32 = 128 * 1024;

#[derive(Default)]
struct Gate {
    closed: Mutex<bool>,
    changed: Condvar,
    waiting: AtomicUsize,
}
impl Gate {
    fn set_closed(&self, closed: bool) {
        *self.closed.lock().unwrap() = closed;
        self.changed.notify_all();
    }
    fn pass(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut closed = self.closed.lock().unwrap();
        self.waiting.fetch_add(1, Ordering::SeqCst);
        while *closed {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "gate stayed closed");
            closed = self.changed.wait_timeout(closed, left).unwrap().0;
        }
        self.waiting.fetch_sub(1, Ordering::SeqCst);
    }
    fn await_waiting(&self, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.waiting.load(Ordering::SeqCst) < n {
            assert!(Instant::now() < deadline, "demand did not reach gate");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

#[derive(Clone, Copy)]
enum Fault {
    None,
    Fail,
    Panic,
    ShortBatch,
    WrongId,
    Oversized,
}

type DuringFn = Box<dyn FnOnce() + Send>;

#[derive(Clone)]
struct CombinedStore {
    fixture: Store,
    hot: Arc<BTreeMap<ObjectId, Vec<u8>>>,
    hot_demands: Arc<AtomicUsize>,
    fresh_batches: Arc<AtomicUsize>,
    fresh_bytes: Arc<Mutex<Vec<usize>>>,
    fresh_ids: Arc<Mutex<Vec<ObjectId>>>,
    inline_ahead_batches: Arc<AtomicUsize>,
    scan_batches: Arc<AtomicUsize>,
    seen_scan: Arc<Mutex<BTreeSet<ObjectId>>>,
    repeated_scan: Arc<AtomicUsize>,
    fault: Arc<Mutex<Fault>>,
    gate: Arc<Gate>,
    during: Arc<Mutex<Option<DuringFn>>>,
    is_fresh: bool,
    closing: Arc<AtomicBool>,
}

impl AuthenticatedObjects for CombinedStore {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        let fault = if self.is_fresh {
            self.fresh_batches.fetch_add(1, Ordering::SeqCst);
            self.scan_batches.fetch_add(1, Ordering::SeqCst);
            self.fresh_ids.lock().unwrap().extend_from_slice(ids);
            self.gate.pass();
            *self.fault.lock().unwrap()
        } else {
            if ids.len() > 32 {
                self.inline_ahead_batches.fetch_add(1, Ordering::SeqCst);
                if let Some(cb) = self.during.lock().unwrap().take() {
                    cb();
                }
            }
            Fault::None
        };
        match fault {
            Fault::Fail => {
                return Err(ContentError::ProviderFailure {
                    what: "test background failure",
                });
            }
            Fault::Panic => panic!("test background panic"),
            Fault::ShortBatch => return Ok(Vec::new()),
            Fault::WrongId => {
                let mut out = self.fixture.read_canonical_batch(ids)?;
                if let Some(first) = out.first_mut() {
                    first[0] ^= 0xFF;
                }
                return Ok(out);
            }
            Fault::Oversized => {
                return Ok(ids.iter().map(|_| vec![0u8; 16 * MIB + 1]).collect());
            }
            Fault::None => {}
        }
        let mut out = Vec::with_capacity(ids.len());
        let mut saw_scan = false;
        let mut batch_bytes = 0usize;
        for id in ids {
            if let Some(body) = self.hot.get(id) {
                self.hot_demands.fetch_add(1, Ordering::SeqCst);
                out.push(body.clone());
            } else {
                saw_scan = true;
                if !self.seen_scan.lock().unwrap().insert(*id) {
                    self.repeated_scan.fetch_add(1, Ordering::SeqCst);
                }
                let got = self.fixture.read_canonical_batch(&[*id])?;
                batch_bytes += got[0].len();
                out.extend(got);
            }
        }
        if self.is_fresh {
            self.fresh_bytes.lock().unwrap().push(batch_bytes);
        } else if saw_scan {
            self.scan_batches.fetch_add(1, Ordering::SeqCst);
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

fn new_store(f: &Fixture, hot: Arc<BTreeMap<ObjectId, Vec<u8>>>) -> CombinedStore {
    CombinedStore {
        fixture: f.store.clone(),
        hot,
        hot_demands: Arc::default(),
        fresh_batches: Arc::default(),
        fresh_bytes: Arc::default(),
        fresh_ids: Arc::default(),
        inline_ahead_batches: Arc::default(),
        scan_batches: Arc::default(),
        seen_scan: Arc::default(),
        repeated_scan: Arc::default(),
        fault: Arc::new(Mutex::new(Fault::None)),
        gate: Arc::default(),
        during: Arc::default(),
        is_fresh: false,
        closing: Arc::default(),
    }
}

fn view_with_cache(
    f: &Fixture,
    store: &CombinedStore,
    cache: &Arc<CanonicalCache>,
    with_fresh: bool,
) -> (BaseView, Arc<CanonicalClient>) {
    let client = if with_fresh {
        let fresh = CombinedStore {
            is_fresh: true,
            ..store.clone()
        };
        CanonicalClient::with_cache(
            Arc::new(store.clone()),
            Some(Arc::new(f.store.clone())),
            Arc::clone(cache),
        )
        .with_fresh_source(
            Arc::new(move || Arc::new(fresh.clone())),
            store.closing.clone(),
        )
    } else {
        CanonicalClient::with_cache(
            Arc::new(store.clone()),
            Some(Arc::new(f.store.clone())),
            Arc::clone(cache),
        )
    };
    let client = Arc::new(client);
    let base = BaseView::open(Arc::clone(&client), f.root, f.scope).unwrap();
    (base, client)
}

fn read_at(base: &BaseView, bytes: &[u8], off: u64) {
    let mut out = Vec::new();
    base.plan_read(8, off, READ)
        .unwrap()
        .emit(&mut out)
        .unwrap();
    assert!(!out.is_empty());
    assert_eq!(
        out,
        bytes[off as usize..off as usize + out.len()],
        "at {off}"
    );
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

fn await_ended(cache: &Arc<CanonicalCache>, holders: usize) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Arc::strong_count(cache) > holders {
        assert!(Instant::now() < deadline, "background fetch did not finish");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn saturated_probation_and_two_pass_scan_preserve_hot_set() {
    // 1. 64 MiB cache, 47 MiB hot set (480 x 100 KiB ~= 46.99 MiB charged, leaving ~1 MiB for metadata inside 3C/4), 2-pass 80 MiB scan.
    let f = fixture_with(noise(80 * MIB, 0x1958));
    let (hot_map, hot_ids) = hot_objects(480, 100 * 1024);
    let cache = Arc::new(CanonicalCache::new(64 * MIB));
    let store = new_store(&f, Arc::new(hot_map));
    let (base, client) = view_with_cache(&f, &store, &cache, true);
    let holders = Arc::strong_count(&cache);
    for id in &hot_ids {
        assert_eq!(client.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    store.hot_demands.store(0, Ordering::SeqCst);
    for pass in 0..2 {
        store.seen_scan.lock().unwrap().clear();
        store.repeated_scan.store(0, Ordering::SeqCst);
        scan_sequential(&base, &f.bytes);
        await_ended(&cache, holders);
        for id in &hot_ids {
            assert_eq!(client.read_canonical(*id).unwrap().len(), 100 * 1024);
        }
        assert_eq!(store.hot_demands.load(Ordering::SeqCst), 0, "pass {pass}");
        assert_eq!(
            store.repeated_scan.load(Ordering::SeqCst),
            0,
            "pass {pass} self-evicted"
        );
    }

    // 2. Fresh 64 MiB cache, 47 MiB hot set (468 x 100 KiB), 2 concurrent 80 MiB streams.
    let f2 = fixture_with(noise(80 * MIB, 0x8958));
    let (hot64_2, ids64_2) = hot_objects(468, 100 * 1024);
    let hot64_2 = Arc::new(hot64_2);
    let cache64_2 = Arc::new(CanonicalCache::new(64 * MIB));
    let s64a = new_store(&f, Arc::clone(&hot64_2));
    let s64b = CombinedStore {
        fixture: f2.store.clone(),
        hot: Arc::clone(&hot64_2),
        hot_demands: s64a.hot_demands.clone(),
        fresh_batches: s64a.fresh_batches.clone(),
        fresh_bytes: Arc::default(),
        fresh_ids: Arc::default(),
        inline_ahead_batches: s64a.inline_ahead_batches.clone(),
        scan_batches: s64a.scan_batches.clone(),
        seen_scan: s64a.seen_scan.clone(),
        repeated_scan: s64a.repeated_scan.clone(),
        fault: Arc::new(Mutex::new(Fault::None)),
        gate: Arc::default(),
        during: Arc::default(),
        is_fresh: false,
        closing: Arc::default(),
    };
    let (b64a, c64a) = view_with_cache(&f, &s64a, &cache64_2, true);
    let (b64b, _) = view_with_cache(&f2, &s64b, &cache64_2, true);
    let h64_2 = Arc::strong_count(&cache64_2);
    for id in &ids64_2 {
        assert_eq!(c64a.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    s64a.hot_demands.store(0, Ordering::SeqCst);
    let mut off = 0usize;
    while off < f.bytes.len() {
        if off == 12 * MIB {
            assert!(
                s64a.repeated_scan.load(Ordering::SeqCst) <= 32,
                "2-stream 64 MiB ramp overshoot"
            );
            s64a.seen_scan.lock().unwrap().clear();
            s64a.repeated_scan.store(0, Ordering::SeqCst);
        }
        for (b, bytes) in [(&b64a, &f.bytes), (&b64b, &f2.bytes)] {
            read_at(b, bytes, off as u64);
        }
        off += READ as usize;
    }
    await_ended(&cache64_2, h64_2);
    for id in &ids64_2 {
        assert_eq!(c64a.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    assert_eq!(
        s64a.hot_demands.load(Ordering::SeqCst),
        0,
        "2-stream 64 MiB hot evicted"
    );
    assert_eq!(
        s64a.repeated_scan.load(Ordering::SeqCst),
        0,
        "2-stream 64 MiB self-evicted unread chunks"
    );

    // 3. 16 MiB cache, 12 MiB hot set (118 x 100 KiB), 1-stream 24 MiB scan (saturated 4 MiB probation).
    let f16 = fixture_with(noise(24 * MIB, 0x2958));
    let (hot16, ids16) = hot_objects(118, 100 * 1024);
    let hot16 = Arc::new(hot16);
    let cache16 = Arc::new(CanonicalCache::new(16 * MIB));
    let store16 = new_store(&f16, Arc::clone(&hot16));
    let (b16, c16) = view_with_cache(&f16, &store16, &cache16, true);
    let h16 = Arc::strong_count(&cache16);
    for id in &ids16 {
        assert_eq!(c16.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    store16.hot_demands.store(0, Ordering::SeqCst);
    scan_sequential(&b16, &f16.bytes);
    await_ended(&cache16, h16);
    for id in &ids16 {
        assert_eq!(c16.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    assert_eq!(
        store16.hot_demands.load(Ordering::SeqCst),
        0,
        "16 MiB hot evicted"
    );
    assert_eq!(
        store16.repeated_scan.load(Ordering::SeqCst),
        0,
        "16 MiB probation self-evicted"
    );

    // 4. Fresh 16 MiB cache, 12 MiB hot set, 2 concurrent 24 MiB streams (triggers mounted inline fallback).
    let f16b = fixture_with(noise(24 * MIB, 0x3958));
    let cache16_2 = Arc::new(CanonicalCache::new(16 * MIB));
    let s16a = new_store(&f16, Arc::clone(&hot16));
    let s16b = CombinedStore {
        fixture: f16b.store.clone(),
        hot: Arc::clone(&hot16),
        hot_demands: s16a.hot_demands.clone(),
        fresh_batches: s16a.fresh_batches.clone(),
        fresh_bytes: Arc::default(),
        fresh_ids: Arc::default(),
        inline_ahead_batches: s16a.inline_ahead_batches.clone(),
        scan_batches: s16a.scan_batches.clone(),
        seen_scan: s16a.seen_scan.clone(),
        repeated_scan: s16a.repeated_scan.clone(),
        fault: Arc::new(Mutex::new(Fault::None)),
        gate: Arc::default(),
        during: Arc::default(),
        is_fresh: false,
        closing: Arc::default(),
    };
    let (b16a, c16a) = view_with_cache(&f16, &s16a, &cache16_2, true);
    let (b16b, _) = view_with_cache(&f16b, &s16b, &cache16_2, true);
    let h16_2 = Arc::strong_count(&cache16_2);
    for id in &ids16 {
        assert_eq!(c16a.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    s16a.hot_demands.store(0, Ordering::SeqCst);
    let mut off = 0usize;
    while off < f16.bytes.len() {
        if off == 6 * MIB {
            assert!(
                s16a.repeated_scan.load(Ordering::SeqCst) <= 32,
                "2-stream 16 MiB ramp overshoot"
            );
            s16a.seen_scan.lock().unwrap().clear();
            s16a.repeated_scan.store(0, Ordering::SeqCst);
        }
        for (b, bytes) in [(&b16a, &f16.bytes), (&b16b, &f16b.bytes)] {
            read_at(b, bytes, off as u64);
        }
        off += READ as usize;
    }
    await_ended(&cache16_2, h16_2);
    for id in &ids16 {
        assert_eq!(c16a.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    assert_eq!(
        s16a.hot_demands.load(Ordering::SeqCst),
        0,
        "2-stream 16 MiB inline fallback evicted hot set"
    );
    assert_eq!(
        s16a.repeated_scan.load(Ordering::SeqCst),
        0,
        "2-stream 16 MiB self-evicted unread chunks"
    );
}

#[test]
fn churn_5_then_32_closed_workspaces_and_late_completion() {
    let f = fixture_with(noise(80 * MIB, 0x7958));
    let cache = Arc::new(CanonicalCache::new(64 * MIB));
    let mut flags = Vec::new();
    for batch in [5usize, 32usize] {
        for _ in 0..batch {
            let store = new_store(&f, Arc::new(BTreeMap::new()));
            let flag = Arc::clone(&store.closing);
            let (base, _) = view_with_cache(&f, &store, &cache, true);
            read_at(&base, &f.bytes, 0);
            read_at(&base, &f.bytes, READ as u64);
            flag.store(true, Ordering::Release);
            drop(base);
            drop(store);
            flags.push(flag);
        }
        await_ended(&cache, 1);
        // Survivor reads a distinct uncached file and receives a full solo background step (~6-7 MiB on empty 64 MiB).
        let f_surv = fixture_with(noise(80 * MIB, 0x7959 + batch as u64));
        let s_store = new_store(&f_surv, Arc::new(BTreeMap::new()));
        let (survivor, _) = view_with_cache(&f_surv, &s_store, &cache, true);
        let holders = Arc::strong_count(&cache);
        read_at(&survivor, &f_surv.bytes, 0);
        read_at(&survivor, &f_surv.bytes, READ as u64);
        await_ended(&cache, holders);
        let max_step = s_store
            .fresh_bytes
            .lock()
            .unwrap()
            .iter()
            .copied()
            .max()
            .unwrap_or(0);
        assert!(
            max_step >= 5 * MIB,
            "expected solo step >= 5 MiB, got {max_step}"
        );
        s_store.closing.store(true, Ordering::Release);
        drop(survivor);
        drop(s_store);
        await_ended(&cache, 1);
        for flag in &flags {
            assert_eq!(Arc::strong_count(flag), 1, "leaked closed owner ref");
        }
    }

    // Close-race: already-closed owner launches zero background fetches and leaks no ref.
    let closed_store = new_store(&f, Arc::new(BTreeMap::new()));
    let closed_flag = Arc::clone(&closed_store.closing);
    closed_flag.store(true, Ordering::Release);
    let (closed_base, _) = view_with_cache(&f, &closed_store, &cache, true);
    read_at(&closed_base, &f.bytes, 0);
    read_at(&closed_base, &f.bytes, READ as u64);
    assert_eq!(closed_store.fresh_batches.load(Ordering::SeqCst), 0);
    drop(closed_base);
    drop(closed_store);
    await_ended(&cache, 1);
    assert_eq!(Arc::strong_count(&closed_flag), 1);

    // Late completion: stall W1 background fetch while 4 peer slots trigger inline fallback,
    // then release W1 after successor completes.
    let lcache = Arc::new(CanonicalCache::new(64 * MIB));
    let s1 = new_store(&f, Arc::new(BTreeMap::new()));
    let (b1, _) = view_with_cache(&f, &s1, &lcache, true);
    s1.gate.set_closed(true);
    read_at(&b1, &f.bytes, 0);
    read_at(&b1, &f.bytes, READ as u64);
    s1.gate.await_waiting(1);
    let peers: Vec<_> = (0..3)
        .map(|_| {
            let ps = new_store(&f, Arc::new(BTreeMap::new()));
            ps.gate.set_closed(true);
            let (pb, _) = view_with_cache(&f, &ps, &lcache, true);
            read_at(&pb, &f.bytes, 0);
            read_at(&pb, &f.bytes, READ as u64);
            ps.gate.await_waiting(1);
            (pb, ps)
        })
        .collect();
    // With all 4 background slots occupied, W1 triggers inline fallback cleanly past its stalled 2.25..10.25 MiB window.
    read_at(&b1, &f.bytes, 12 * MIB as u64);
    read_at(&b1, &f.bytes, 12 * MIB as u64 + READ as u64);
    // Release old stalled fetches after successor inline work.
    s1.gate.set_closed(false);
    for (_, ps) in &peers {
        ps.gate.set_closed(false);
    }
    drop(peers);
    drop(b1);
    await_ended(&lcache, 1);
    assert_eq!(lcache.diagnostics().unwrap().read_ahead_failures, 0);
}

#[test]
fn stalled_peer_and_cursor_eviction_do_not_block_or_duplicate() {
    let f = fixture_with(noise(16 * MIB, 0x4958));
    let cache = Arc::new(CanonicalCache::new(64 * MIB));
    let s1 = new_store(&f, Arc::new(BTreeMap::new()));
    let s2 = new_store(&f, Arc::new(BTreeMap::new()));
    let (b1, _) = view_with_cache(&f, &s1, &cache, true);
    let (b2, _) = view_with_cache(&f, &s2, &cache, true);

    s1.gate.set_closed(true);
    read_at(&b1, &f.bytes, 0);
    read_at(&b1, &f.bytes, READ as u64);
    s1.gate.await_waiting(1);
    scan_sequential(&b2, &f.bytes);
    s1.closing.store(true, Ordering::Release);
    s1.gate.set_closed(false);
    await_ended(&cache, 3);
    assert_eq!(cache.diagnostics().unwrap().read_ahead_failures, 0);
    let before = s1.fresh_batches.load(Ordering::SeqCst);
    read_at(&b1, &f.bytes, 8 * MIB as u64);
    assert_eq!(s1.fresh_batches.load(Ordering::SeqCst), before);

    // Evict W1's cursor during W1's inline first ramp via 32 peer cursors.
    let cache2 = Arc::new(CanonicalCache::new(64 * MIB));
    let s3 = new_store(&f, Arc::new(BTreeMap::new()));
    let (b3, _) = view_with_cache(&f, &s3, &cache2, true);
    let b3_arc = Arc::new(b3);
    let bytes_clone = f.bytes.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let b3_wait = Arc::clone(&b3_arc);
    let b3_other = Arc::clone(&b3_arc);
    let peer = new_store(&f, Arc::new(BTreeMap::new()));
    let (bp, _) = view_with_cache(&f, &peer, &cache2, true);
    *s3.during.lock().unwrap() = Some(Box::new(move || {
        for i in 0..32u64 {
            let off = (i * 256 * 1024) % (15 * MIB as u64);
            read_at(&bp, &bytes_clone, off);
        }
        read_at(&b3_other, &bytes_clone, 12 * MIB as u64);
        let bytes_wait = bytes_clone.clone();
        let h = std::thread::spawn(move || {
            read_at(&b3_wait, &bytes_wait, 2 * READ as u64);
        });
        std::thread::sleep(Duration::from_millis(100));
        tx.send(h).unwrap();
    }));
    read_at(&b3_arc, &f.bytes, 0);
    read_at(&b3_arc, &f.bytes, READ as u64);
    rx.recv_timeout(Duration::from_secs(10))
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(
        s3.repeated_scan.load(Ordering::SeqCst),
        0,
        "evicted cursor duplicated fetch"
    );
}

struct PartialSiblingError {
    ok_id: ObjectId,
    ok_body: Vec<u8>,
}
impl AuthenticatedObjects for PartialSiblingError {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        ids.iter()
            .map(|id| {
                if *id == self.ok_id {
                    Ok(self.ok_body.clone())
                } else {
                    Err(ContentError::MissingObject)
                }
            })
            .collect()
    }
}
impl SiblingReads for PartialSiblingError {
    fn read_siblings(&self, ids: &[ObjectId]) -> ContentResult<Vec<ContentResult<Vec<u8>>>> {
        Ok(ids
            .iter()
            .map(|id| {
                if *id == self.ok_id {
                    Ok(self.ok_body.clone())
                } else {
                    Err(ContentError::MissingObject)
                }
            })
            .collect())
    }
}

#[test]
fn failed_and_malformed_batches_cache_nothing() {
    let f = fixture_with(noise(24 * MIB, 0x5958));
    for fault in [
        Fault::Fail,
        Fault::Panic,
        Fault::ShortBatch,
        Fault::WrongId,
        Fault::Oversized,
    ] {
        let (hot_map, hot_ids) = hot_objects(16, 64 * 1024);
        let cache = Arc::new(CanonicalCache::new(16 * MIB));
        let store = new_store(&f, Arc::new(hot_map));
        let (base, client) = view_with_cache(&f, &store, &cache, true);
        let holders = Arc::strong_count(&cache);
        for id in &hot_ids {
            assert_eq!(client.read_canonical(*id).unwrap().len(), 64 * 1024);
        }
        store.hot_demands.store(0, Ordering::SeqCst);
        *store.fault.lock().unwrap() = fault;
        read_at(&base, &f.bytes, 0);
        read_at(&base, &f.bytes, READ as u64);
        await_ended(&cache, holders);
        let work = cache.diagnostics().unwrap();
        assert!(work.read_ahead_failures >= 1, "expected failure for fault");
        // Verify none of the failed background batch's IDs were admitted to the cache.
        let attempted: Vec<ObjectId> = store.fresh_ids.lock().unwrap().clone();
        assert!(!attempted.is_empty(), "expected attempted background IDs");
        let cached = client.cached_canonical_batch(&attempted, 16 * MIB).unwrap();
        assert!(
            cached.iter().all(Option::is_none),
            "failed batch admitted objects to cache"
        );
        for id in &hot_ids {
            assert_eq!(client.read_canonical(*id).unwrap().len(), 64 * 1024);
        }
        assert_eq!(store.hot_demands.load(Ordering::SeqCst), 0);
    }

    // Sibling per-object error stays isolated from the demanded object.
    let ok_body = b"ok-demanded".to_vec();
    let ok_id = ObjectId::for_bytes(&ok_body);
    let bad_id = ObjectId::for_bytes(b"bad-sibling");
    let src = Arc::new(PartialSiblingError {
        ok_id,
        ok_body: ok_body.clone(),
    });
    let client = CanonicalClient::new(
        Arc::clone(&src) as Arc<dyn AuthenticatedObjects + Send + Sync>,
        16 * MIB,
    )
    .with_sibling_reads(src);
    let (demanded, ahead) = client
        .read_canonical_shared_ahead(ok_id, &[bad_id])
        .unwrap();
    assert_eq!(demanded.as_slice(), ok_body.as_slice());
    assert!(ahead[0].as_ref().unwrap().is_err());
    assert!(client.cached_canonical_batch(&[ok_id], 1024).unwrap()[0].is_some());
    assert!(client.cached_canonical_batch(&[bad_id], 1024).unwrap()[0].is_none());
}

#[test]
fn tiny_cache_8_mib_bypasses_read_ahead_and_non_fresh_keeps_normal_lru() {
    let f = fixture_with(noise(24 * MIB, 0x3958));
    // 8 MiB (< READ_AHEAD_CACHE = 16 MiB): zero background or inline read-ahead.
    let small_cache = Arc::new(CanonicalCache::new(8 * MIB));
    let small_store = new_store(&f, Arc::new(BTreeMap::new()));
    let (small_base, _) = view_with_cache(&f, &small_store, &small_cache, true);
    scan_sequential(&small_base, &f.bytes);
    assert_eq!(small_cache.diagnostics().unwrap().background_read_aheads, 0);
    assert_eq!(small_store.inline_ahead_batches.load(Ordering::SeqCst), 0);

    // Non-fresh inline read-ahead (Commit / captured / tests) keeps normal LRU.
    let (hot_map, hot_ids) = hot_objects(40, 100 * 1024);
    let cache = Arc::new(CanonicalCache::new(16 * MIB));
    let store = new_store(&f, Arc::new(hot_map));
    let (base, client) = view_with_cache(&f, &store, &cache, false);
    for id in &hot_ids {
        assert_eq!(client.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    store.hot_demands.store(0, Ordering::SeqCst);
    scan_sequential(&base, &f.bytes);
    let work = cache.diagnostics().unwrap();
    assert_eq!(work.background_read_aheads, 0, "{work:?}");
    assert!(work.evictions > 0, "{work:?}");
    for id in &hot_ids {
        assert_eq!(client.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    assert!(store.hot_demands.load(Ordering::SeqCst) > 0);
}

#[test]
fn mixed_retention_1_2_4_8_readers_preserves_all_hot_objects() {
    let f_pool: Vec<Fixture> = (0..8u64)
        .map(|i| fixture_with(noise(24 * MIB, 0x9000 + i)))
        .collect();
    for readers in [1usize, 2, 4, 8] {
        let (hot_map, hot_ids) = hot_objects(400, 100 * 1024);
        let hot = Arc::new(hot_map);
        let cache = Arc::new(CanonicalCache::new(64 * MIB));
        let shared_hot_demands = Arc::default();
        let mut views = Vec::new();
        let mut clients = Vec::new();
        for f in &f_pool[..readers] {
            let s = CombinedStore {
                fixture: f.store.clone(),
                hot: Arc::clone(&hot),
                hot_demands: Arc::clone(&shared_hot_demands),
                fresh_batches: Arc::default(),
                fresh_bytes: Arc::default(),
                fresh_ids: Arc::default(),
                inline_ahead_batches: Arc::default(),
                scan_batches: Arc::default(),
                seen_scan: Arc::default(),
                repeated_scan: Arc::default(),
                fault: Arc::new(Mutex::new(Fault::None)),
                gate: Arc::default(),
                during: Arc::default(),
                is_fresh: false,
                closing: Arc::default(),
            };
            let (b, c) = view_with_cache(f, &s, &cache, true);
            views.push((b, &f.bytes));
            clients.push(c);
        }
        for id in &hot_ids {
            assert_eq!(clients[0].read_canonical(*id).unwrap().len(), 100 * 1024);
        }
        shared_hot_demands.store(0, Ordering::SeqCst);
        let holders = Arc::strong_count(&cache);
        let mut off = 0usize;
        while off < 24 * MIB {
            for (b, bytes) in &views {
                read_at(b, bytes, off as u64);
            }
            off += READ as usize;
        }
        await_ended(&cache, holders);
        for id in &hot_ids {
            assert_eq!(clients[0].read_canonical(*id).unwrap().len(), 100 * 1024);
        }
        assert_eq!(
            shared_hot_demands.load(Ordering::SeqCst),
            0,
            "readers={readers} evicted hot objects"
        );
    }
}

#[test]
fn capacities_shared_root_short_prefix_and_rescan_invariants() {
    // 1. Capacities 8, 16, 64, 256 MiB: 8 MiB bypasses read-ahead; 16/64/256 MiB retain 100% of 1/2-cap hot set.
    let f_scan = fixture_with(noise(24 * MIB, 0xA100));
    let c8 = Arc::new(CanonicalCache::new(8 * MIB));
    let s8 = new_store(&f_scan, Arc::new(BTreeMap::new()));
    let (b8, _) = view_with_cache(&f_scan, &s8, &c8, true);
    scan_sequential(&b8, &f_scan.bytes);
    assert_eq!(c8.diagnostics().unwrap().background_read_aheads, 0);
    assert_eq!(s8.inline_ahead_batches.load(Ordering::SeqCst), 0);

    for (cap_mib, hot_count, hot_size) in
        [(16, 80, 100 * 1024), (64, 320, 100 * 1024), (256, 128, MIB)]
    {
        let (hot_map, hot_ids) = hot_objects(hot_count, hot_size);
        let cache = Arc::new(CanonicalCache::new(cap_mib * MIB));
        let store = new_store(&f_scan, Arc::new(hot_map));
        let (base, client) = view_with_cache(&f_scan, &store, &cache, true);
        let holders = Arc::strong_count(&cache);
        for id in &hot_ids {
            assert_eq!(client.read_canonical(*id).unwrap().len(), hot_size);
        }
        store.hot_demands.store(0, Ordering::SeqCst);
        scan_sequential(&base, &f_scan.bytes);
        await_ended(&cache, holders);
        for id in &hot_ids {
            assert_eq!(client.read_canonical(*id).unwrap().len(), hot_size);
        }
        assert_eq!(
            store.hot_demands.load(Ordering::SeqCst),
            0,
            "cap={cap_mib} MiB"
        );
    }

    // 2. Shared-root identical concurrent reads from 2 Workspaces keep 100% hot retention.
    let (hot_map, hot_ids) = hot_objects(320, 100 * 1024);
    let hot = Arc::new(hot_map);
    let cache = Arc::new(CanonicalCache::new(64 * MIB));
    let s1 = new_store(&f_scan, Arc::clone(&hot));
    let s2 = new_store(&f_scan, Arc::clone(&hot));
    let (b1, c1) = view_with_cache(&f_scan, &s1, &cache, true);
    let (b2, _) = view_with_cache(&f_scan, &s2, &cache, true);
    let holders = Arc::strong_count(&cache);
    for id in &hot_ids {
        assert_eq!(c1.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    s1.hot_demands.store(0, Ordering::SeqCst);
    s2.hot_demands.store(0, Ordering::SeqCst);
    let mut off = 0usize;
    while off < f_scan.bytes.len() {
        read_at(&b1, &f_scan.bytes, off as u64);
        read_at(&b2, &f_scan.bytes, off as u64);
        off += READ as usize;
    }
    await_ended(&cache, holders);
    for id in &hot_ids {
        assert_eq!(c1.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    assert_eq!(
        s1.hot_demands.load(Ordering::SeqCst) + s2.hot_demands.load(Ordering::SeqCst),
        0
    );

    // 3. Short 2 MiB early-exit prefix on an 80 MiB file bounds wasted prefetch and preserves hot set.
    let f80 = fixture_with(noise(80 * MIB, 0xA200));
    let (hot_p, ids_p) = hot_objects(320, 100 * 1024);
    let cache_p = Arc::new(CanonicalCache::new(64 * MIB));
    let store_p = new_store(&f80, Arc::new(hot_p));
    let (bp, cp) = view_with_cache(&f80, &store_p, &cache_p, true);
    let hp = Arc::strong_count(&cache_p);
    for id in &ids_p {
        assert_eq!(cp.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    store_p.hot_demands.store(0, Ordering::SeqCst);
    let mut off = 0usize;
    while off < 2 * MIB {
        read_at(&bp, &f80.bytes, off as u64);
        off += READ as usize;
    }
    await_ended(&cache_p, hp);
    let bg_bytes: usize = store_p.fresh_bytes.lock().unwrap().iter().sum();
    assert!(
        bg_bytes <= 16 * MIB,
        "excessive prefix prefetch: {bg_bytes}"
    );
    for id in &ids_p {
        assert_eq!(cp.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    assert_eq!(store_p.hot_demands.load(Ordering::SeqCst), 0);

    // 4. Second scan of a 32 MiB file on 64 MiB cache: empty hot -> 0 new batches; 40 MiB hot -> 100% hot retention.
    let f32 = fixture_with(noise(32 * MIB, 0xA300));
    let c_empty = Arc::new(CanonicalCache::new(64 * MIB));
    let s_empty = new_store(&f32, Arc::new(BTreeMap::new()));
    let (b_empty, _) = view_with_cache(&f32, &s_empty, &c_empty, true);
    let h_empty = Arc::strong_count(&c_empty);
    scan_sequential(&b_empty, &f32.bytes);
    await_ended(&c_empty, h_empty);
    s_empty.scan_batches.store(0, Ordering::SeqCst);
    scan_sequential(&b_empty, &f32.bytes);
    await_ended(&c_empty, h_empty);
    assert_eq!(
        s_empty.scan_batches.load(Ordering::SeqCst),
        0,
        "2nd scan of 32 MiB file missed borrowed probation"
    );

    let (hot40, ids40) = hot_objects(400, 100 * 1024);
    let c_hot = Arc::new(CanonicalCache::new(64 * MIB));
    let s_hot = new_store(&f32, Arc::new(hot40));
    let (b_hot, cl_hot) = view_with_cache(&f32, &s_hot, &c_hot, true);
    let h_hot = Arc::strong_count(&c_hot);
    for id in &ids40 {
        assert_eq!(cl_hot.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    s_hot.hot_demands.store(0, Ordering::SeqCst);
    for _ in 0..2 {
        scan_sequential(&b_hot, &f32.bytes);
        await_ended(&c_hot, h_hot);
    }
    for id in &ids40 {
        assert_eq!(cl_hot.read_canonical(*id).unwrap().len(), 100 * 1024);
    }
    assert_eq!(s_hot.hot_demands.load(Ordering::SeqCst), 0);
}
