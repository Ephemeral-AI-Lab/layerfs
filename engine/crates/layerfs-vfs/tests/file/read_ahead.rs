//! layerfs-project #97: a sequential base read of committed chunked content
//! fetches the next 8 MiB window's chunks in one upstream demand, within a
//! cache of at least two windows; random reads, small files and a small
//! cache fetch nothing ahead. A read-ahead that stops short of its window
//! (2 KiB chunks: one demand takes 1,023 of a window's 4,096) resumes at the
//! read that passes where it stopped (layerfs-project#272 P4a). With a fresh
//! source a stream's first 2 MiB are fetched in the read that continues it
//! and the rest behind the reads, on a thread of its own, 6 MiB at a time:
//! each chunk is still fetched once (a read arriving while the first fetch
//! runs waits for it), one fetch runs per stream, a stream has less than one
//! and a half windows fetched past its read and one demand per fetch (the
//! fetch before it brought its mapping leaves), a dropped stream cancels its
//! fetch, and a failed fetch, first or behind, is no read's (#413). Public API
//! over a content-built base, with an upstream that records each demand.
use crate::common;
use common::{fixture_built, fixture_with, Fixture, Store};
use layerfs_content::file::mapping::{emit_file_state, ExtentBuilder};
use layerfs_content::{
    AuthenticatedObjects, ConstructionPolicy, ContentError, ContentResult, ObjectId,
};
use layerfs_vfs::{BaseView, CanonicalCache, CanonicalClient};
use std::collections::BTreeSet;
use std::iter::once;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MIB: usize = 1024 * 1024;
/// One kernel read request.
const READ: u32 = 128 * 1024;
/// The large file, serial 8: non-repeating, so no chunk is shared.
const LARGE: usize = 32 * MIB;
/// The read-ahead window the client fetches.
const WINDOW: usize = 8 * MIB;
/// What one fetch behind the reads fetches, and how little is left ahead
/// before the next starts (#413): three quarters of a window.
const STEP: usize = 6 * MIB;
/// What a stream's first fetch reaches past the read that continues it,
/// with a fresh source (#413).
const RAMP: usize = 2 * MIB;

/// The fixture's store, recording the ids and canonical bytes of each demand.
#[derive(Clone)]
struct Recording {
    store: Store,
    demands: Arc<Mutex<Vec<(usize, usize)>>>,
    /// Waited before each demand, as a Store round trip.
    delay: Duration,
    /// A demand naming more ids than this fails.
    most_ids: Arc<Mutex<usize>>,
    /// Every id demanded so far, and per demand that names an id again: its
    /// size and how many of its ids were demanded before.
    named: Arc<Mutex<Named>>,
    /// Run once, inside the first demand naming more than 32 ids (a
    /// read-ahead), as a read the kernel sends while that demand waits.
    during: Arc<Mutex<Option<During>>>,
    /// Whether this is the fresh source (#413): its demands are recorded in
    /// `fresh`, apart from `demands`, and fail when asked to, whichever
    /// thread makes them.
    is_fresh: bool,
    /// What the fresh source's demands see: a stream's first fetch, inside
    /// the read, and the fetches behind the reads (their own thread).
    fresh: Arc<Fresh>,
}
/// One demand of the fresh source: ids, canonical bytes, and whether it was
/// made behind the reads (on a read-ahead thread) rather than by a read.
#[derive(Clone, Copy, Debug)]
struct FreshDemand {
    ids: usize,
    bytes: usize,
    behind: bool,
}
/// What the fresh source's demands see.
#[derive(Default)]
struct Fresh {
    demands: Mutex<Vec<FreshDemand>>,
    /// Every demand of the fresh source fails.
    fail: AtomicBool,
    /// Closed: each demand behind the reads waits until it opens (bounded).
    closed: Mutex<bool>,
    changed: Condvar,
    waiting: AtomicUsize,
    running: AtomicUsize,
    most_running: AtomicUsize,
}
impl Fresh {
    fn set_closed(&self, closed: bool) {
        *self.closed.lock().unwrap() = closed;
        self.changed.notify_all();
    }
    fn pass(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut closed = self.closed.lock().unwrap();
        self.waiting.fetch_add(1, Ordering::SeqCst);
        while *closed {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "the gate stayed closed");
            closed = self.changed.wait_timeout(closed, left).unwrap().0;
        }
        self.waiting.fetch_sub(1, Ordering::SeqCst);
    }
    /// Waits (bounded) until `count` demands wait at the gate.
    fn await_waiting(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.waiting.load(Ordering::SeqCst) < count {
            assert!(Instant::now() < deadline, "no demand reached the gate");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    /// Waits (bounded) until no fetch behind the reads is demanding.
    fn await_idle(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.running.load(Ordering::SeqCst) > 0 {
            assert!(Instant::now() < deadline, "a fetch behind the reads stayed");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn demands(&self) -> Vec<FreshDemand> {
        self.demands.lock().unwrap().clone()
    }
    /// The demands made behind the reads.
    fn behind(&self) -> Vec<FreshDemand> {
        self.demands().into_iter().filter(|d| d.behind).collect()
    }
    /// The demands a read made with the fresh source: a stream's first fetch.
    fn inline(&self) -> Vec<FreshDemand> {
        self.demands().into_iter().filter(|d| !d.behind).collect()
    }
}
const BEHIND: &str = "layerfs-read-ahead";
type Named = (BTreeSet<ObjectId>, Vec<(usize, usize)>);
type During = Box<dyn FnOnce() + Send>;
impl AuthenticatedObjects for Recording {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        if self.is_fresh {
            let fresh = &self.fresh;
            let behind = std::thread::current().name() == Some(BEHIND);
            if behind {
                fresh.pass();
            }
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            let during = (ids.len() > 32).then(|| self.during.lock().unwrap().take());
            if let Some(during) = during.flatten() {
                during();
            }
            let running = fresh.running.fetch_add(1, Ordering::SeqCst) + 1;
            fresh.most_running.fetch_max(running, Ordering::SeqCst);
            let values = if fresh.fail.load(Ordering::SeqCst) {
                Err(ContentError::ProviderFailure {
                    what: "test fresh-source demand",
                })
            } else {
                self.store.read_canonical_batch(ids)
            };
            let bytes = values
                .as_ref()
                .map_or(0, |values| values.iter().map(Vec::len).sum());
            fresh.demands.lock().unwrap().push(FreshDemand {
                ids: ids.len(),
                bytes,
                behind,
            });
            if values.is_ok() {
                let (named, again) = &mut *self.named.lock().unwrap();
                let repeated = ids.iter().filter(|id| !named.insert(**id)).count();
                if repeated > 0 {
                    again.push((ids.len(), repeated));
                }
            }
            fresh.running.fetch_sub(1, Ordering::SeqCst);
            return values;
        }
        if !self.delay.is_zero() {
            std::thread::sleep(self.delay);
        }
        let during = (ids.len() > 32).then(|| self.during.lock().unwrap().take());
        if let Some(during) = during.flatten() {
            during();
        }
        if ids.len() > *self.most_ids.lock().unwrap() {
            return Err(ContentError::ProviderFailure {
                what: "test demand",
            });
        }
        let values = self.store.read_canonical_batch(ids)?;
        let (named, again) = &mut *self.named.lock().unwrap();
        let repeated = ids.iter().filter(|id| !named.insert(**id)).count();
        if repeated > 0 {
            again.push((ids.len(), repeated));
        }
        let bytes = values.iter().map(Vec::len).sum();
        self.demands.lock().unwrap().push((ids.len(), bytes));
        Ok(values)
    }
}

fn noise(length: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

/// `bytes` as distinct 2 KiB chunks, one extent each (#246's fixture), so an
/// 8 MiB window names 4,096 chunks: four times what one demand takes.
fn fragmented(store: &Store, bytes: &[u8]) -> ObjectId {
    let policy = ConstructionPolicy::frozen_default();
    let mut sink = store.clone();
    let mut builder = ExtentBuilder::new(&policy.capacities());
    for piece in bytes.chunks(2048) {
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

fn open(f: &Fixture, cache: usize) -> (BaseView, Recording, Arc<CanonicalCache>) {
    open_delayed(f, cache, Duration::ZERO)
}

fn open_delayed(
    f: &Fixture,
    cache: usize,
    delay: Duration,
) -> (BaseView, Recording, Arc<CanonicalCache>) {
    let recording = Recording {
        store: f.store.clone(),
        demands: Arc::new(Mutex::new(Vec::new())),
        delay,
        most_ids: Arc::new(Mutex::new(usize::MAX)),
        named: Arc::default(),
        during: Arc::default(),
        is_fresh: false,
        fresh: Arc::default(),
    };
    let cache = Arc::new(CanonicalCache::new(cache));
    let client = Arc::new(CanonicalClient::with_cache(
        Arc::new(recording.clone()),
        Some(Arc::new(f.store.clone())),
        cache.clone(),
    ));
    let base = BaseView::open(client, f.root, f.scope).unwrap();
    recording.demands.lock().unwrap().clear();
    (base, recording, cache)
}

/// [`open`] with a fresh source: the read-ahead runs behind the reads (#413).
/// The fresh source records its demands apart (`fresh`), keyed by source.
fn open_behind(f: &Fixture, cache: usize) -> (BaseView, Recording, Arc<CanonicalCache>) {
    open_behind_delayed(f, cache, Duration::ZERO)
}

/// [`open_behind`] with every demand, of either source, waiting `delay`.
fn open_behind_delayed(
    f: &Fixture,
    cache: usize,
    delay: Duration,
) -> (BaseView, Recording, Arc<CanonicalCache>) {
    let recording = Recording {
        store: f.store.clone(),
        demands: Arc::default(),
        delay,
        most_ids: Arc::new(Mutex::new(usize::MAX)),
        named: Arc::default(),
        during: Arc::default(),
        is_fresh: false,
        fresh: Arc::default(),
    };
    let cache = Arc::new(CanonicalCache::new(cache));
    let fresh = Recording {
        is_fresh: true,
        ..recording.clone()
    };
    let client = CanonicalClient::with_cache(
        Arc::new(recording.clone()),
        Some(Arc::new(f.store.clone())),
        cache.clone(),
    )
    .with_fresh_source(Arc::new(
        move || -> Arc<dyn AuthenticatedObjects + Send + Sync> { Arc::new(fresh.clone()) },
    ));
    let base = BaseView::open(Arc::new(client), f.root, f.scope).unwrap();
    recording.demands.lock().unwrap().clear();
    (base, recording, cache)
}

fn read(base: &BaseView, serial: u64, offset: u64, length: u32) -> Vec<u8> {
    let mut out = Vec::new();
    base.plan_read(serial, offset, length)
        .unwrap()
        .emit(&mut out)
        .unwrap();
    out
}

/// Reads all of serial 8 in kernel-sized windows, checking every byte.
fn sequential(base: &BaseView, bytes: &[u8]) {
    let mut offset = 0;
    while offset < bytes.len() {
        let piece = read(base, 8, offset as u64, READ);
        assert!(!piece.is_empty());
        assert_eq!(piece, bytes[offset..offset + piece.len()], "at {offset}");
        offset += piece.len();
    }
}

/// Reads serial 8 round-robin over `cursors`, one kernel-sized window from
/// each in turn, checking every byte; returns each read's time.
fn reads(
    base: &BaseView,
    bytes: &[u8],
    cursors: impl IntoIterator<Item = Range<usize>>,
) -> Vec<Duration> {
    let mut cursors: Vec<_> = cursors.into_iter().collect();
    let mut times = Vec::new();
    while cursors.iter().any(|cursor| cursor.start < cursor.end) {
        for cursor in cursors
            .iter_mut()
            .filter(|cursor| cursor.start < cursor.end)
        {
            let length = cursor.len().min(READ as usize);
            let started = Instant::now();
            let piece = read(base, 8, cursor.start as u64, length as u32);
            times.push(started.elapsed());
            assert_eq!(
                piece,
                bytes[cursor.start..][..length],
                "at {}",
                cursor.start
            );
            cursor.start += length;
        }
    }
    times
}

#[test]
fn a_sequential_read_fetches_each_window_in_one_demand() {
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open(&f, 64 * MIB);
    sequential(&base, &f.bytes);
    let demands = recording.demands.lock().unwrap().clone();
    let largest = demands.iter().map(|(_, bytes)| *bytes).max().unwrap();
    // The windows are fetched whole: about LARGE / WINDOW chunk demands,
    // each about one window, plus the mapping pages on the way and the
    // first read's own wave.
    let windows = demands
        .iter()
        .filter(|(_, bytes)| *bytes > WINDOW / 2)
        .count();
    assert_eq!(windows, LARGE.div_ceil(WINDOW), "{demands:?}");
    assert!(largest <= WINDOW + 2 * READ as usize + MIB, "{demands:?}");
    assert!(
        demands.len() <= 3 * LARGE.div_ceil(WINDOW) + 4,
        "{demands:?}"
    );
    // Every chunk is demanded once: what was fetched ahead was not evicted
    // before it was read.
    let work = cache.diagnostics().unwrap();
    assert_eq!(work.evictions, 0);
    let served: usize = demands.iter().map(|(_, bytes)| *bytes).sum();
    assert!(served < LARGE + LARGE / 16, "served {served} of {LARGE}");
    println!(
        "READ_AHEAD sequential demands={} upstream_batches={} served={served}",
        demands.len(),
        work.upstream_batches
    );
}

#[test]
fn random_and_small_reads_fetch_nothing_ahead() {
    let f = fixture_with(noise(LARGE));
    let (base, recording, _) = open(&f, 64 * MIB);
    // Descending windows: none continues the one before it.
    for n in (0..16_u64).rev() {
        let offset = n * 2 * MIB as u64 + 4096;
        let piece = read(&base, 8, offset, READ);
        assert_eq!(piece, f.bytes[offset as usize..][..READ as usize]);
    }
    let served: usize = recording.demands.lock().unwrap().iter().map(|d| d.1).sum();
    // Each window costs its own chunks and pages, never a window ahead.
    assert!(
        served < 16 * (READ as usize + 160 * 1024),
        "served {served}"
    );
    // A small file is one whole-file object: nothing to fetch ahead.
    recording.demands.lock().unwrap().clear();
    assert_eq!(read(&base, 2, 0, READ), b"original\0\xff");
    assert_eq!(read(&base, 2, 10, READ), b"");
    let demands = recording.demands.lock().unwrap().clone();
    assert!(
        demands.iter().all(|(_, bytes)| *bytes < 4096),
        "{demands:?}"
    );
}

#[test]
fn a_cache_under_two_windows_reads_without_fetching_ahead() {
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open(&f, 2 * WINDOW - 1);
    sequential(&base, &f.bytes);
    let demands = recording.demands.lock().unwrap().clone();
    // Read waves of at most 32 chunks, never a window.
    assert!(demands.iter().all(|(ids, _)| *ids <= 32), "{demands:?}");
    assert!(cache.diagnostics().unwrap().charged_cache_bytes < 2 * WINDOW);
}

#[test]
fn a_client_per_request_still_reads_ahead() {
    // The daemon gives each kernel request its own operation client over the
    // Store's one cache; the stream lives with the cache.
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open(&f, 64 * MIB);
    let mut offset = 0;
    while offset < LARGE {
        let client = Arc::new(CanonicalClient::with_cache(
            Arc::new(recording.clone()),
            Some(Arc::new(f.store.clone())),
            cache.clone(),
        ));
        let piece = read(&base.with_client(client), 8, offset as u64, READ);
        assert_eq!(piece, f.bytes[offset..offset + piece.len()], "at {offset}");
        offset += piece.len();
    }
    let demands = recording.demands.lock().unwrap().clone();
    let windows = demands
        .iter()
        .filter(|(_, bytes)| *bytes > WINDOW / 2)
        .count();
    assert_eq!(windows, LARGE.div_ceil(WINDOW), "{demands:?}");
    assert!(
        demands.len() <= 3 * LARGE.div_ceil(WINDOW) + 4,
        "{demands:?}"
    );
}

#[test]
fn a_fragmented_sequential_read_resumes_where_read_ahead_stopped() {
    // 2 KiB chunks: one demand takes 1,023 of a window's 4,096, so each
    // read-ahead stops after about 2 MiB, and the read that passes that
    // point reads ahead again instead of reading in 32-chunk waves: about two
    // demands (pages, chunks) per 2 MiB, plus the first read's own.
    const SIZE: usize = 16 * MIB;
    let f = fixture_built(noise(SIZE), fragmented);
    let (base, recording, cache) = open(&f, 64 * MIB);
    reads(&base, &f.bytes, once(0..SIZE));
    let demands = recording.demands.lock().unwrap().clone();
    let work = cache.diagnostics().unwrap();
    let served: usize = demands.iter().map(|(_, bytes)| *bytes).sum();
    println!(
        "READ_AHEAD fragmented demands={} served={served} evictions={}",
        demands.len(),
        work.evictions
    );
    assert!(demands.len() <= 2 * SIZE / (2 * MIB) + 8, "{demands:?}");
    assert!(demands.iter().all(|(ids, _)| *ids <= 1023), "{demands:?}");
    assert_eq!(work.evictions, 0);
    assert!(served < SIZE + SIZE / 16, "served {served} of {SIZE}");
}

#[test]
fn a_failed_read_ahead_fails_its_read_and_is_not_replayed() {
    let f = fixture_built(noise(16 * MIB), fragmented);
    let (base, recording, _) = open(&f, 64 * MIB);
    assert_eq!(read(&base, 8, 0, READ), f.bytes[..READ as usize]);
    // The second read continues the stream and reads ahead: that demand fails,
    // and so does the read.
    *recording.most_ids.lock().unwrap() = 32;
    let mut out = Vec::new();
    let plan = base.plan_read(8, READ.into(), READ).unwrap();
    assert!(plan.emit(&mut out).is_err());
    // The stream keeps the window it meant to fetch: the reads after it read
    // on demand and never repeat the read-ahead, which would now succeed.
    *recording.most_ids.lock().unwrap() = usize::MAX;
    recording.demands.lock().unwrap().clear();
    reads(&base, &f.bytes, once(2 * READ as usize..4 * MIB));
    let demands = recording.demands.lock().unwrap().clone();
    assert!(!demands.is_empty());
    assert!(demands.iter().all(|(ids, _)| *ids <= 32), "{demands:?}");
}

#[test]
fn a_stream_moved_while_its_read_ahead_waits_still_reads_ahead_again() {
    // Under FUSE the next read of a file runs, on another thread, while a
    // read-ahead waits on the Store: it continues the stream, so the stream
    // no longer starts where the read-ahead's read ended (it then waits for
    // that read-ahead, which runs as the stream's fetch, #413). The read that
    // passes the stop point still reads ahead again, instead of reading on
    // demand to the planned end.
    let f = fixture_built(noise(16 * MIB), fragmented);
    let (base, recording, _) = open(&f, 64 * MIB);
    let (base, r) = (Arc::new(base), READ as usize);
    assert_eq!(read(&base, 8, 0, READ), f.bytes[..r]);
    let next = base.clone();
    let (sent, received) = std::sync::mpsc::channel();
    *recording.during.lock().unwrap() = Some(Box::new(move || {
        let read = std::thread::spawn(move || read(&next, 8, 2 * r as u64, READ));
        // Long enough for the read to continue the stream and wait.
        std::thread::sleep(Duration::from_millis(100));
        sent.send(read).unwrap();
    }));
    assert_eq!(read(&base, 8, READ.into(), READ), f.bytes[r..2 * r]);
    let next = received
        .recv_timeout(Duration::from_secs(30))
        .expect("no read-ahead ran")
        .join()
        .unwrap();
    assert_eq!(next, f.bytes[2 * r..3 * r]);
    recording.demands.lock().unwrap().clear();
    reads(&base, &f.bytes, once(3 * r..4 * MIB));
    let demands = recording.demands.lock().unwrap().clone();
    assert!(demands.iter().any(|(ids, _)| *ids > 32), "{demands:?}");
}

#[test]
fn a_read_ahead_counts_only_the_chunks_the_cache_lacks() {
    let f = fixture_built(noise(16 * MIB), fragmented);
    let (base, recording, _) = open(&f, 64 * MIB);
    // Descending reads of 1..3 MiB: none continues the one before, so they
    // read on demand and leave those 1,024 chunks cached.
    let window = READ as usize;
    reads(
        &base,
        &f.bytes,
        (8..24).rev().map(|n| n * window..(n + 1) * window),
    );
    // Four reads far past the window replace their streams, so none meets
    // the sequential read below.
    let far = (116..120).rev().map(|n| n * window..(n + 1) * window);
    reads(&base, &f.bytes, far);
    // The second read reads ahead past the cached range: 448 chunks before
    // it and 575 after it, so it stops above 4 MiB, not at about 2 MiB.
    reads(&base, &f.bytes, once(0..2 * window));
    recording.demands.lock().unwrap().clear();
    reads(&base, &f.bytes, once(2 * window..4 * MIB));
    let demands = recording.demands.lock().unwrap().clone();
    assert!(demands.is_empty(), "{demands:?}");
}

#[test]
fn a_read_ahead_behind_the_reads_fetches_each_chunk_once() {
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    sequential(&base, &f.bytes);
    let work = cache.diagnostics().unwrap();
    recording.fresh.await_idle();
    let fresh = recording.fresh.demands();
    // The first fetch is made in the read that continues the stream, the
    // later ones behind the reads, one fetch at a time, all with the fresh
    // source: the reads themselves demand only their own waves and the
    // pages their walks reach.
    assert!(work.background_read_aheads >= 2, "{work:?}");
    assert_eq!((work.inline_read_aheads, work.read_ahead_failures), (1, 0));
    let behind = recording.fresh.behind();
    assert!(behind.iter().any(|d| d.ids > 32), "{behind:?}");
    let inline = recording.fresh.inline();
    assert_eq!(
        inline.iter().filter(|d| d.ids > 32).count(),
        1,
        "{inline:?}"
    );
    assert_eq!(recording.fresh.most_running.load(Ordering::SeqCst), 1);
    let demands = recording.demands.lock().unwrap().clone();
    assert!(demands.iter().all(|(ids, _)| *ids <= 32), "{demands:?}");
    // Every chunk is demanded once: a read waits for the fetch running over
    // its range instead of demanding the same chunks, and nothing fetched
    // was evicted before it was read.
    let again = recording.named.lock().unwrap().1.clone();
    assert!(again.is_empty(), "{again:?}");
    assert_eq!(work.evictions, 0);
    let served: usize = demands.iter().map(|(_, bytes)| *bytes).sum::<usize>()
        + fresh.iter().map(|d| d.bytes).sum::<usize>();
    assert!(served < LARGE + LARGE / 16, "served {served} of {LARGE}");
}

#[test]
fn a_dropped_stream_cancels_its_fetch_behind_the_reads() {
    // A cache of two windows follows one stream. The second read fetches
    // the stream's first 2 MiB itself (1,023 chunks of 2 KiB), and then
    // starts the stream's fetch behind it, whose first demand (the mapping
    // pages ahead) waits at the gate; a read far away starts another stream
    // and drops the first.
    // Its fetch then demands nothing more, and a read of its range (past
    // the first fetch, at 4 MiB) waits for it to end.
    let f = fixture_built(noise(16 * MIB), fragmented);
    let (base, recording, cache) = open_behind(&f, 2 * WINDOW);
    let r = READ as usize;
    recording.fresh.set_closed(true);
    assert_eq!(read(&base, 8, 0, READ), f.bytes[..r]);
    assert_eq!(read(&base, 8, READ.into(), READ), f.bytes[r..2 * r]);
    recording.fresh.await_waiting(1);
    let far = 12 * MIB;
    assert_eq!(read(&base, 8, far as u64, READ), f.bytes[far..far + r]);
    recording.fresh.set_closed(false);
    let within = 4 * MIB;
    assert_eq!(
        read(&base, 8, within as u64, READ),
        f.bytes[within..within + r]
    );
    let behind = recording.fresh.behind();
    assert_eq!(behind.len(), 1, "{behind:?}");
    assert!(behind[0].ids <= 32, "{behind:?}");
    let work = cache.diagnostics().unwrap();
    assert_eq!(
        (work.background_read_aheads, work.read_ahead_failures),
        (1, 0)
    );
}

#[test]
fn a_failed_fetch_behind_the_reads_is_no_reads_and_is_not_repeated() {
    // Every demand of the fresh source fails: the stream's first fetch, in
    // the second read, and those behind the reads. Each read is served on
    // its own demand; each fetch made one attempt, counted, and none was
    // made again.
    let f = fixture_built(noise(16 * MIB), fragmented);
    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    recording.fresh.fail.store(true, Ordering::SeqCst);
    reads(&base, &f.bytes, once(0..6 * MIB));
    recording.fresh.await_idle();
    let deadline = Instant::now() + Duration::from_secs(30);
    let work = loop {
        let work = cache.diagnostics().unwrap();
        let tried = work.background_read_aheads + work.inline_read_aheads;
        if work.read_ahead_failures == tried {
            break work;
        }
        assert!(Instant::now() < deadline, "{work:?}");
        std::thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(work.inline_read_aheads, 1, "{work:?}");
    // One fetch per step read at most, each one demand.
    assert!((1..=3).contains(&work.background_read_aheads), "{work:?}");
    let fresh = recording.fresh.demands();
    assert_eq!(fresh.len() as u64, work.read_ahead_failures, "{fresh:?}");
    let demands = recording.demands.lock().unwrap().clone();
    assert!(demands.iter().all(|(ids, _)| *ids <= 32), "{demands:?}");
}

#[test]
fn a_failed_first_fetch_is_no_reads_and_is_counted() {
    // #413: the stream's first fetch, in the read that continues it, fails.
    // That read is still served, on its own demand, and the failure is
    // counted as an inline read-ahead's; the reads within the range it was
    // to fetch are served on their own demand too.
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    let r = READ as usize;
    assert_eq!(read(&base, 8, 0, READ), f.bytes[..r]);
    recording.fresh.fail.store(true, Ordering::SeqCst);
    assert_eq!(read(&base, 8, READ.into(), READ), f.bytes[r..2 * r]);
    let inline = recording.fresh.inline();
    assert_eq!(inline.len(), 1, "{inline:?}");
    let work = cache.diagnostics().unwrap();
    assert_eq!(work.inline_read_aheads, 1, "{work:?}");
    assert!(work.read_ahead_failures >= 1, "{work:?}");
    recording.fresh.fail.store(false, Ordering::SeqCst);
    recording.fresh.await_idle();
    let mut offset = 2 * r;
    while offset < RAMP {
        assert_eq!(
            read(&base, 8, offset as u64, READ),
            f.bytes[offset..offset + r]
        );
        offset += r;
    }
    recording.fresh.await_idle();
    let work = cache.diagnostics().unwrap();
    assert_eq!(
        work.read_ahead_failures,
        recording
            .fresh
            .demands()
            .iter()
            .filter(|d| d.bytes == 0)
            .count() as u64,
        "{work:?}"
    );
}

#[test]
fn a_read_arriving_during_the_first_fetch_waits_for_it() {
    // #413: a read of the range a stream's first fetch is fetching, made
    // while that fetch's demand is in flight (as the kernel sends the next
    // request), waits for it instead of demanding the same chunks.
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    let base = Arc::new(base);
    let r = READ as usize;
    assert_eq!(read(&base, 8, 0, READ), f.bytes[..r]);
    let (sent, received) = std::sync::mpsc::channel();
    let during_base = base.clone();
    *recording.during.lock().unwrap() = Some(Box::new(move || {
        let next = std::thread::spawn(move || read(&during_base, 8, 2 * READ as u64, READ));
        // Long enough for the read to reach its wait, or (without one) to
        // demand its own chunks.
        std::thread::sleep(Duration::from_millis(200));
        sent.send(next).unwrap();
    }));
    assert_eq!(read(&base, 8, READ.into(), READ), f.bytes[r..2 * r]);
    let next = received
        .recv_timeout(Duration::from_secs(30))
        .expect("the first fetch's demand ran the concurrent read")
        .join()
        .unwrap();
    assert_eq!(next, f.bytes[2 * r..3 * r]);
    recording.fresh.await_idle();
    let again = recording.named.lock().unwrap().1.clone();
    assert!(again.is_empty(), "a chunk was demanded twice: {again:?}");
    let work = cache.diagnostics().unwrap();
    assert_eq!((work.inline_read_aheads, work.read_ahead_failures), (1, 0));
}

#[test]
fn a_stream_on_a_mount_fetches_in_steps_and_its_first_window_inline() {
    // #413: with a fresh source the first 2 MiB are fetched in the read that
    // continues the stream, with that read's own range, in one demand; the
    // rest is fetched behind the reads, a step from where the fetches
    // stopped, once less than a step is left. So the stream has less than
    // one and a half windows fetched past any read, and each fetch behind
    // the reads is one demand: the fetch before it brought its leaves.
    let f = fixture_with(noise(LARGE));
    let (inline_base, inline_recording, _) = open(&f, 64 * MIB);
    sequential(&inline_base, &f.bytes);
    let inline_demands = inline_recording.demands.lock().unwrap().len();

    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    let fetched = |recording: &Recording| -> usize {
        let demands = recording.demands.lock().unwrap();
        let fresh = recording.fresh.demands.lock().unwrap();
        demands.iter().map(|(_, bytes)| *bytes).sum::<usize>()
            + fresh.iter().map(|d| d.bytes).sum::<usize>()
    };
    let mut offset = 0;
    while offset < f.bytes.len() {
        let piece = read(&base, 8, offset as u64, READ);
        assert_eq!(piece, f.bytes[offset..offset + piece.len()], "at {offset}");
        offset += piece.len();
        // Fetched past this read, chunk and page rounding aside: under one
        // and a half windows, within the stream's two (16 MiB).
        let past = fetched(&recording).saturating_sub(offset);
        assert!(past < WINDOW + WINDOW / 2 + MIB, "{past} past {offset}");
    }
    recording.fresh.await_idle();
    let demands = recording.demands.lock().unwrap().clone();
    let (inline, behind) = (recording.fresh.inline(), recording.fresh.behind());
    // The first fetch: one demand of the read's own range and 2 MiB, after
    // the demand of the mapping pages it walks; the reads' own demands are
    // waves.
    let first: Vec<_> = inline.iter().filter(|d| d.ids > 32).collect();
    assert_eq!(first.len(), 1, "{inline:?}");
    assert!(
        (RAMP..=RAMP + READ as usize + MIB).contains(&first[0].bytes),
        "{inline:?}"
    );
    assert!(demands.iter().all(|(ids, _)| *ids <= 32), "{demands:?}");
    // Behind the reads: whole steps, the last one cut at the file's end.
    let steps: Vec<usize> = behind.iter().map(|d| d.bytes).collect();
    let (last, whole) = steps.split_last().expect("fetches behind the reads");
    assert!(*last <= STEP + MIB, "{steps:?}");
    assert!(
        whole
            .iter()
            .all(|bytes| (STEP - MIB..=STEP + MIB).contains(bytes)),
        "{steps:?}"
    );
    let after_first = LARGE - 2 * READ as usize - RAMP;
    assert_eq!(steps.len(), after_first.div_ceil(STEP), "{steps:?}");
    assert!(behind.iter().all(|d| d.ids > 32), "{behind:?}");
    // One demand per fetch behind the reads (each step's leaves came with
    // the fetch before it), so no more in all than inline but for the
    // fetches more than inline makes; every chunk and page once.
    let total = demands.len() + inline.len() + behind.len();
    let more = (1 + steps.len()).saturating_sub(LARGE.div_ceil(WINDOW));
    assert!(
        total <= inline_demands + more,
        "{total} against inline {inline_demands} + {more}"
    );
    assert!(recording.named.lock().unwrap().1.is_empty());
    let work = cache.diagnostics().unwrap();
    assert_eq!((work.read_ahead_failures, work.evictions), (0, 0));
    println!("READ_AHEAD behind demands={total} inline_demands={inline_demands} steps={steps:?}");
}

/// layerfs-project#413 measurement, run by hand: the latency of a pair of
/// adjacent reads at the start of a file (a header sniffed, a split read) on
/// a mount, where the second read makes the stream's first fetch.
/// `cargo test -p layerfs-vfs --test file read_ahead::first_pair_probe --
/// --ignored --nocapture`; `PAIR_DELAY_MS` waits that long before every
/// demand (default 2), as a Store round trip. Prints one `PAIR` JSON line.
#[test]
#[ignore = "measurement, run by hand"]
fn first_pair_probe() {
    let delay = std::env::var("PAIR_DELAY_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .unwrap_or(2);
    let f = fixture_with(noise(LARGE));
    let (mut second, mut inline_bytes) = (Vec::new(), 0);
    for _ in 0..20 {
        let (base, recording, _) = open_behind_delayed(&f, 64 * MIB, Duration::from_millis(delay));
        read(&base, 8, 0, READ);
        let started = Instant::now();
        read(&base, 8, READ.into(), READ);
        second.push(started.elapsed().as_micros());
        recording.fresh.await_idle();
        inline_bytes = recording
            .fresh
            .inline()
            .iter()
            .map(|d| d.bytes)
            .sum::<usize>();
    }
    second.sort_unstable();
    println!(
        "PAIR {{\"delay_ms\":{delay},\"second_read_us_min\":{},\"median\":{},\"max\":{},\"inline_bytes\":{inline_bytes}}}",
        second[0],
        second[second.len() / 2],
        second[second.len() - 1]
    );
}

/// layerfs-project#272 P4a measurement, run by hand, one cold sample per case:
/// `cargo test -p layerfs-vfs --test file read_ahead::p4a_probe -- --ignored
/// --nocapture`. `P4A_DELAY_MS` waits that long before every demand (default
/// 0), as a Store round trip. Each case prints one `P4A` JSON line.
#[test]
#[ignore = "measurement, run by hand"]
fn p4a_probe() {
    let delay = std::env::var("P4A_DELAY_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map_or(Duration::ZERO, Duration::from_millis);
    let normal = fixture_with(noise(LARGE));
    let random = (0..16)
        .rev()
        .map(|n| n * 2 * MIB + 4096..n * 2 * MIB + 4096 + READ as usize);
    probe("normal-32", &normal, delay, once(0..LARGE));
    probe("random-32", &normal, delay, random);
    let f = fixture_built(noise(16 * MIB), fragmented);
    probe("fragmented-16", &f, delay, once(0..16 * MIB));
    let f = fixture_built(noise(64 * MIB), fragmented);
    probe("fragmented-64", &f, delay, once(0..64 * MIB));
    let streams = (0..4).map(|n| n * 16 * MIB..(n + 1) * 16 * MIB);
    probe("fragmented-64-streams-4", &f, delay, streams);
}

fn probe(
    case: &str,
    f: &Fixture,
    delay: Duration,
    cursors: impl IntoIterator<Item = Range<usize>>,
) {
    let (base, recording, cache) = open_delayed(f, 64 * MIB, delay);
    let started = Instant::now();
    let times = reads(&base, &f.bytes, cursors);
    let total = started.elapsed();
    let demands = recording.demands.lock().unwrap().clone();
    let work = cache.diagnostics().unwrap();
    let slowest = times.iter().max().copied().unwrap_or_default();
    // Ids demanded again: in a read-ahead (more than one 32-object wave) or
    // in a read's own wave, which is a fetched object evicted before use.
    let again = recording.named.lock().unwrap().1.clone();
    let (ahead, waves): (Vec<_>, Vec<_>) = again.iter().partition(|(ids, _)| *ids > 32);
    let count = |list: &[&(usize, usize)]| list.iter().map(|(_, n)| n).sum::<usize>();
    println!(
        "P4A {{\"case\":\"{case}\",\"delay_ms\":{},\"reads\":{},\"demands\":{},\"ids\":{},\"served\":{},\"largest_ids\":{},\"repeated_in_read_ahead\":{},\"repeated_in_waves\":{},\"evictions\":{},\"slowest_ms\":{:.3},\"total_ms\":{:.1}}}",
        delay.as_millis(),
        times.len(),
        demands.len(),
        demands.iter().map(|(ids, _)| ids).sum::<usize>(),
        demands.iter().map(|(_, bytes)| bytes).sum::<usize>(),
        demands.iter().map(|(ids, _)| *ids).max().unwrap_or(0),
        count(&ahead),
        count(&waves),
        work.evictions,
        slowest.as_secs_f64() * 1e3,
        total.as_secs_f64() * 1e3,
    );
}
