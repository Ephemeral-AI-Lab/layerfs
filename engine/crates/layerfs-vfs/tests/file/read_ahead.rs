//! layerfs-project #97: a sequential base read of committed chunked content
//! fetches the next 8 MiB window's chunks in one upstream demand, within a
//! cache of at least two windows; random reads, small files and a small
//! cache fetch nothing ahead. A read-ahead that stops short of its window
//! (2 KiB chunks: one demand takes 1,023 of a window's 4,096) resumes at the
//! read that passes where it stopped (layerfs-project#272 P4a). Public API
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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MIB: usize = 1024 * 1024;
/// One kernel read request.
const READ: u32 = 128 * 1024;
/// The large file, serial 8: non-repeating, so no chunk is shared.
const LARGE: usize = 32 * MIB;
/// The read-ahead window the client fetches.
const WINDOW: usize = 8 * MIB;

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
}
type Named = (BTreeSet<ObjectId>, Vec<(usize, usize)>);
type During = Box<dyn FnOnce() + Send>;
impl AuthenticatedObjects for Recording {
    fn read_canonical_batch(&self, ids: &[ObjectId]) -> ContentResult<Vec<Vec<u8>>> {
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
fn a_forward_skip_read_does_not_fail_from_read_ahead() {
    let f = fixture_built(noise(16 * MIB), fragmented);
    let (base, recording, _) = open(&f, 64 * MIB);
    assert_eq!(read(&base, 8, 0, READ), f.bytes[..READ as usize]);
    *recording.most_ids.lock().unwrap() = 32;
    let offset = MIB as u64;
    let mut out = Vec::new();
    base.plan_read(8, offset, READ)
        .unwrap()
        .emit(&mut out)
        .expect("forward skip read must not fail when read-ahead fails");
    assert_eq!(out, f.bytes[offset as usize..][..READ as usize]);
}

#[test]
fn reordered_reads_within_an_active_window_keep_reading_ahead() {
    let f = fixture_with(noise(16 * MIB));
    let (base, recording, _) = open(&f, 64 * MIB);
    let w = READ as usize;
    // Two adjacent reads start the first 4 MiB read-ahead window.
    assert_eq!(read(&base, 8, 0, READ), f.bytes[..w]);
    assert_eq!(read(&base, 8, READ.into(), READ), f.bytes[w..2 * w]);
    recording.demands.lock().unwrap().clear();
    // Subsequent pairs arrive out of order (simulating concurrent NFS workers)
    // across multiple 4 MiB windows; the active stream must stay matched and
    // keep prefetching whole windows rather than falling back to per-read demands.
    let mut ranges = Vec::new();
    for pair in (2..96).step_by(2) {
        ranges.push((pair + 1) * w..(pair + 2) * w);
        ranges.push(pair * w..(pair + 1) * w);
    }
    reads(&base, &f.bytes, ranges);
    let demands = recording.demands.lock().unwrap().clone();
    assert!(
        demands.len() <= 8,
        "reordered sequential reads fell back to on-demand fetches: {demands:?}"
    );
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
fn read_ahead_worker_failure_does_not_strand_later_reads() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    };
    let f = fixture_with(noise(LARGE));
    let (base, recording, _) = open(&f, 64 * MIB);
    assert_eq!(read(&base, 8, 0, READ), f.bytes[..READ as usize]);
    assert_eq!(
        read(&base, 8, READ.into(), READ),
        f.bytes[READ as usize..2 * READ as usize]
    );
    let failed_worker = Arc::new(AtomicBool::new(false));
    let seen = failed_worker.clone();
    *recording.during.lock().unwrap() = Some(Box::new(move || {
        if std::thread::current().name() == Some("layerfs-vfs-prefetch") {
            seen.store(true, Ordering::Release);
            panic!("review: injected background provider panic");
        }
    }));
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        for offset in (2 * READ as usize..LARGE).step_by(READ as usize) {
            assert_eq!(
                read(&base, 8, offset as u64, READ),
                f.bytes[offset..offset + READ as usize]
            );
        }
        let _ = send.send(());
    });
    let completed = receive.recv_timeout(Duration::from_secs(20));
    let panicked = failed_worker.load(Ordering::Acquire);
    println!("background_worker_panicked={panicked} later_reads={completed:?}");
    assert!(panicked);
    assert_eq!(completed, Ok(()));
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
