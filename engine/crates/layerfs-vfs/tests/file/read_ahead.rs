//! layerfs-project #97: a sequential base read of committed chunked content
//! fetches the next 8 MiB window's chunks in one upstream demand, within a
//! cache of at least two windows; random reads, small files and a small
//! cache fetch nothing ahead. A stream that began inside its file has only
//! what it earned by reading fetched ahead, and many streams at once are all
//! followed and share the cache's room (#412). A read-ahead that
//! stops short of its window
//! (2 KiB chunks: one demand takes 1,023 of a window's 4,096) resumes at the
//! read that passes where it stopped (layerfs-project#272 P4a). With a fresh
//! source a stream's first 2 MiB are fetched in the read that continues it
//! and the rest behind the reads, on one thread it keeps, a short step at a time
//! for a lone short file (2 MiB for this 32 MiB file), three quarters of a window
//! otherwise:
//! each chunk is still fetched once (a read arriving while the first fetch
//! runs waits for it), a stream keeps to one thread, which its cache keeps
//! until it is dropped and which holds nothing meanwhile, a stream has less than one
//! and a half windows fetched past its read and one demand per fetch (the
//! fetch before it brought its mapping leaves), a dropped stream or a closing
//! reader cancels its fetch, no reader waits for or ends another's, and a
//! fetch that fails behind the reads fails no read by itself (a Store reader
//! that keeps the failure is another matter, tested with the Store), while
//! one that fails in a read is that read's (#413). Public API over a
//! content-built base, with an upstream that records each demand.
use crate::common;
use common::{fixture_built, fixture_with, Fixture, Store};
use layerfs_content::file::mapping::{emit_file_state, ExtentBuilder};
use layerfs_content::{
    AuthenticatedObjects, ConstructionPolicy, ContentError, ContentResult, ObjectId,
};
use layerfs_vfs::{BaseView, CanonicalCache, CanonicalClient};
use std::collections::{BTreeSet, HashSet};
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
/// before the next starts (#413): three quarters of a window; a lone
/// short-read file uses a quarter window.
const STEP: usize = 6 * MIB;
/// The step of a lone short-read file (this 32 MiB fixture).
const SHORT_STEP: usize = 2 * MIB;
/// What a stream's first fetch reaches past the read that continues it,
/// with a fresh source (#413).
const RAMP: usize = 2 * MIB;
/// Streams followed for each fetch that may run at once (#412).
const FOLLOWED: usize = 8;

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
    /// Whether this is the fresh source (#413), which only the fetches behind
    /// the reads ask: its demands are recorded in `fresh`, apart from
    /// `demands`, and fail when asked to.
    is_fresh: bool,
    fresh: Arc<Fresh>,
    /// Set: the fresh source's reader is closing.
    closing: Arc<AtomicBool>,
    /// Dropped with one fetch's fresh source.
    _held: Option<Arc<Held>>,
}
/// Keeps the thread of a fetch behind the reads for `Fresh::hold` when that
/// fetch drops its source, as the last use of a closing reader may.
struct Held(Arc<Fresh>);
impl Drop for Held {
    fn drop(&mut self) {
        if std::thread::current().name() == Some(BEHIND) {
            std::thread::sleep(*self.0.hold.lock().unwrap());
        }
    }
}
/// What the fetches behind the reads demand, off the reads' threads.
#[derive(Default)]
struct Fresh {
    /// Ids and canonical bytes of each demand, none for a failed one.
    demands: Mutex<Vec<(usize, usize)>>,
    /// Every demand of the fresh source fails.
    fail: AtomicBool,
    /// Every demand of the fresh source panics.
    panic: AtomicBool,
    /// Closed: each demand waits until it opens (bounded).
    closed: Mutex<bool>,
    changed: Condvar,
    waiting: AtomicUsize,
    running: AtomicUsize,
    most_running: AtomicUsize,
    hold: Mutex<Duration>,
    /// The threads that demanded, and how many of them ended.
    threads: Mutex<HashSet<std::thread::ThreadId>>,
    ended: Arc<AtomicUsize>,
}
/// Counts the end of the thread that keeps it: one per reader it fetched for.
struct Ending(Arc<AtomicUsize>);
impl Drop for Ending {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
thread_local! {
    static ENDING: std::cell::RefCell<Vec<Ending>> = const { std::cell::RefCell::new(Vec::new()) };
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
    fn demands(&self) -> Vec<(usize, usize)> {
        self.demands.lock().unwrap().clone()
    }
}
const BEHIND: &str = "layerfs-read-ahead";
type Named = (BTreeSet<ObjectId>, Vec<(usize, usize)>);
type During = Box<dyn FnOnce() + Send>;
impl AuthenticatedObjects for Recording {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
        if self.is_fresh {
            let fresh = &self.fresh;
            assert_eq!(std::thread::current().name(), Some(BEHIND));
            let thread = std::thread::current().id();
            if fresh.threads.lock().unwrap().insert(thread) {
                ENDING.with_borrow_mut(|own| own.push(Ending(fresh.ended.clone())));
            }
            fresh.pass();
            if fresh.panic.load(Ordering::SeqCst) {
                panic!("test fresh-source demand");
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
            fresh.demands.lock().unwrap().push((ids.len(), bytes));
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
    noise_bytes(length).collect()
}

fn noise_bytes(length: usize) -> impl Iterator<Item = u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    (0..length).map(move |_| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 24) as u8
    })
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
        closing: Arc::default(),
        _held: None,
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
/// The fresh source records its demands apart (`fresh`).
fn open_behind(f: &Fixture, cache: usize) -> (BaseView, Recording, Arc<CanonicalCache>) {
    let recording = Recording {
        store: f.store.clone(),
        demands: Arc::default(),
        delay: Duration::ZERO,
        most_ids: Arc::new(Mutex::new(usize::MAX)),
        named: Arc::default(),
        during: Arc::default(),
        is_fresh: false,
        fresh: Arc::default(),
        closing: Arc::default(),
        _held: None,
    };
    let cache = Arc::new(CanonicalCache::new(cache));
    let base = view_behind(f, &recording, &cache);
    recording.demands.lock().unwrap().clear();
    (base, recording, cache)
}
/// One operation of the reader `recording` stands for, over `cache`.
fn view_behind(f: &Fixture, recording: &Recording, cache: &Arc<CanonicalCache>) -> BaseView {
    let fresh = Recording {
        is_fresh: true,
        ..recording.clone()
    };
    let client = CanonicalClient::with_cache(
        Arc::new(recording.clone()),
        Some(Arc::new(f.store.clone())),
        cache.clone(),
    )
    .with_fresh_source(
        Arc::new(move || -> Arc<dyn AuthenticatedObjects + Send + Sync> {
            Arc::new(Recording {
                _held: Some(Arc::new(Held(fresh.fresh.clone()))),
                ..fresh.clone()
            })
        }),
        recording.closing.clone(),
    );
    BaseView::open(Arc::new(client), f.root, f.scope).unwrap()
}

/// The read-aheads among `demands`: a read's own wave names at most 32 ids.
fn ahead(demands: &[(usize, usize)]) -> Vec<(usize, usize)> {
    demands
        .iter()
        .copied()
        .filter(|(ids, _)| *ids > 32)
        .collect()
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

/// #412: a file a little larger than the cache, read in order again. A window
/// finds part of its chunks there; what it fetches for the rest pushed those
/// out, being the oldest, and each of the next reads then asked for its own.
#[test]
fn a_file_larger_than_the_cache_is_read_again_in_windows() {
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open(&f, LARGE - MIB);
    sequential(&base, &f.bytes);
    for _ in 0..2 {
        assert!(cache.diagnostics().unwrap().evictions > 0);
        recording.demands.lock().unwrap().clear();
        sequential(&base, &f.bytes);
        let demands = recording.demands.lock().unwrap().clone();
        assert!(
            demands.len() <= 3 * LARGE.div_ceil(WINDOW) + 4,
            "{demands:?}"
        );
        let served: usize = demands.iter().map(|(_, bytes)| *bytes).sum();
        assert!(served < LARGE * 3 / 4, "served {served} of {LARGE}");
    }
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
    // Under FUSE the next read of a file runs while a read-ahead waits on the
    // Store: it continues the stream, so the stream no longer starts where
    // the read-ahead's read ended. The read that passes the stop point still
    // reads ahead again, instead of reading on demand to the planned end.
    let f = fixture_built(noise(16 * MIB), fragmented);
    let (base, recording, _) = open(&f, 64 * MIB);
    let (base, r) = (Arc::new(base), READ as usize);
    assert_eq!(read(&base, 8, 0, READ), f.bytes[..r]);
    let (next, bytes) = (base.clone(), f.bytes[2 * r..3 * r].to_vec());
    *recording.during.lock().unwrap() = Some(Box::new(move || {
        assert_eq!(read(&next, 8, 2 * r as u64, READ), bytes)
    }));
    assert_eq!(read(&base, 8, READ.into(), READ), f.bytes[r..2 * r]);
    assert!(
        recording.during.lock().unwrap().is_none(),
        "no read-ahead ran"
    );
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
    // As many far reads as the stream table follows (FOLLOWED for each of
    // the cache's fetch places) replace their streams, so none meets the
    // sequential read below.
    let most = (64 * MIB) / (2 * WINDOW);
    let windows = f.bytes.len() / window;
    let far = (windows - FOLLOWED * most..windows)
        .rev()
        .map(|n| n * window..(n + 1) * window);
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
    // The first fetch is made in the read that continues the stream, with its
    // own source; the later ones behind the reads, one at a time, with the
    // fresh one. The reads otherwise demand only their own waves and the
    // pages their walks reach.
    assert!(work.background_read_aheads >= 2, "{work:?}");
    assert_eq!(work.read_ahead_failures, 0);
    assert!(fresh.iter().any(|(ids, _)| *ids > 32), "{fresh:?}");
    assert_eq!(recording.fresh.most_running.load(Ordering::SeqCst), 1);
    // They share the stream's thread.
    assert_eq!(recording.fresh.threads.lock().unwrap().len(), 1);
    let demands = recording.demands.lock().unwrap().clone();
    assert_eq!(ahead(&demands).len(), 1, "{demands:?}");
    // Every chunk is demanded once: a read waits for the fetch running over
    // its range instead of demanding the same chunks, and nothing fetched
    // was evicted before it was read.
    let again = recording.named.lock().unwrap().1.clone();
    assert!(again.is_empty(), "{again:?}");
    assert_eq!(work.evictions, 0);
    let served: usize = demands.iter().map(|(_, bytes)| *bytes).sum::<usize>()
        + fresh.iter().map(|(_, bytes)| *bytes).sum::<usize>();
    assert!(served < LARGE + LARGE / 16, "served {served} of {LARGE}");
}

#[test]
fn a_streams_next_fetch_finds_the_thread_of_the_one_before() {
    // #413: each fetch behind the reads keeps its thread for a while as it
    // drops its source. A read planned the next fetch meanwhile and started
    // another thread, whose memory lay in an allocator arena of its own.
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    *recording.fresh.hold.lock().unwrap() = Duration::from_millis(100);
    sequential(&base, &f.bytes);
    recording.fresh.await_idle();
    let work = cache.diagnostics().unwrap();
    assert!(work.background_read_aheads >= 4, "{work:?}");
    assert_eq!(recording.fresh.threads.lock().unwrap().len(), 1);
}

/// Waits (bounded) until no fetch holds `cache` any more, only `holders` do:
/// each has ended and its thread is listed.
fn await_ended(cache: &Arc<CanonicalCache>, holders: usize) {
    let deadline = Instant::now() + WAIT;
    while Arc::strong_count(cache) > holders {
        assert!(Instant::now() < deadline, "a fetch keeps the cache");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_fetch_after_a_pause_runs_on_the_same_thread() {
    // #413: what a fetch brings into the cache lies in its thread's allocator
    // arena, which keeps what is freed there. A thread that ended between two
    // reads left one more arena behind, as large as the cache, with each.
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    let r = READ as usize;
    let holders = Arc::strong_count(&cache);
    for (fetches, range) in [
        (1, 0..2 * r),
        (2, 2 * r..2 * MIB + 2 * r),
        (3, 2 * MIB + 2 * r..4 * MIB + 2 * r),
    ] {
        if fetches > 1 {
            std::thread::sleep(Duration::from_millis(1500));
        }
        reads(&base, &f.bytes, once(range));
        await_ended(&cache, holders);
        assert_eq!(recording.fresh.demands().len(), fetches);
    }
    assert_eq!(recording.fresh.threads.lock().unwrap().len(), 1);
}

#[test]
fn a_stream_alone_fetches_on_the_thread_that_started_first() {
    // #413: four readers fetch at the same time, on four threads. One that
    // then reads alone always takes the first of them, also when another one
    // ended its fetch last, so only one arena grows to the cache's size.
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    let r = READ as usize;
    let others: Vec<_> = (0..3)
        .map(|_| {
            let other = another(&recording);
            (view_behind(&f, &other, &cache), other)
        })
        .collect();
    let holders = Arc::strong_count(&cache);
    let all = || once((&base, &recording)).chain(others.iter().map(|(base, own)| (base, own)));
    for (base, own) in all() {
        own.fresh.set_closed(true);
        reads(base, &f.bytes, once(0..2 * r));
        own.fresh.await_waiting(1);
    }
    let each = (Arc::strong_count(&cache) - holders) / 4;
    for (at, (_, own)) in all().enumerate() {
        own.fresh.set_closed(false);
        await_ended(&cache, holders + each * (3 - at));
    }
    let threads = |own: &Recording| own.fresh.threads.lock().unwrap().clone();
    let four: HashSet<_> = all().flat_map(|(_, own)| threads(own)).collect();
    assert_eq!(four.len(), 4);
    reads(&base, &f.bytes, once(2 * r..LARGE));
    await_ended(&cache, holders);
    assert!(recording.fresh.demands().len() > 2);
    assert_eq!(threads(&recording).len(), 1);
}

#[test]
fn the_fetch_threads_end_with_their_cache() {
    // #413: a thread that waits for its next fetch holds no cache, client or
    // Store reader, so it does not keep them alive. It ends when the cache
    // goes; one with a fetch still running, once that has ended.
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    let r = READ as usize;
    let other = another(&recording);
    let next = view_behind(&f, &other, &cache);
    let (holders, sources) = (
        Arc::strong_count(&cache),
        Arc::strong_count(&recording.fresh),
    );
    reads(&base, &f.bytes, once(0..2 * r));
    await_ended(&cache, holders);
    assert_eq!(recording.fresh.demands().len(), 1);
    assert_eq!(Arc::strong_count(&recording.fresh), sources);
    other.fresh.set_closed(true);
    // The idle thread takes this one, of content nothing has cached; the
    // first reader's next needs another. This stream begins inside its file,
    // so its second read fetches what it has earned, and its third has the
    // next step fetched behind it (#412).
    reads(&next, &f.bytes, once(16 * MIB..16 * MIB + 3 * r));
    other.fresh.await_waiting(1);
    let holders = Arc::strong_count(&cache);
    reads(&base, &f.bytes, once(2 * r..19 * r));
    await_ended(&cache, holders);
    let ended = || {
        [&recording, &other]
            .map(|own| own.fresh.ended.load(Ordering::SeqCst))
            .iter()
            .sum::<usize>()
    };
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(ended(), 0, "a thread ended before its cache");
    drop((base, next, cache));
    other.fresh.set_closed(false);
    let deadline = Instant::now() + WAIT;
    // Two threads, one of which fetched for both readers.
    while ended() < 3 {
        assert!(Instant::now() < deadline, "a thread outlived its cache");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_pause_of_the_fetches_is_reported_once() {
    // #413: the daemon trims its heap after a pause. Each pause is reported
    // once however long it lasts, and none while a stream is being read.
    let f = fixture_with(noise(LARGE));
    let (base, _, cache) = open_behind(&f, 64 * MIB);
    let pauses = Arc::new(AtomicUsize::new(0));
    let count = pauses.clone();
    cache.on_read_pause(move || {
        count.fetch_add(1, Ordering::SeqCst);
    });
    let r = READ as usize;
    let holders = Arc::strong_count(&cache);
    for (pause, range) in [(1, 0..19 * r), (2, 19 * r..67 * r)] {
        reads(&base, &f.bytes, once(range));
        await_ended(&cache, holders);
        assert_eq!(pauses.load(Ordering::SeqCst), pause - 1);
        let deadline = Instant::now() + WAIT;
        while pauses.load(Ordering::SeqCst) < pause {
            assert!(Instant::now() < deadline, "pause {pause} was not reported");
            std::thread::sleep(Duration::from_millis(1));
        }
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(pauses.load(Ordering::SeqCst), pause);
    }
}

#[test]
fn a_fetch_after_one_that_panicked_is_made_on_another_thread() {
    // #413: the thread of a fetch that panics ends, slowly here: it is held
    // as it drops its source. It must not count as idle meanwhile, or the
    // stream's next fetch would be handed to it and never made.
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    let r = READ as usize;
    *recording.fresh.hold.lock().unwrap() = Duration::from_millis(300);
    recording.fresh.panic.store(true, Ordering::SeqCst);
    recording.fresh.set_closed(true);
    reads(&base, &f.bytes, once(0..2 * r));
    recording.fresh.await_waiting(1);
    recording.fresh.set_closed(false);
    // A read within the fetch's range goes on once it has ended.
    let within = 4 * MIB..4 * MIB + r;
    reads_apart(view_behind(&f, &recording, &cache), &f.bytes, within)
        .recv_timeout(WAIT)
        .expect("the fetch never ended");
    recording.fresh.panic.store(false, Ordering::SeqCst);
    reads(&base, &f.bytes, once(2 * r..19 * r));
    let deadline = Instant::now() + WAIT;
    while recording.fresh.demands().is_empty() {
        assert!(Instant::now() < deadline, "the next fetch was not made");
        std::thread::sleep(Duration::from_millis(1));
    }
    recording.fresh.await_idle();
    assert_eq!(recording.fresh.threads.lock().unwrap().len(), 2);
    assert_eq!(cache.diagnostics().unwrap().background_read_aheads, 2);
}

#[test]
fn a_dropped_stream_cancels_its_fetch_behind_the_reads() {
    // A cache of two windows follows eight streams. The second read fetches
    // the stream's first 2 MiB itself (1,023 chunks of 2 KiB), and then
    // starts the stream's fetch behind it, whose first demand (the mapping
    // pages ahead) waits at the gate; eight reads far away start other
    // streams, and the last of them drops the first.
    // Its fetch then demands nothing more, and a read of its range (past
    // the first fetch, at 4 MiB) waits for it to end.
    let f = fixture_built(noise(16 * MIB), fragmented);
    let (base, recording, cache) = open_behind(&f, 2 * WINDOW);
    let r = READ as usize;
    recording.fresh.set_closed(true);
    assert_eq!(read(&base, 8, 0, READ), f.bytes[..r]);
    assert_eq!(read(&base, 8, READ.into(), READ), f.bytes[r..2 * r]);
    recording.fresh.await_waiting(1);
    for far in (0..FOLLOWED).map(|i| 12 * MIB + 2 * i * r) {
        assert_eq!(read(&base, 8, far as u64, READ), f.bytes[far..far + r]);
    }
    recording.fresh.set_closed(false);
    let within = 4 * MIB;
    assert_eq!(
        read(&base, 8, within as u64, READ),
        f.bytes[within..within + r]
    );
    let behind = recording.fresh.demands();
    assert_eq!(behind.len(), 1, "{behind:?}");
    assert!(behind[0].0 <= 32, "{behind:?}");
    let work = cache.diagnostics().unwrap();
    assert_eq!(
        (work.background_read_aheads, work.read_ahead_failures),
        (1, 0)
    );
}

/// Another Workspace's reader of the same content.
fn another(recording: &Recording) -> Recording {
    Recording {
        closing: Arc::default(),
        _held: None,
        fresh: Arc::default(),
        during: Arc::default(),
        demands: Arc::default(),
        named: Arc::default(),
        ..recording.clone()
    }
}
/// Far above what a read takes here, below the gate's own bound.
const WAIT: Duration = Duration::from_secs(10);
/// Reads `range` of serial 8 on a thread of its own; answers when it has.
fn reads_apart(base: BaseView, bytes: &[u8], range: Range<usize>) -> std::sync::mpsc::Receiver<()> {
    let (sent, received) = std::sync::mpsc::channel();
    let bytes = bytes.to_vec();
    std::thread::spawn(move || {
        reads(&base, &bytes, once(range));
        let _ = sent.send(());
    });
    received
}

#[test]
fn a_closing_reader_cancels_its_own_fetch_only() {
    // Two readers of the same content, over one cache, each with a fetch at
    // its first demand (the mapping pages ahead) when the first starts to
    // close. That one's fetch demands nothing more and is no failure, and it
    // starts no other. The second's stream keeps its fetch and goes on.
    let f = fixture_built(noise(16 * MIB), fragmented);
    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    let other = another(&recording);
    let next = view_behind(&f, &other, &cache);
    let r = READ as usize;
    for (base, recording) in [(&base, &recording), (&next, &other)] {
        recording.fresh.set_closed(true);
        reads(base, &f.bytes, once(0..2 * r));
        recording.fresh.await_waiting(1);
    }
    recording.closing.store(true, Ordering::Release);
    recording.fresh.set_closed(false);
    other.fresh.set_closed(false);
    reads(&next, &f.bytes, once(2 * r..16 * MIB));
    other.fresh.await_idle();
    recording.fresh.await_idle();
    let behind = recording.fresh.demands();
    assert_eq!(behind.len(), 1, "{behind:?}");
    assert!(behind[0].0 <= 32, "{behind:?}");
    assert!(!ahead(&other.fresh.demands()).is_empty());
    let work = cache.diagnostics().unwrap();
    assert!(work.background_read_aheads >= 3, "{work:?}");
    assert_eq!(work.read_ahead_failures, 0);
    let started = work.background_read_aheads;
    reads(&base, &f.bytes, once(8 * MIB..8 * MIB + 4 * r));
    assert_eq!(cache.diagnostics().unwrap().background_read_aheads, started);
}

#[test]
fn a_stream_another_reader_pushes_out_keeps_its_fetch() {
    // A cache of two windows follows eight streams. While the first reader's
    // fetch waits with its first demand, another reader's reads start eight
    // and take all the places. The fetch still ends as it would
    // have: a full demand of chunks follows, which that reader then finds.
    let f = fixture_built(noise(16 * MIB), fragmented);
    let (base, recording, cache) = open_behind(&f, 2 * WINDOW);
    let r = READ as usize;
    recording.fresh.set_closed(true);
    reads(&base, &f.bytes, once(0..2 * r));
    recording.fresh.await_waiting(1);
    let next = view_behind(&f, &another(&recording), &cache);
    for far in (0..FOLLOWED).map(|i| 12 * MIB + 2 * i * r) {
        reads(&next, &f.bytes, once(far..far + r));
    }
    recording.fresh.set_closed(false);
    let deadline = Instant::now() + WAIT;
    while ahead(&recording.fresh.demands()).is_empty() {
        assert!(Instant::now() < deadline, "the fetch was cancelled");
        std::thread::sleep(Duration::from_millis(1));
    }
    recording.fresh.await_idle();
    assert_eq!(cache.diagnostics().unwrap().read_ahead_failures, 0);
}

#[test]
fn a_read_waits_for_no_other_readers_fetch() {
    // One reader's fetch behind its reads stays at the gate, as on a silent
    // connection. Another reader of the same content reads it to the end
    // meanwhile. With a cache that lets several fetches run it fetches behind
    // its own reads; with one that lets a single fetch run the held one is
    // the only one allowed there, and it fetches each window inside a read,
    // as without a fresh source.
    let f = fixture_with(noise(LARGE));
    for (cache, behind) in [(64 * MIB, true), (2 * WINDOW, false)] {
        let (base, recording, cache) = open_behind(&f, cache);
        let r = READ as usize;
        recording.fresh.set_closed(true);
        reads(&base, &f.bytes, once(0..2 * r));
        recording.fresh.await_waiting(1);
        let other = another(&recording);
        reads_apart(view_behind(&f, &other, &cache), &f.bytes, 0..LARGE)
            .recv_timeout(WAIT)
            .expect("a read waited for another reader's fetch");
        assert_eq!(recording.fresh.waiting.load(Ordering::SeqCst), 1);
        other.fresh.await_idle();
        assert_eq!(!other.fresh.demands().is_empty(), behind);
        // The first reader's first fetch left the first 2 MiB cached. Each
        // fetch inside a read past them reaches a window past it, but the
        // last; no read's own demand is as large. Two streams share the room
        // of the small cache until the first one was not read for 128 reads,
        // 16 MiB here (#412): a quarter of a window each, then whole ones.
        let demands = other.demands.lock().unwrap().clone();
        let sizes: Vec<usize> = (demands.iter().map(|(_, bytes)| *bytes))
            .filter(|bytes| *bytes > MIB)
            .collect();
        let of = |size: usize| {
            let near = size - MIB / 2..size + MIB / 2;
            sizes.iter().filter(|bytes| near.contains(*bytes)).count()
        };
        let (shared, whole) = (of(WINDOW / 4), of(WINDOW));
        println!("READ_AHEAD without a place: {sizes:?}");
        assert_eq!((shared > 5, whole > 0), (!behind, !behind), "{sizes:?}");
        assert!(sizes.len() <= shared + whole + 1, "{sizes:?}");
        assert_eq!(cache.diagnostics().unwrap().read_ahead_failures, 0);
        recording.fresh.set_closed(false);
        reads(&base, &f.bytes, once(2 * r..LARGE));
        recording.fresh.await_idle();
    }
}

#[test]
fn a_read_waits_for_no_other_readers_first_fetch() {
    // The same for a stream's first fetch, which one reader makes inside a
    // read: another reader reads the range it fetches, and past it, while
    // that demand is under way.
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    let r = READ as usize;
    let other = view_behind(&f, &another(&recording), &cache);
    let (bytes, (sent, received)) = (f.bytes.clone(), std::sync::mpsc::channel());
    *recording.during.lock().unwrap() = Some(Box::new(move || {
        let read = reads_apart(other, &bytes, 0..4 * MIB);
        sent.send(read.recv_timeout(WAIT).is_ok()).unwrap();
    }));
    reads(&base, &f.bytes, once(0..2 * r));
    assert_eq!(received.recv_timeout(WAIT), Ok(true));
}

#[test]
fn a_read_without_a_fresh_source_waits_for_no_fetch() {
    // #413: two clients without a fresh source look alike to the cache they
    // share, and may be two Workspaces': while one's read-ahead waits on its
    // Store, the other reads the same range, and past it.
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open(&f, 64 * MIB);
    let client = CanonicalClient::with_cache(
        Arc::new(another(&recording)),
        Some(Arc::new(f.store.clone())),
        cache,
    );
    let other = BaseView::open(Arc::new(client), f.root, f.scope).unwrap();
    let (bytes, (sent, received)) = (f.bytes.clone(), std::sync::mpsc::channel());
    *recording.during.lock().unwrap() = Some(Box::new(move || {
        let read = reads_apart(other, &bytes, 0..4 * MIB);
        sent.send(read.recv_timeout(WAIT).is_ok()).unwrap();
    }));
    reads(&base, &f.bytes, once(0..2 * READ as usize));
    assert_eq!(received.recv_timeout(WAIT), Ok(true));
}

#[test]
fn a_failed_fetch_behind_the_reads_is_no_reads_and_is_not_repeated() {
    // Every fetch behind the reads fails. Each read is served, on its own
    // demand past what the first fetch brought; each fetch made one attempt,
    // counted, and none was made again.
    let f = fixture_built(noise(16 * MIB), fragmented);
    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    recording.fresh.fail.store(true, Ordering::SeqCst);
    reads(&base, &f.bytes, once(0..6 * MIB));
    recording.fresh.await_idle();
    let deadline = Instant::now() + Duration::from_secs(30);
    let work = loop {
        let work = cache.diagnostics().unwrap();
        if work.read_ahead_failures == work.background_read_aheads {
            break work;
        }
        assert!(Instant::now() < deadline, "{work:?}");
        std::thread::sleep(Duration::from_millis(1));
    };
    // One fetch per step read at most, each one demand.
    assert!((1..=3).contains(&work.background_read_aheads), "{work:?}");
    let fresh = recording.fresh.demands();
    assert_eq!(fresh.len() as u64, work.read_ahead_failures, "{fresh:?}");
    let demands = recording.demands.lock().unwrap().clone();
    assert_eq!(ahead(&demands).len(), 1, "{demands:?}");
}

#[test]
fn a_panic_in_a_fetch_ends_it_for_the_reads_that_wait() {
    // Behind the reads: a read of the range of a fetch that panics waits for
    // it, goes on when it unwinds and is served on its own demand, and the
    // stream fetches behind its reads again.
    let f = fixture_built(noise(16 * MIB), fragmented);
    let (base, recording, cache) = open_behind(&f, 2 * WINDOW);
    let r = READ as usize;
    recording.fresh.panic.store(true, Ordering::SeqCst);
    recording.fresh.set_closed(true);
    reads(&base, &f.bytes, once(0..2 * r));
    recording.fresh.await_waiting(1);
    let waiting = reads_apart(
        view_behind(&f, &recording, &cache),
        &f.bytes,
        4 * MIB..4 * MIB + r,
    );
    std::thread::sleep(Duration::from_millis(200));
    assert!(waiting.try_recv().is_err(), "it waits for the fetch");
    recording.fresh.set_closed(false);
    waiting.recv_timeout(WAIT).expect("the fetch never ended");
    let work = cache.diagnostics().unwrap();
    assert_eq!(work.background_read_aheads, 1, "{work:?}");
    assert_eq!(work.read_ahead_failures, 1, "{work:?}");
    recording.fresh.panic.store(false, Ordering::SeqCst);
    let before = cache.diagnostics().unwrap().background_read_aheads;
    reads(&base, &f.bytes, once(8 * MIB..12 * MIB));
    recording.fresh.await_idle();
    assert!(cache.diagnostics().unwrap().background_read_aheads > before);

    // Inside a read: the read unwinds, and one that waits for it goes on.
    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    let next = view_behind(&f, &recording, &cache);
    let (bytes, (sent, received)) = (f.bytes.clone(), std::sync::mpsc::channel());
    *recording.during.lock().unwrap() = Some(Box::new(move || {
        sent.send(reads_apart(next, &bytes, 2 * r..3 * r)).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        panic!("test first fetch");
    }));
    let bytes = f.bytes.clone();
    let read = std::thread::spawn(move || reads(&base, &bytes, once(0..2 * r)));
    let waiting = received.recv_timeout(WAIT).unwrap();
    waiting.recv_timeout(WAIT).expect("the fetch never ended");
    assert!(read.join().is_err());
}

#[test]
fn a_failed_first_fetch_fails_its_read_and_starts_none_behind_it() {
    // #413: a stream's first fetch is made in the read that continues it, as
    // without a fresh source: it fails, and so does that read. No fetch starts
    // behind a failed read, and the reads after it are served on their own
    // demand without repeating it.
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    let r = READ as usize;
    assert_eq!(read(&base, 8, 0, READ), f.bytes[..r]);
    *recording.most_ids.lock().unwrap() = 32;
    let plan = base.plan_read(8, READ.into(), READ).unwrap();
    assert!(plan.emit(&mut Vec::new()).is_err());
    let work = cache.diagnostics().unwrap();
    assert_eq!(
        (work.background_read_aheads, work.read_ahead_failures),
        (0, 0)
    );
    *recording.most_ids.lock().unwrap() = usize::MAX;
    recording.demands.lock().unwrap().clear();
    reads(&base, &f.bytes, once(2 * r..RAMP));
    recording.fresh.await_idle();
    let demands = recording.demands.lock().unwrap().clone();
    assert!(!demands.is_empty());
    assert!(ahead(&demands).is_empty(), "{demands:?}");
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
    let demands = recording.demands.lock().unwrap().clone();
    assert_eq!(ahead(&demands).len(), 1, "{demands:?}");
    assert_eq!(cache.diagnostics().unwrap().read_ahead_failures, 0);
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
            + fresh.iter().map(|(_, bytes)| *bytes).sum::<usize>()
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
    let behind = recording.fresh.demands();
    // The first fetch: one demand of the read's own range and 2 MiB, after
    // the demand of the mapping pages it walks; the reads' own demands are
    // waves.
    let first = ahead(&demands);
    assert_eq!(first.len(), 1, "{demands:?}");
    assert!(
        (RAMP..=RAMP + READ as usize + MIB).contains(&first[0].1),
        "{demands:?}"
    );
    // Behind the reads: whole steps, the last one cut at the file's end.
    let steps: Vec<usize> = behind.iter().map(|(_, bytes)| *bytes).collect();
    let (last, whole) = steps.split_last().expect("fetches behind the reads");
    assert!(*last <= SHORT_STEP + MIB, "{steps:?}");
    assert!(
        whole
            .iter()
            .all(|bytes| (SHORT_STEP - MIB..=SHORT_STEP + MIB).contains(bytes)),
        "{steps:?}"
    );
    let after_first = LARGE - 2 * READ as usize - RAMP;
    assert_eq!(steps.len(), after_first.div_ceil(SHORT_STEP), "{steps:?}");
    assert!(behind.iter().all(|(ids, _)| *ids > 32), "{behind:?}");
    // One demand per fetch behind the reads (each step's leaves came with
    // the fetch before it), so no more in all than inline but for the
    // fetches more than inline makes; every chunk and page once.
    let total = demands.len() + behind.len();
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

/// Canonical bytes demanded so far, by the reads and behind them.
fn fetched(recording: &Recording) -> usize {
    let demands = recording.demands.lock().unwrap().clone();
    (demands.iter().chain(&recording.fresh.demands()))
        .map(|(_, bytes)| *bytes)
        .sum()
}

#[test]
fn a_stream_that_began_inside_its_file_earns_its_steps() {
    // #412: such a stream has at most twice what it read fetched at once, or
    // 256 KiB. The next fetch starts with less than that left, so past any
    // read less than twice that is fetched, and no more than for any stream:
    // one and a half windows, and 1 MiB when the last step reaches the end of
    // the file. The steps grow to whole ones, which fetch most of the file.
    // Same read-only file, fresh cache, fetch threads and recorder for each request size.
    let f = fixture_with(noise(LARGE));
    for request in [READ, READ / 2] {
        let (base, recording, cache) = open_behind(&f, 64 * MIB);
        let mut offset = MIB;
        while offset < f.bytes.len() {
            let piece = read(&base, 8, offset as u64, request);
            assert_eq!(piece, f.bytes[offset..offset + piece.len()], "at {offset}");
            offset += piece.len();
            let earned = (2 * (offset - MIB)).max(256 * 1024);
            let most = (2 * earned).min(WINDOW + WINDOW / 2 + MIB);
            // Chunks at both ends, and pages.
            let past = fetched(&recording).saturating_sub(offset - MIB);
            assert!(past < most + 256 * 1024, "{past} past {offset}");
        }
        recording.fresh.await_idle();
        let steps: Vec<usize> = (recording.fresh.demands().iter())
            .map(|(_, bytes)| *bytes)
            .collect();
        assert!(steps.iter().all(|bytes| *bytes < STEP + MIB), "{steps:?}");
        let whole = steps.iter().filter(|bytes| **bytes > STEP - MIB).count();
        assert!(whole >= (LARGE - 2 * STEP) / STEP - 1, "{steps:?}");
        let work = cache.diagnostics().unwrap();
        assert_eq!((work.read_ahead_failures, work.evictions), (0, 0));
        println!("READ_AHEAD earned request={request} steps={steps:?}");
    }
}

#[test]
fn a_file_read_from_its_start_is_fetched_alike_with_any_buffer() {
    // #412: the requests (KiB) the kernel sends for a program that reads a
    // file whole depend on the program's buffer. The first ones as recorded
    // for `cat`, `sha256sum`, `dd bs=4k` and `dd bs=8k`; the last two repeat.
    // All get 2 MiB inside the second read, then whole steps behind the reads.
    let f = fixture_with(noise(LARGE));
    let programs: [&[u32]; 4] = [
        &[128, 128],
        &[64, 128, 64, 128, 128, 128],
        &[16, 32, 16, 32, 64, 128, 128],
        &[16, 32],
    ];
    for requests in programs {
        let (base, recording, cache) = open_behind(&f, 64 * MIB);
        let again = &requests[requests.len() - 2..];
        let mut sizes = requests.iter().chain(again.iter().cycle());
        let mut offset = 0;
        while offset < f.bytes.len() {
            let size = sizes.next().unwrap() * 1024;
            let piece = read(&base, 8, offset as u64, size);
            assert_eq!(piece, f.bytes[offset..offset + piece.len()], "at {offset}");
            offset += piece.len();
        }
        recording.fresh.await_idle();
        let inline = ahead(&recording.demands.lock().unwrap());
        assert!(inline.len() == 1 && inline[0].1 >= RAMP, "{inline:?}");
        let behind = recording.fresh.demands();
        let steps = (LARGE - RAMP) / SHORT_STEP;
        assert_eq!(behind.len(), steps, "{requests:?}: {behind:?}");
        assert_eq!(cache.diagnostics().unwrap().read_ahead_failures, 0);
    }
}

/// Waits (bounded) until every fetch started behind the reads has made its
/// demand and ended.
fn await_started(recording: &Recording, cache: &CanonicalCache) {
    let deadline = Instant::now() + WAIT;
    let started = || cache.diagnostics().unwrap().background_read_aheads;
    while (recording.fresh.demands().len() as u64) < started() {
        assert!(Instant::now() < deadline, "a started fetch demands nothing");
        std::thread::sleep(Duration::from_millis(1));
    }
    recording.fresh.await_idle();
}

#[test]
fn a_reader_that_jumps_fetches_little_it_does_not_read() {
    // #412: a compiler reads a library in many places, a few reads each. What
    // is fetched for a place is about four times what is read there at most,
    // where 2 MiB inside its second read and a step behind it are 8 MiB.
    let f = fixture_with(noise(LARGE));
    let (base, recording, cache) = open_behind(&f, 64 * MIB);
    let r = READ as usize;
    let places = [(1, 2), (5, 3), (9, 1), (13, 2), (17, 3), (21, 2)];
    for (at, count) in places {
        reads(&base, &f.bytes, once(at * MIB..at * MIB + count * r));
        await_started(&recording, &cache);
    }
    let asked = places.map(|(_, count)| count * r).iter().sum::<usize>();
    let brought = fetched(&recording);
    assert!(
        brought < 4 * asked + places.len() * 256 * 1024,
        "{brought} for {asked}"
    );
    assert_eq!(cache.diagnostics().unwrap().read_ahead_failures, 0);
    println!("READ_AHEAD jumping asked={asked} fetched={brought}");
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

#[test]
fn eight_files_read_at_once_are_followed_and_share_the_room() {
    // #412: eight readers of a file each take turns, over a cache that lets
    // four fetches run at once. While it followed four streams each was
    // forgotten before its next read, and every read waited for its Store.
    // All are followed now, and most reads find their chunks. No more fetches
    // run at once than before, no more is fetched and not read yet, and it is
    // read before the cache drops it, though the files are larger than that.
    // The same from the start of the files and from inside them.
    const READERS: usize = 8;
    const FILE: usize = 12 * MIB;
    let r = READ as usize;
    // Continue the same stream across files without a second 96 MiB buffer.
    let mut bytes = noise_bytes(READERS * FILE);
    let files: Vec<Fixture> = (0..READERS)
        .map(|_| fixture_with(bytes.by_ref().take(FILE).collect()))
        .collect();
    for begin in [0, MIB] {
        let (_, recording, cache) = open_behind(&files[0], 64 * MIB);
        // Readers of their own, whose demands are counted together.
        let readers: Vec<BaseView> = (files.iter())
            .map(|f| {
                let reader = Recording {
                    store: f.store.clone(),
                    demands: recording.demands.clone(),
                    fresh: recording.fresh.clone(),
                    ..another(&recording)
                };
                view_behind(f, &reader, &cache)
            })
            .collect();
        recording.demands.lock().unwrap().clear();
        let mut most_ahead = 0;
        for offset in (begin..FILE).step_by(r) {
            for (base, f) in readers.iter().zip(&files) {
                reads(base, &f.bytes, once(offset..offset + r));
            }
            let read = READERS * (offset + r - begin);
            most_ahead = most_ahead.max(fetched(&recording).saturating_sub(read));
        }
        recording.fresh.await_idle();
        let (asked, brought) = (READERS * (FILE - begin), fetched(&recording));
        let waits = recording.demands.lock().unwrap().len();
        let running = recording.fresh.most_running.load(Ordering::SeqCst);
        println!(
            "READ_AHEAD eight from {begin}: asked={asked} fetched={brought} \
             demands in {} reads={waits} at once={running} most ahead={most_ahead}",
            asked / r
        );
        assert!(waits < asked / r / 4, "{waits} demands of {}", asked / r);
        assert!(running <= 4, "{running} fetches at once");
        assert!(most_ahead < 4 * (WINDOW + WINDOW / 2), "{most_ahead} ahead");
        assert!(brought < asked + asked / 5, "{brought} for {asked}");
        assert_eq!(cache.diagnostics().unwrap().read_ahead_failures, 0);
    }
}

#[test]
fn a_stream_nobody_reads_on_gives_its_room_back() {
    // #412: seven readers stop after two reads. One that goes on shares the
    // room with them, a quarter of a step each, until none of the last 128
    // reads was theirs, and then has whole steps again. Readers that reached
    // the ends of their files take no room at all.
    let r = READ as usize;
    let f = fixture_with(noise(LARGE));
    let end = fixture_with(f.bytes[..4 * MIB].to_vec());
    for stopped in [true, false] {
        let (base, recording, cache) = open_behind(&f, 64 * MIB);
        for _ in 0..7 {
            let other = Recording {
                store: if stopped { &f } else { &end }.store.clone(),
                ..another(&recording)
            };
            if stopped {
                let other = view_behind(&f, &other, &cache);
                reads(&other, &f.bytes, once(0..2 * r));
            } else {
                let other = view_behind(&end, &other, &cache);
                reads(&other, &end.bytes, once(0..end.bytes.len()));
            }
        }
        reads(&base, &f.bytes, once(0..LARGE));
        recording.fresh.await_idle();
        let steps: Vec<usize> = (ahead(&recording.fresh.demands()).iter())
            .map(|(_, bytes)| *bytes)
            .collect();
        println!("READ_AHEAD room back, stopped={stopped}: {steps:?}");
        let whole = |bytes: &&usize| (STEP - MIB..STEP + MIB).contains(*bytes);
        let small = steps.iter().take_while(|bytes| **bytes < STEP / 2).count();
        assert_eq!(small > 2, stopped, "{steps:?}");
        assert!(
            steps.iter().skip(small).filter(whole).count() >= 2,
            "{steps:?}"
        );
        assert_eq!(cache.diagnostics().unwrap().read_ahead_failures, 0);
    }
}
