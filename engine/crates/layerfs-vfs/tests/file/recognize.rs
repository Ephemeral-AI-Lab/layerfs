//! The write recognizer over a content-built base: gate, follow, search, the
//! unmatched budget, forward sources, memory-only passes, and writes stored
//! with their claims in a real overlay and read back.
use crate::common;

use common::{fixture_with, Fixture};
use layerfs_content::file::cdc::FastCdc;
use layerfs_overlay::{
    BaseSource, Changes, Inode, InodeKind, Overlay, PayloadWrite, ProfileConfig, WriteClaims,
    CELL_BYTES, READ_WINDOW, RUN_BYTES, WRITE_CLAIMS, WRITE_WINDOW,
};
use layerfs_vfs::{
    BaseView, CanonicalCache, CanonicalClient, Recognition, RecognizeWork, WriteRun,
    RECOGNIZE_BYTES, UNMATCHED_BYTES,
};
use std::{num::NonZeroU64, sync::Arc};

fn tok(n: u64) -> NonZeroU64 {
    NonZeroU64::new(n).unwrap()
}

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;
/// The large regular file of the fixture.
const FILE: u64 = 8;

fn noise(length: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    let mut bytes = Vec::with_capacity(length + 8);
    while bytes.len() < length {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        bytes.extend_from_slice(&state.to_le_bytes());
    }
    bytes.truncate(length);
    bytes
}
struct Base {
    fixture: Fixture,
    cache: Arc<CanonicalCache>,
    view: BaseView,
}
fn base(bytes: Vec<u8>) -> Base {
    let fixture = fixture_with(bytes);
    let cache = Arc::new(CanonicalCache::new(8 * MIB));
    let client = Arc::new(CanonicalClient::with_cache(
        Arc::new(fixture.store.clone()),
        Some(Arc::new(fixture.store.clone())),
        cache.clone(),
    ));
    let view = BaseView::open(client, fixture.root, fixture.scope).unwrap();
    Base {
        fixture,
        cache,
        view,
    }
}
impl Base {
    fn resident(&self) -> BaseView {
        self.view
            .with_client(Arc::new(CanonicalClient::resident(self.cache.clone())))
    }
}
/// Writes `content[from..]` at its own offsets in requests of `request`
/// bytes and returns the claims of each, checked against the committed bytes.
/// Every request is published under the next revision.
fn rewrite(
    base: &Base,
    run: &mut WriteRun,
    work: &mut RecognizeWork,
    content: &[u8],
    from: usize,
    request: usize,
) -> Vec<(u64, WriteClaims)> {
    rewrite_published(base, run, work, content, from, request, true)
}
/// The same; `published` says whether the run learns of each publication.
fn rewrite_published(
    base: &Base,
    run: &mut WriteRun,
    work: &mut RecognizeWork,
    content: &[u8],
    from: usize,
    request: usize,
    published: bool,
) -> Vec<(u64, WriteClaims)> {
    let committed = &base.fixture.bytes;
    let mut claimed = Vec::new();
    for (index, start) in (from..content.len()).step_by(request).enumerate() {
        let data = &content[start..content.len().min(start + request)];
        // The revision of the request before this one, and of this one.
        let (earlier, revision) = (100 + index as i64, 101 + index as i64);
        if !run.wants(&base.view, data.len()) {
            continue;
        }
        let token = tok(index as u64 + 1);
        let Recognition::Decided(claims) =
            run.recognize(&base.view, FILE, start as u64, data, Some(token), work)
        else {
            panic!("a client with a provider needs no base");
        };
        if published {
            run.published(start as u64, (start + data.len()) as u64, token, revision);
        }
        let Some(claims) = claims else {
            continue;
        };
        assert!(!claims.ranges.is_empty() && claims.ranges.len() <= WRITE_CLAIMS);
        // Only a claim under the earlier request's revision begins before
        // this request, and never before that request or one chunk back.
        let mut at = start as u64;
        if claims.ranges[0].offset < at {
            assert!(published && index > 0);
            assert_eq!(claims.after, Some(earlier));
            at = (start - request.min(RUN_BYTES)) as u64;
        }
        for range in &claims.ranges {
            assert!(range.length > 0 && range.offset >= at, "{range:?}");
            at = range.offset + range.length;
            assert!(at <= (start + data.len()) as u64, "{range:?}");
            let (file, source) = (range.offset as usize, range.source_offset as usize);
            let length = range.length as usize;
            assert_eq!(
                content[file..file + length],
                committed[source..source + length],
                "{range:?}"
            );
        }
        claimed.push((start as u64, claims));
    }
    claimed
}
/// File bytes the claims cover. A claim that reaches back over an earlier
/// request repeats bytes that request already claimed; they count once.
fn total(claimed: &[(u64, WriteClaims)]) -> u64 {
    let (mut bytes, mut covered) = (0, 0);
    for range in claimed.iter().flat_map(|(_, claims)| &claims.ranges) {
        let end = range.offset + range.length;
        bytes += end.saturating_sub(range.offset.max(covered));
        covered = covered.max(end);
    }
    bytes
}

#[test]
fn the_gate_passes_only_a_chunked_committed_file_and_a_write_of_one_chunk() {
    let base = base(noise(MIB, 3));
    let (mut work, data) = (RecognizeWork::default(), noise(64 * KIB, 5));
    // The small whole file, a directory, a symlink and a serial the base
    // does not hold: one pass each, then no further pass.
    for serial in [2, 1, 3, 99] {
        let mut run = WriteRun::default();
        assert!(run.wants(&base.view, data.len()));
        assert_eq!(
            run.recognize(&base.view, serial, 0, &data, Some(tok(1)), &mut work),
            Recognition::Decided(None)
        );
        assert!(!run.wants(&base.view, data.len()), "serial {serial}");
    }
    assert_eq!(
        (work.passes, work.hashed_bytes, work.scanned_bytes),
        (4, 0, 0)
    );
    // A write below one minimum chunk is never examined.
    let run = WriteRun::default();
    assert!(!run.wants(&base.view, RECOGNIZE_BYTES - 1));
    assert!(run.wants(&base.view, RECOGNIZE_BYTES));
    // Another base starts over, whatever the run decided before.
    let other = self::base(noise(MIB, 4));
    let mut run = WriteRun::default();
    run.recognize(&base.view, 2, 0, &data, Some(tok(1)), &mut work);
    assert!(!run.wants(&base.view, data.len()) && run.wants(&other.view, data.len()));
}

#[test]
fn a_shifted_tail_is_claimed_in_whole_chunks_by_one_search_and_then_followed() {
    let committed = noise(3 * MIB, 7);
    let base = base(committed.clone());
    let middle = MIB + 12_345;
    for (label, content, from) in [
        (
            "insert",
            {
                let mut content = committed.clone();
                content.splice(middle..middle, noise(4096, 9));
                content
            },
            middle,
        ),
        (
            "delete",
            {
                let mut content = committed.clone();
                content.drain(middle..middle + 4096);
                content
            },
            middle,
        ),
        (
            "prepend",
            {
                let mut content = noise(4096, 11);
                content.extend_from_slice(&committed);
                content
            },
            0,
        ),
    ] {
        for request in [64 * KIB, 128 * KIB] {
            let (mut run, mut work) = (WriteRun::default(), RecognizeWork::default());
            let claimed = rewrite(&base, &mut run, &mut work, &content, from, request);
            let written = (content.len() - from) as u64;
            let bytes = total(&claimed);
            println!(
                "RECOGNIZE {label} request={request} written={written} claimed={bytes} \
                 requests={} {work:?}",
                claimed.len()
            );
            // The chunk that crosses a request's end is completed by the
            // next one: what stays unclaimed is the edit and the chunks cut
            // by it and by the first request.
            assert!(
                written - bytes <= 2 * 64 * KIB as u64,
                "{label}: {bytes} of {written}"
            );
            // Without a known publication a request keeps only the chunks
            // that lie wholly in it.
            let (mut alone, mut idle) = (WriteRun::default(), RecognizeWork::default());
            let whole =
                rewrite_published(&base, &mut alone, &mut idle, &content, from, request, false);
            assert!(whole.iter().all(|(_, claims)| claims.after.is_none()));
            assert!(
                total(&whole) * 2 > written && total(&whole) < bytes,
                "{label}"
            );
            // One search finds the shift; every later request follows it.
            assert!(work.scanned_bytes <= 4 * 64 * KIB as u64, "{work:?}");
            assert!(work.hashed_bytes < written + 64 * KIB as u64, "{work:?}");
            // Sources move forward through the file. A claim that reaches
            // back repeats the end of the one before it and goes on from it.
            let (mut start, mut source) = (0, 0);
            for range in claimed.iter().flat_map(|(_, claims)| &claims.ranges) {
                let end = range.source_offset + range.length;
                assert!(
                    range.source_offset >= start && end > source,
                    "{label}: {range:?}"
                );
                (start, source) = (range.source_offset, end);
            }
        }
    }
}

/// A program that grows a file moves its tail from the end backward: the
/// requests arrive in falling offsets, as the benchmark's writer and
/// `memmove` send them.
#[test]
fn a_tail_moved_from_the_end_backward_is_claimed_across_requests() {
    let committed = noise(3 * MIB, 7);
    let base = base(committed.clone());
    let middle = MIB + 12_345;
    let mut content = committed.clone();
    content.splice(middle..middle, noise(4096, 9));
    let from = middle + 4096;
    for (request, published) in [(64 * KIB, true), (128 * KIB, true), (64 * KIB, false)] {
        let (mut run, mut work) = (WriteRun::default(), RecognizeWork::default());
        let mut covered = vec![false; content.len()];
        let (mut end, mut revision, mut reached, mut seq) = (content.len(), 100_i64, 0, 0_u64);
        while end > from {
            seq += 1;
            let token = tok(seq);
            let start = from.max(end.saturating_sub(request));
            let data = &content[start..end];
            assert!(run.wants(&base.view, data.len()));
            let Recognition::Decided(claims) =
                run.recognize(&base.view, FILE, start as u64, data, Some(token), &mut work)
            else {
                panic!("a client with a provider needs no base");
            };
            if let Some(claims) = claims {
                assert!(claims.ranges.len() <= WRITE_CLAIMS);
                let last = claims.ranges.last().unwrap();
                // Only a claim under the revision of the request above ends
                // after this request, and at most one chunk after it.
                let to = (last.offset + last.length) as usize;
                if to > end {
                    assert!(published && to <= end + RUN_BYTES, "{last:?}");
                    assert_eq!(claims.after, Some(revision));
                    reached += 1;
                }
                for range in &claims.ranges {
                    assert!(
                        range.offset as usize >= start && range.length > 0,
                        "{range:?}"
                    );
                    let (file, source) = (range.offset as usize, range.source_offset as usize);
                    let length = range.length as usize;
                    assert_eq!(
                        content[file..file + length],
                        committed[source..source + length]
                    );
                    assert_eq!(file - source, 4096, "{range:?}");
                    covered[file..file + length].fill(true);
                }
            }
            revision += 1;
            if published {
                run.published(start as u64, end as u64, token, revision);
            }
            end = start;
        }
        let written = content.len() - from;
        let bytes = covered.iter().filter(|byte| **byte).count();
        println!(
            "RECOGNIZE backward request={request} published={published} written={written} \
             claimed={bytes} reached={reached} {work:?}"
        );
        if published {
            // Every boundary but the first is joined: what stays unclaimed
            // is the top request before its first found chunk and the chunk
            // the edit cut.
            assert!(written - bytes <= 2 * 64 * KIB, "{bytes} of {written}");
            assert!(reached >= written / request - 2, "{reached}");
        } else {
            assert!(reached == 0 && bytes * 2 > written && bytes * 10 < written * 9);
        }
        assert!(
            work.hashed_bytes < (written + 2 * 64 * KIB) as u64,
            "{work:?}"
        );
    }
}

/// The cells a writer job would store for a tail moved down by one cell in
/// requests that begin on cell boundaries: a claim is whole cells, so two
/// claims that meet inside a cell without being one range leave that cell.
#[test]
fn an_aligned_delete_leaves_no_stored_cell_between_claims() {
    const CELL: usize = 4096;
    let committed = noise(16 * MIB, 41);
    let base = base(committed.clone());
    let p = 4 * MIB;
    let mut content = committed.clone();
    content.drain(p..p + CELL);
    let request = 64 * KIB;
    let (mut run, mut work) = (WriteRun::default(), RecognizeWork::default());
    let mut stored = vec![false; content.len().div_ceil(CELL)];
    let mut log: Vec<(usize, Vec<(u64, u64)>)> = Vec::new();
    for (index, start) in (p..content.len()).step_by(request).enumerate() {
        let token = tok(index as u64 + 1);
        let data = &content[start..content.len().min(start + request)];
        let Recognition::Decided(claims) =
            run.recognize(&base.view, FILE, start as u64, data, Some(token), &mut work)
        else {
            panic!("a client with a provider needs no base");
        };
        run.published(
            start as u64,
            (start + data.len()) as u64,
            token,
            101 + index as i64,
        );
        stored[start / CELL..(start + data.len()).div_ceil(CELL)].fill(true);
        let ranges = claims.map_or(Vec::new(), |claims| claims.ranges);
        for range in &ranges {
            let (from, to) = (
                range.offset as usize,
                (range.offset + range.length) as usize,
            );
            stored[from.div_ceil(CELL)..to / CELL].fill(false);
        }
        log.push((
            start,
            ranges
                .iter()
                .map(|r| (r.offset, r.offset + r.length))
                .collect(),
        ));
    }
    let cells: Vec<usize> = (0..stored.len()).filter(|cell| stored[*cell]).collect();
    println!(
        "RECOGNIZE aligned delete stored cells={} {work:?}",
        cells.len()
    );
    for cell in cells.iter().take(6) {
        let at = cell * CELL;
        let near: Vec<_> = log
            .iter()
            .filter(|(start, _)| start + 2 * request > at && *start < at + 2 * request)
            .collect();
        println!("RECOGNIZE stored cell at {at} ({}): {near:?}", at % request);
    }
    assert!(cells.len() <= 1, "{}", cells.len());
}

#[test]
fn a_whole_rewrite_follows_the_unchanged_part_and_finds_the_shift_after_an_edit() {
    let committed = noise(2 * MIB, 13);
    let base = base(committed.clone());
    let mut content = committed.clone();
    // An equal-length overwrite, then an insert further on.
    content[300 * KIB..300 * KIB + 100].fill(0x5a);
    content.splice(MIB..MIB, noise(300, 15));
    let (mut run, mut work) = (WriteRun::default(), RecognizeWork::default());
    let claimed = rewrite(&base, &mut run, &mut work, &content, 0, 128 * KIB);
    let bytes = total(&claimed);
    println!(
        "RECOGNIZE rewrite claimed={bytes} of {} {work:?}",
        content.len()
    );
    assert!(bytes * 4 > content.len() as u64 * 3, "{bytes}");
    let shifts: std::collections::BTreeSet<i64> = claimed
        .iter()
        .flat_map(|(_, claims)| &claims.ranges)
        .map(|range| range.offset as i64 - range.source_offset as i64)
        .collect();
    assert_eq!(shifts.into_iter().collect::<Vec<_>>(), [0, 300]);
}

#[test]
fn bytes_that_match_nothing_stop_the_search_after_a_fixed_budget() {
    let base = base(noise(4 * MIB, 17));
    let content = noise(4 * MIB, 19);
    let (mut run, mut work) = (WriteRun::default(), RecognizeWork::default());
    let claimed = rewrite(&base, &mut run, &mut work, &content, 0, 64 * KIB);
    println!("RECOGNIZE unmatched {work:?}");
    assert!(claimed.is_empty());
    assert_eq!(work.passes, UNMATCHED_BYTES / (64 * KIB as u64));
    assert_eq!(work.scanned_bytes, 2 * UNMATCHED_BYTES);
    // Only a length that happens to fit two candidates is hashed.
    assert!(work.hashed_bytes < UNMATCHED_BYTES / 4, "{work:?}");
    assert!(!run.wants(&base.view, 64 * KIB));
}

#[test]
fn a_shift_that_would_move_the_source_backward_is_not_claimed() {
    let committed = noise(2 * MIB, 23);
    let base = base(committed.clone());
    let (mut run, mut work) = (WriteRun::default(), RecognizeWork::default());
    // The unchanged first half, in place.
    let claimed = rewrite(&base, &mut run, &mut work, &committed[..MIB], 0, 128 * KIB);
    assert!(total(&claimed) > MIB as u64 / 2);
    // Then bytes below the last claim that equal content 4 KiB further on.
    let (at, data) = (512 * KIB, &committed[516 * KIB..644 * KIB]);
    let outcome = run.recognize(&base.view, FILE, at as u64, data, Some(tok(100)), &mut work);
    assert_eq!(outcome, Recognition::Decided(None));
    // The same bytes with no earlier claim are found.
    let mut fresh = WriteRun::default();
    let Recognition::Decided(Some(claims)) =
        fresh.recognize(&base.view, FILE, at as u64, data, Some(tok(101)), &mut work)
    else {
        panic!("a fresh run finds the shift");
    };
    assert_eq!(
        claims.ranges[0].source_offset - claims.ranges[0].offset,
        4 * KIB as u64
    );
}

#[test]
fn a_memory_only_pass_asks_for_the_base_and_records_nothing() {
    let committed = noise(MIB, 29);
    let base = base(committed.clone());
    let resident = base.resident();
    let data = &committed[100 * KIB..228 * KIB];
    let (mut run, mut work) = (WriteRun::default(), RecognizeWork::default());
    let demand = || {
        base.fixture
            .store
            .demand
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    let before = demand();
    assert_eq!(
        run.recognize(
            &resident,
            FILE,
            100 * KIB as u64,
            data,
            Some(tok(1)),
            &mut work
        ),
        Recognition::NeedsBase
    );
    assert_eq!(format!("{run:?}"), format!("{:?}", WriteRun::default()));
    assert_eq!(demand(), before);
    // The pass over the provider reads mapping pages and no chunk.
    let served = || {
        base.fixture
            .store
            .served
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    let payload = served();
    let Recognition::Decided(Some(first)) = run.recognize(
        &base.view,
        FILE,
        100 * KIB as u64,
        data,
        Some(tok(1)),
        &mut work,
    ) else {
        panic!("the unchanged bytes are found");
    };
    assert!(
        served() - payload < 64 * KIB as u64,
        "{}",
        served() - payload
    );
    // Now the pages are in memory: the same pass decides without a provider.
    let (mut again, before) = (WriteRun::default(), demand());
    let outcome = again.recognize(
        &resident,
        FILE,
        100 * KIB as u64,
        data,
        Some(tok(2)),
        &mut work,
    );
    assert_eq!(outcome, Recognition::Decided(Some(first)));
    assert_eq!(demand(), before);
    assert_eq!(work.needs_base, 1);
}

/// The committed chunk boundaries of `bytes`, by the frozen scanner: the
/// first is 0 and the last the length.
fn bounds(bytes: &[u8]) -> Vec<usize> {
    let mut bounds = vec![0];
    FastCdc::new()
        .scan(bytes, |chunk| {
            bounds.push(bounds.last().unwrap() + chunk.len());
            Ok(())
        })
        .unwrap();
    bounds
}
/// The writes of `FILE` as the daemon makes them: a pass when the run wants
/// one, the publication in a real overlay with the pass's claims, and its
/// revision back to the run. `model` is what the file must read.
struct Writer<'a> {
    base: &'a Base,
    run: WriteRun,
    work: RecognizeWork,
    next_token: u64,
    dir: std::path::PathBuf,
    db: Overlay,
    source: BaseSource,
    /// The revision of the last publication.
    revision: i64,
    model: Vec<u8>,
    /// Names the write in a failure.
    step: String,
}
impl<'a> Writer<'a> {
    fn new(base: &'a Base, label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "layerfs-vfs-recognize-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Overlay::create(&dir.join("overlay.sqlite"), ProfileConfig::default()).unwrap();
        db.open_workspace([2; 32]).unwrap();
        let source = db.acquire_base_source(1).unwrap();
        Self {
            base,
            run: WriteRun::default(),
            work: RecognizeWork::default(),
            next_token: 0,
            dir,
            db,
            source,
            revision: 0,
            model: base.fixture.bytes.clone(),
            step: String::new(),
        }
    }
    fn publish(&mut self, write: Option<(usize, &[u8])>, claims: Option<WriteClaims>) {
        let inode = Inode {
            serial: FILE,
            kind: InodeKind::File,
            mode: 0o644,
            mtime_seconds: 1,
            mtime_nanoseconds: 2,
            nlink: 1,
            size: self.model.len() as u64,
            inherited_cutoff: self.base.fixture.bytes.len() as u64,
            born: 0,
            entries: 0,
            subdirs: 0,
        };
        let changes = Changes {
            inodes: vec![inode],
            write: write.map(|(offset, data)| PayloadWrite {
                serial: FILE,
                offset: offset as u64,
                data: Arc::from(data),
            }),
            claims: claims.map(Box::new),
            ..Changes::default()
        };
        let publication = self.db.apply(self.source, &changes).unwrap();
        self.revision = publication.revision();
        self.db.reply_attempted(publication).unwrap();
    }
    fn mint(&mut self) -> NonZeroU64 {
        self.next_token += 1;
        tok(self.next_token)
    }
    /// Writes `data` at `offset` and returns the pass's claims. Every byte a
    /// claim names is the committed byte it names: in the write, and outside
    /// it when the claim is under the revision before it, the one the overlay
    /// honours.
    fn write(&mut self, offset: usize, data: &[u8]) -> Option<WriteClaims> {
        let (claims, token) = match self.run.wants(&self.base.view, data.len()) {
            true => {
                let token = self.mint();
                match self.run.recognize(
                    &self.base.view,
                    FILE,
                    offset as u64,
                    data,
                    Some(token),
                    &mut self.work,
                ) {
                    Recognition::Decided(claims) => {
                        let carried = self.run.carries(token).then_some(token);
                        (claims, carried)
                    }
                    Recognition::NeedsBase => panic!("a client with a provider needs no base"),
                }
            }
            false => (None, None),
        };
        let end = offset + data.len();
        if self.model.len() < end {
            self.model.resize(end, 0);
        }
        self.model[offset..end].copy_from_slice(data);
        if let Some(claims) = &claims {
            let honoured = claims.after.is_none_or(|after| after == self.revision);
            let committed = &self.base.fixture.bytes;
            for range in &claims.ranges {
                let wrong = (range.offset..range.offset + range.length)
                    .filter(|at| honoured || (offset as u64..end as u64).contains(at))
                    .filter(|at| {
                        self.model.get(*at as usize).is_some_and(|byte| {
                            *byte != committed[(range.source_offset + at - range.offset) as usize]
                        })
                    })
                    .count();
                assert_eq!(
                    wrong, 0,
                    "{}: write [{offset}, {end}) claims {range:?} after {:?} over other bytes",
                    self.step, claims.after
                );
            }
        }
        self.publish(Some((offset, data)), claims.clone());
        if let Some(token) = token {
            self.run
                .published(offset as u64, end as u64, token, self.revision);
        }
        claims
    }
    /// Truncates or extends the file, as a size change does.
    fn resize(&mut self, size: usize) {
        self.model.resize(size, 0);
        self.publish(None, None);
    }
    /// `[from, to)` as a read of the Workspace composes it: local bytes, the
    /// committed bytes where the row inherits, and each reference range's.
    /// Also the bytes the overlay stores as its own.
    fn read(&self, from: usize, to: usize) -> (Vec<u8>, usize) {
        let committed = &self.base.fixture.bytes;
        let bit = |bits: &[u8], slot: usize| {
            bits.get(slot / 8)
                .is_some_and(|byte| byte & (1 << (slot % 8)) != 0)
        };
        let (mut bytes, mut stored) = (Vec::with_capacity(to - from), 0);
        for at in (from..to).step_by(READ_WINDOW) {
            let length = (to - at).min(READ_WINDOW);
            let Some(local) = self
                .db
                .source_read(self.source, FILE, at as u64, length as u32)
                .unwrap()
            else {
                bytes.extend_from_slice(&committed[at..at + length]);
                continue;
            };
            assert_eq!(local.size, self.model.len() as u64);
            let mut data = local.data;
            let mut own = vec![true; data.len()];
            for (slot, byte) in data.iter_mut().enumerate() {
                if bit(&local.inherited, slot) {
                    *byte = committed[local.offset as usize + slot];
                    own[slot] = false;
                }
            }
            for range in &local.references {
                for at in range.offset..range.offset + range.length {
                    let slot = (at - local.offset) as usize;
                    if bit(&local.referenced, slot) {
                        data[slot] = committed[(range.source_offset + at - range.offset) as usize];
                        own[slot] = false;
                    }
                }
            }
            stored += own.iter().filter(|own| **own).count();
            bytes.extend_from_slice(&data);
        }
        (bytes, stored)
    }
    /// The file reads `[from, to)` as written, clipped to its size.
    fn check(&self, from: usize, to: usize, what: &str) {
        let to = to.min(self.model.len());
        let from = from.min(to);
        let (bytes, _) = self.read(from, to);
        let expected = &self.model[from..to];
        if bytes != expected {
            let wrong: Vec<usize> = (0..bytes.len())
                .filter(|at| bytes[*at] != expected[*at])
                .map(|at| from + at)
                .collect();
            panic!(
                "{what}: [{from}, {to}) reads {} bytes other than written, from {} to {}",
                wrong.len(),
                wrong[0],
                wrong[wrong.len() - 1]
            );
        }
    }
}
impl Drop for Writer<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// #1637: a request that claims nothing carries a chunk whose beginning an
/// earlier request's claim ended at, over bytes this request changed. The
/// request that completes the chunk claims from the chunk's beginning, not
/// from the cell before it, and the changed bytes read back as written.
#[test]
fn a_carried_chunk_reaches_back_only_over_a_claim_of_the_request_that_carried_it() {
    carried_chunk(61, 97);
}

#[test]
fn seeded_chunk_boundary_overwrites() {
    carried_chunk(507, 508);
}

fn carried_chunk(seed: u64, replacement: u64) {
    let committed = noise(MIB, seed);
    let base = base(committed.clone());
    let bounds = bounds(&committed);
    // Chunk k begins at b, off a cell; p is the cell b lies in.
    let (b, length) = (2..bounds.len() - 2)
        .map(|k| (bounds[k], bounds[k + 1] - bounds[k]))
        .find(|&(b, length)| {
            let prefix = b % CELL_BYTES;
            prefix >= 1024 && prefix + length / 2 >= RECOGNIZE_BYTES && b > 64 * KIB
        })
        .expect("a chunk boundary off a cell");
    let (p, h) = (b - b % CELL_BYTES, length / 2);
    let mut writer = Writer::new(&base, &format!("carry-own-claim-{seed}"));
    // R1: the committed bytes [0, b), claimed up to b.
    let first = writer
        .write(0, &committed[..b])
        .expect("the unchanged bytes are claimed");
    let last = first.ranges.last().unwrap();
    assert_eq!(last.offset + last.length, b as u64, "{first:?}");
    // R2: new bytes over [p, b), then the first half of chunk k unchanged.
    // Nothing in it is a whole chunk; chunk k is carried.
    let new = noise(b - p, replacement);
    assert_ne!(new[..], committed[p..b]);
    let mut second = new.clone();
    second.extend_from_slice(&committed[b..b + h]);
    assert_eq!(writer.write(p, &second), None);
    let carried = writer.revision;
    // R3: the rest of chunk k and more committed bytes.
    let at = b + h;
    let third = writer
        .write(at, &committed[at..at + 64 * KIB])
        .expect("the carried chunk is completed");
    println!("RECOGNIZE #1637 b={b} p={p} chunk={length} R3 {third:?}");
    assert_eq!(third.ranges[0].offset, b as u64, "{third:?}");
    assert_eq!(third.after, Some(carried));
    assert_eq!(writer.read(p, b).0, new);
    writer.check(0, at + 64 * KIB, "#1637");
}

/// A program that moves a tail backward, with a one-byte write between two
/// of its requests. R2 keeps the end of the chunk it begins in; R3 changes
/// R2's first byte; R4 completes that chunk from below with R2's kept bytes,
/// and the overlay keeps R3's byte, since R4's claim names R2's revision.
/// R5 completes the chunk R4 begins in with R4's kept bytes and reaches past
/// R4's end no further than R4 wrote: R3's byte reads back as written.
#[test]
fn a_backward_join_reaches_no_further_than_the_request_it_joins() {
    let committed = noise(MIB, 61);
    let base = base(committed.clone());
    let bounds = bounds(&committed);
    // Chunk j begins at b, inside a cell; R2 begins one byte after b.
    let j = (3..bounds.len() - 4)
        .find(|&j| (1..CELL_BYTES - 1).contains(&(bounds[j] % CELL_BYTES)))
        .expect("a chunk boundary inside a cell");
    let b = bounds[j];
    let (r2, r4) = (b + 1, b + 1 - RECOGNIZE_BYTES);
    let mut writer = Writer::new(&base, "backward-join");
    // R2: unchanged bytes up to three chunks on; it keeps [r2, bounds[j + 1]).
    writer
        .write(r2, &committed[r2..bounds[j + 3]])
        .expect("the unchanged bytes are claimed");
    let kept = writer.revision;
    // R3: R2's first byte changes; one byte is not examined.
    assert_eq!(writer.write(r2, &[committed[r2] ^ 0xff]), None);
    // R4: unchanged [r4, r2) completes chunk j with R2's kept bytes.
    let fourth = writer
        .write(r4, &committed[r4..r2])
        .expect("chunk j is completed");
    assert_eq!(fourth.after, Some(kept), "{fourth:?}");
    let joined = writer.revision;
    // R5: unchanged bytes below R4 complete the chunk that ends at b.
    let fifth = writer
        .write(bounds[j - 2], &committed[bounds[j - 2]..r4])
        .expect("the chunk before b is completed");
    println!("RECOGNIZE backward join b={b} R4 {fourth:?} R5 {fifth:?}");
    assert_eq!(fifth.after, Some(joined), "{fifth:?}");
    let last = fifth.ranges.last().unwrap();
    assert!(last.offset + last.length <= r2 as u64, "{fifth:?}");
    assert_eq!(writer.read(r2, r2 + 1).0, [committed[r2] ^ 0xff]);
    writer.check(0, bounds[j + 3], "backward join");
}

/// A carried chunk completed after another publication to the file: the
/// claim names the carrying request's revision, which is no longer the
/// file's, so the overlay keeps the bytes before the request as they were
/// published since.
#[test]
fn a_claim_under_an_older_revision_keeps_the_bytes_published_since() {
    let committed = noise(MIB, 61);
    let base = base(committed.clone());
    let bounds = bounds(&committed);
    let k = (2..bounds.len() - 2)
        .find(|&k| bounds[k] % CELL_BYTES >= 1024 && bounds[k] > 64 * KIB)
        .expect("a chunk boundary off a cell");
    let (b, h) = (bounds[k], (bounds[k + 1] - bounds[k]) / 2);
    let mut writer = Writer::new(&base, "older-revision");
    // R1: unchanged [0, b + h), claimed up to b; chunk k is carried.
    writer
        .write(0, &committed[..b + h])
        .expect("the unchanged bytes are claimed");
    let carried = writer.revision;
    // One byte inside the carried part changes; it is not examined.
    let changed = b + h / 2;
    assert_eq!(writer.write(changed, &[committed[changed] ^ 0xff]), None);
    // R3 completes chunk k from R1's identity, under R1's revision.
    let at = b + h;
    let third = writer
        .write(at, &committed[at..at + 64 * KIB])
        .expect("the carried chunk is completed");
    assert_eq!(third.after, Some(carried), "{third:?}");
    assert!(third.ranges[0].offset < at as u64, "{third:?}");
    assert_eq!(
        writer.read(changed, changed + 1).0,
        [committed[changed] ^ 0xff]
    );
    writer.check(0, at + 64 * KIB, "older revision");
}

/// The unchanged bytes of a file written in order, in requests that end
/// inside chunks: each request completes the chunk the one before it
/// carried and reaches back to the cell that chunk begins in, over that
/// request's own claim. The overlay stores no byte of its own.
#[test]
fn an_unchanged_file_written_in_order_is_referenced_across_every_request() {
    let committed = noise(2 * MIB, 67);
    let base = base(committed.clone());
    let bounds = bounds(&committed);
    for request in [64 * KIB, 100_000, 128 * KIB] {
        let mut writer = Writer::new(&base, &format!("in-order-{request}"));
        let (mut reached, mut joints, mut claimed) = (0, 0, 0);
        for start in (0..committed.len()).step_by(request) {
            let data = &committed[start..committed.len().min(start + request)];
            let claims = writer
                .write(start, data)
                .expect("unchanged bytes are claimed");
            claimed += claims.ranges.iter().map(|range| range.length).sum::<u64>();
            if start > 0 && bounds.binary_search(&start).is_err() {
                joints += 1;
                reached += usize::from(claims.ranges[0].offset < start as u64);
            }
        }
        let (bytes, stored) = writer.read(0, committed.len());
        println!(
            "RECOGNIZE in order request={request} joints={joints} reached={reached} \
             claimed={claimed} stored={stored} {:?}",
            writer.work
        );
        assert!(bytes == committed);
        assert_eq!(reached, joints);
        assert_eq!(stored, 0);
    }
}

/// A fixed sequence of numbers for one seed.
struct Numbers(u64);
impl Numbers {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

/// Random writes to a chunked file, as programs make them. Each step writes
/// one span in requests, in order or from the end backward: unchanged bytes,
/// new ones, new ones up to a chunk boundary and unchanged after it, a few
/// bytes changed, another place's bytes, or bytes shorter than a chunk. A
/// span begins where the last one ended, shortly before the chunk boundary
/// it crossed, or anywhere; some steps change the size. After every request
/// the claims name the committed bytes, and the file reads back as written
/// around the request; after every step and at the end, all of it.
#[test]
fn random_writes_read_back_as_written() {
    let committed = noise(MIB, 71);
    let base = base(committed.clone());
    let bounds = bounds(&committed);
    let (mut work, mut requests) = (RecognizeWork::default(), 0);
    let (mut short, mut reversed, mut resized) = (0, 0, 0);
    for seed in 1..=3_u64 {
        let mut numbers = Numbers(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut writer = Writer::new(&base, &format!("random-{seed}"));
        let mut cursor = 0;
        for step in 0..32 {
            if numbers.below(20) == 0 {
                let size = committed.len() / 2 + numbers.below(committed.len() / 2);
                writer.resize(size);
                resized += 1;
                writer.check(0, size, &format!("seed {seed} step {step} size {size}"));
                continue;
            }
            // A span that begins shortly before the chunk boundary the last
            // one crossed rewrites, most often, new bytes up to it: the
            // bytes an earlier claim may end over.
            let back = numbers.below(2) == 0;
            let start = match back {
                true => {
                    let below = bounds.partition_point(|b| *b <= cursor).max(2) - 1;
                    bounds[below].saturating_sub(1 + numbers.below(2 * CELL_BYTES))
                }
                false if numbers.below(2) == 0 => cursor,
                false => numbers.below(committed.len()),
            }
            .min(committed.len() - RECOGNIZE_BYTES);
            let length = match numbers.below(10) {
                0 => 1 + numbers.below(RECOGNIZE_BYTES - 1),
                1..=3 => RECOGNIZE_BYTES + numbers.below(16 * KIB),
                _ => 16 * KIB + numbers.below(240 * KIB),
            }
            .min(committed.len() - start);
            let end = start + length;
            let kind = match back && numbers.below(5) < 3 {
                true => 9,
                false => numbers.below(20),
            };
            let span = match kind {
                0..=8 => committed[start..end].to_vec(),
                9..=12 => {
                    let boundary = bounds[bounds.partition_point(|b| *b <= start)];
                    let new = match boundary - start {
                        gap if gap <= 2 * CELL_BYTES => gap,
                        _ => 1 + numbers.below(2 * CELL_BYTES),
                    }
                    .min(length);
                    let mut span = noise(new, numbers.next());
                    span.extend_from_slice(&committed[start + new..end]);
                    span
                }
                13..=14 => {
                    let mut span = committed[start..end].to_vec();
                    for _ in 0..1 + numbers.below(3) {
                        span[numbers.below(length)] ^= 1 + numbers.below(255) as u8;
                    }
                    span
                }
                15..=17 => {
                    let from = (start + numbers.below(16 * KIB))
                        .saturating_sub(8 * KIB)
                        .min(committed.len() - length);
                    committed[from..from + length].to_vec()
                }
                _ => noise(length.min(32 * KIB), numbers.next()),
            };
            let end = start + span.len();
            // Requests: the whole span when it fits one, or pieces of about
            // one chunk or of 64 KiB.
            let piece = match numbers.below(5) {
                0 | 1 => WRITE_WINDOW,
                2 | 3 => RECOGNIZE_BYTES + numbers.below(32 * KIB),
                _ => 64 * KIB,
            };
            let mut pieces: Vec<(usize, usize)> = (start..end)
                .step_by(piece)
                .map(|at| (at, end.min(at + piece)))
                .collect();
            if numbers.below(6) == 0 {
                pieces.reverse();
                reversed += 1;
            }
            for (from, to) in pieces {
                let what = format!("seed {seed} step {step} request [{from}, {to})");
                writer.step.clone_from(&what);
                writer.write(from, &span[from - start..to - start]);
                requests += 1;
                short += usize::from(to - from < RECOGNIZE_BYTES);
                writer.check(
                    from.saturating_sub(RUN_BYTES + CELL_BYTES),
                    to + RUN_BYTES + CELL_BYTES,
                    &what,
                );
            }
            writer.check(0, writer.model.len(), &format!("seed {seed} step {step}"));
            cursor = match end + RECOGNIZE_BYTES > committed.len() {
                true => 0,
                false => end,
            };
        }
        writer.check(0, writer.model.len(), &format!("seed {seed} end"));
        work.add(&writer.work);
    }
    println!(
        "RECOGNIZE random requests={requests} short={short} reversed={reversed} \
         resized={resized} {work:?}"
    );
    assert!(short > 0 && reversed > 0 && resized > 0);
    assert!(
        work.claims > 0 && work.claimed_bytes > MIB as u64,
        "{work:?}"
    );
}

#[test]
fn exhausted_tokens_keep_whole_claims_but_never_carry_across_writes() {
    let committed = noise(512 * KIB, 61);
    let base = base(committed.clone());
    let bounds = bounds(&committed);
    let k = bounds.len() / 2;
    let (lo, hi) = (bounds[k], bounds[k + 1]);
    let split = (lo + hi) / 2;
    let last = tok(u64::MAX);

    for backward in [false, true] {
        let mut writer = Writer::new(&base, "gh-1727-exhausted");
        // Establish the in-place shift before the backward pass starts mid-chunk.
        writer.write(0, &committed[..64 * KIB]);
        let left = bounds[k - 1]..split;
        let right = split..bounds[k + 2];
        let (same, adjacent, changed) = if backward {
            (right, left, split..hi)
        } else {
            (left, right, lo..split)
        };
        let mut modified = committed[same.clone()].to_vec();
        for at in changed {
            modified[at - same.start] ^= 0xA5;
        }
        let recognize = |writer: &mut Writer<'_>, offset: usize, data: &[u8], token| {
            let Recognition::Decided(Some(claims)) = writer.run.recognize(
                &base.view,
                FILE,
                offset as u64,
                data,
                token,
                &mut writer.work,
            ) else {
                panic!("expected an intact whole chunk");
            };
            assert_eq!(claims.after, None);
            assert!(claims.ranges.iter().all(|r| r.offset >= offset as u64
                && r.offset + r.length <= (offset + data.len()) as u64));
            assert_eq!(writer.run.carries(last), token.is_some());
            assert!(!writer.run.carries(tok(1)));
            claims
        };
        let first = recognize(&mut writer, same.start, &modified, Some(last));
        let exhausted = recognize(&mut writer, same.start, &committed[same.clone()], None);
        assert_eq!(exhausted, first);

        // The last token's delayed publication cannot stamp the exhausted pass.
        writer.model[same.clone()].copy_from_slice(&modified);
        writer.publish(Some((same.start, &modified)), Some(first));
        writer
            .run
            .published(same.start as u64, same.end as u64, last, writer.revision);
        let data = &committed[adjacent.clone()];
        let next = recognize(&mut writer, adjacent.start, data, None);
        writer.publish(Some((adjacent.start, data)), Some(next));
        writer.check(bounds[k - 1], bounds[k + 2], "exhausted carry token");
    }
}

/// #1727: concurrent writes to the same `[0, end)` must not stamp W1's
/// publication revision onto W2's forward Carry chunk.
#[test]
fn concurrent_same_range_write_does_not_stamp_revision_onto_another_writes_carry() {
    let committed = noise(MIB, 61);
    let base = base(committed.clone());
    let bounds = bounds(&committed);
    let k = (2..bounds.len() - 2)
        .find(|&k| bounds[k] > 64 * KIB && (bounds[k + 1] - bounds[k]) >= 2 * CELL_BYTES)
        .expect("a chunk crossing window boundary");
    let b = bounds[k];
    let h = (bounds[k + 1] - b) / 2;
    let end = b + h;
    let mut writer = Writer::new(&base, "gh-1727-carry");
    let mut w1_data = committed[..end].to_vec();
    for byte in &mut w1_data[b..end] {
        *byte ^= 0xA5;
    }

    let t1 = writer.mint();
    let w1_claims =
        match writer
            .run
            .recognize(&base.view, FILE, 0, &w1_data, Some(t1), &mut writer.work)
        {
            Recognition::Decided(c) => c,
            Recognition::NeedsBase => panic!("provider present"),
        };
    // W1 matched whole chunks on [0, b) so it also carries chunk k under t1.
    assert!(writer.run.carries(t1));

    let t2 = writer.mint();
    let w2_claims = match writer.run.recognize(
        &base.view,
        FILE,
        0,
        &committed[..end],
        Some(t2),
        &mut writer.work,
    ) {
        Recognition::Decided(c) => c,
        Recognition::NeedsBase => panic!("provider present"),
    };
    assert!(writer.run.carries(t2));

    // W1 publishes modified bytes first; even a stale published(0, end, t1, rev)
    // must not stamp rev onto W2's Carry.
    writer.model[..end].copy_from_slice(&w1_data);
    writer.publish(Some((0, &w1_data)), w1_claims);
    writer.run.published(0, end as u64, t1, writer.revision);

    // W3 writes adjacent unchanged bytes [end, end + 64 KiB).
    let w3_end = end + 64 * KIB;
    let t3 = writer.mint();
    let w3_claims = match writer.run.recognize(
        &base.view,
        FILE,
        end as u64,
        &committed[end..w3_end],
        Some(t3),
        &mut writer.work,
    ) {
        Recognition::Decided(c) => c,
        Recognition::NeedsBase => panic!("provider present"),
    };
    assert_eq!(w3_claims.as_ref().and_then(|c| c.after), None);
    writer.model[end..w3_end].copy_from_slice(&committed[end..w3_end]);
    writer.publish(Some((end, &committed[end..w3_end])), w3_claims);
    assert_eq!(writer.read(b, end).0, w1_data[b..end]);
    writer.check(0, w3_end, "gh-1727 forward Carry");

    // Control: when W2 itself publishes with its own token, its Carry still completes.
    let t4 = writer.mint();
    let _ = writer.run.recognize(
        &base.view,
        FILE,
        0,
        &committed[..end],
        Some(t4),
        &mut writer.work,
    );
    assert!(writer.run.carries(t4));
    writer.model[..end].copy_from_slice(&committed[..end]);
    writer.publish(Some((0, &committed[..end])), w2_claims);
    let rev_w2 = writer.revision;
    writer.run.published(0, end as u64, t4, rev_w2);
    let t5 = writer.mint();
    let w5_claims = match writer.run.recognize(
        &base.view,
        FILE,
        end as u64,
        &committed[end..w3_end],
        Some(t5),
        &mut writer.work,
    ) {
        Recognition::Decided(Some(c)) => c,
        other => panic!("expected carried completion: {other:?}"),
    };
    assert_eq!(w5_claims.after, Some(rev_w2));
    assert!(w5_claims.ranges[0].offset < end as u64);
    writer.publish(Some((end, &committed[end..w3_end])), Some(w5_claims));
    writer.check(0, w3_end, "gh-1727 forward Carry control");
}

/// #1727: concurrent writes to the same `[r2, r2_end)` must not stamp W1's
/// publication revision onto W2's backward Back chunk.
#[test]
fn concurrent_same_range_write_does_not_stamp_revision_onto_another_writes_back() {
    let committed = noise(MIB, 61);
    let base = base(committed.clone());
    let bounds = bounds(&committed);
    let j = (3..bounds.len() - 4)
        .find(|&j| {
            (1..CELL_BYTES - 1).contains(&(bounds[j] % CELL_BYTES))
                && (bounds[j + 1] - bounds[j]) >= 2 * CELL_BYTES
        })
        .expect("a chunk boundary inside a cell");
    let b = bounds[j];
    let r2 = b + 1;
    let r2_end = bounds[j + 3];
    let r4 = r2 - RECOGNIZE_BYTES;
    let mut writer = Writer::new(&base, "gh-1727-back");
    let mut w1_data = committed[r2..r2_end].to_vec();
    for byte in &mut w1_data[..(bounds[j + 1] - r2)] {
        *byte ^= 0x5A;
    }

    let t1 = writer.mint();
    let w1_claims = match writer.run.recognize(
        &base.view,
        FILE,
        r2 as u64,
        &w1_data,
        Some(t1),
        &mut writer.work,
    ) {
        Recognition::Decided(c) => c,
        Recognition::NeedsBase => panic!("provider present"),
    };
    assert!(!writer.run.carries(t1));

    let t2 = writer.mint();
    let w2_claims = match writer.run.recognize(
        &base.view,
        FILE,
        r2 as u64,
        &committed[r2..r2_end],
        Some(t2),
        &mut writer.work,
    ) {
        Recognition::Decided(c) => c,
        Recognition::NeedsBase => panic!("provider present"),
    };
    assert!(writer.run.carries(t2));

    writer.model[r2..r2_end].copy_from_slice(&w1_data);
    writer.publish(Some((r2, &w1_data)), w1_claims);
    writer
        .run
        .published(r2 as u64, r2_end as u64, t1, writer.revision);

    let t3 = writer.mint();
    let w3_claims = match writer.run.recognize(
        &base.view,
        FILE,
        r4 as u64,
        &committed[r4..r2],
        Some(t3),
        &mut writer.work,
    ) {
        Recognition::Decided(c) => c,
        Recognition::NeedsBase => panic!("provider present"),
    };
    assert_eq!(w3_claims.as_ref().and_then(|c| c.after), None);
    writer.model[r4..r2].copy_from_slice(&committed[r4..r2]);
    writer.publish(Some((r4, &committed[r4..r2])), w3_claims);
    assert_eq!(
        writer.read(r2, bounds[j + 1]).0,
        w1_data[..(bounds[j + 1] - r2)]
    );
    writer.check(0, r2_end, "gh-1727 backward Back");

    // Control: W2 publishing with its own token still joins Back cleanly.
    let t4 = writer.mint();
    let _ = writer.run.recognize(
        &base.view,
        FILE,
        r2 as u64,
        &committed[r2..r2_end],
        Some(t4),
        &mut writer.work,
    );
    assert!(writer.run.carries(t4));
    writer.model[r2..r2_end].copy_from_slice(&committed[r2..r2_end]);
    writer.publish(Some((r2, &committed[r2..r2_end])), w2_claims);
    let rev_w2 = writer.revision;
    writer.run.published(r2 as u64, r2_end as u64, t4, rev_w2);
    let t5 = writer.mint();
    let w5_claims = match writer.run.recognize(
        &base.view,
        FILE,
        r4 as u64,
        &committed[r4..r2],
        Some(t5),
        &mut writer.work,
    ) {
        Recognition::Decided(Some(c)) => c,
        other => panic!("expected backward Back join: {other:?}"),
    };
    assert_eq!(w5_claims.after, Some(rev_w2));
    writer.publish(Some((r4, &committed[r4..r2])), Some(w5_claims));
    writer.check(0, r2_end, "gh-1727 backward Back control");
}

/// #1727: randomized concurrent in-flight writes (same-range races, out-of-order
/// recognize/publish/published completion, forward/backward adjacent chunks, and
/// short writes) never revert published bytes to base.
#[test]
fn random_interleaved_writes_never_corrupt_carried_chunks() {
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^ (z >> 31)
        }
        fn below(&mut self, bound: usize) -> usize {
            (self.next() % bound as u64) as usize
        }
    }
    struct InFlight {
        offset: usize,
        data: Vec<u8>,
        claims: Option<WriteClaims>,
        token: Option<NonZeroU64>,
        published_rev: Option<i64>,
    }
    fn spawn(writer: &mut Writer<'_>, offset: usize, data: Vec<u8>) -> InFlight {
        let (claims, token) = if writer.run.wants(&writer.base.view, data.len()) {
            let token = writer.mint();
            let claims = match writer.run.recognize(
                &writer.base.view,
                FILE,
                offset as u64,
                &data,
                Some(token),
                &mut writer.work,
            ) {
                Recognition::Decided(c) => c,
                Recognition::NeedsBase => panic!("provider present"),
            };
            let carried = writer.run.carries(token).then_some(token);
            (claims, carried)
        } else {
            (None, None)
        };
        InFlight {
            offset,
            data,
            claims,
            token,
            published_rev: None,
        }
    }

    fn finish(writer: &mut Writer<'_>, item: InFlight) {
        let off = item.offset;
        let end = off + item.data.len();
        let revision = item.published_rev.unwrap_or_else(|| {
            writer.model[off..end].copy_from_slice(&item.data);
            writer.publish(Some((off, &item.data)), item.claims);
            writer.revision
        });
        if let Some(token) = item.token {
            writer
                .run
                .published(off as u64, end as u64, token, revision);
        }
    }

    let committed = noise(MIB, 73);
    let base = base(committed.clone());
    let bounds = bounds(&committed);
    let crossings: Vec<_> = (2..bounds.len() - 2)
        .filter(|&k| bounds[k + 1] - bounds[k] > 4 * CELL_BYTES)
        .collect();
    let mut joined = 0usize;
    let mut same_range_races = 0usize;
    let mut total_claims = 0u64;

    for seed in 1_u64..=12 {
        let mut rng = Rng(seed.wrapping_mul(0x517c_c1b7_2722_0a95) | 1);
        let mut writer = Writer::new(&base, &format!("gh-1727-rand-{seed}"));
        let mut pending: Vec<InFlight> = Vec::new();
        let mut cursor = 0usize;

        for step in 0..40 {
            // Pick a window near chunk boundaries, often spawning a same-range pair.
            let k = 2 + rng.below(bounds.len() - 5);
            let b = bounds[k];
            let chunk_len = bounds[k + 1] - b;
            let (offset, len) = match rng.below(4) {
                0 => {
                    // Forward carry window ending mid-chunk
                    let start = b.saturating_sub(32 * KIB + rng.below(32 * KIB));
                    let end = (b + chunk_len / 2).min(committed.len());
                    (start, end.saturating_sub(start).max(RECOGNIZE_BYTES))
                }
                1 => {
                    // Adjacent continuation right after cursor
                    let start = cursor.min(committed.len() - RECOGNIZE_BYTES);
                    let len = (32 * KIB + rng.below(32 * KIB)).min(committed.len() - start);
                    (start, len)
                }
                2 => {
                    // Backward join window starting inside chunk k
                    let start = (b + 1 + rng.below(chunk_len.saturating_sub(2).max(1)))
                        .min(committed.len() - RECOGNIZE_BYTES);
                    let end = bounds[(k + 3).min(bounds.len() - 1)].min(committed.len());
                    let len = end
                        .saturating_sub(start)
                        .max(RECOGNIZE_BYTES)
                        .min(committed.len() - start);
                    (start, len)
                }
                _ => {
                    // Short write (< RECOGNIZE_BYTES)
                    let start = rng.below(committed.len() - 64);
                    (start, 1 + rng.below(63))
                }
            };
            let end = (offset + len).min(committed.len());
            let len = end - offset;

            let make_data = |rng: &mut Rng, force_base: bool| -> Vec<u8> {
                let mut data = committed[offset..end].to_vec();
                if !force_base && rng.below(2) == 0 {
                    let flip_from = rng.below(len);
                    let flip_len = (1 + rng.below(len - flip_from)).min(16 * KIB);
                    for byte in &mut data[flip_from..flip_from + flip_len] {
                        *byte ^= 0x3C;
                    }
                }
                data
            };

            let first_data = make_data(&mut rng, false);
            pending.push(spawn(&mut writer, offset, first_data));
            if len >= RECOGNIZE_BYTES && rng.below(2) == 0 {
                // Concurrent same-range base write racing with first write.
                let racing = make_data(&mut rng, true);
                pending.push(spawn(&mut writer, offset, racing));
                same_range_races += 1;
            }
            cursor = end;

            // Advance 1..=pending.len() random in-flight actions (apply or published).
            let actions = 1 + rng.below(pending.len());
            for _ in 0..actions {
                if pending.is_empty() {
                    break;
                }
                let idx = rng.below(pending.len());
                if pending[idx].published_rev.is_none() {
                    let off = pending[idx].offset;
                    let end = off + pending[idx].data.len();
                    let claims = pending[idx].claims.clone();
                    if claims.as_ref().and_then(|c| c.after).is_some() {
                        joined += 1;
                    }
                    writer.model[off..end].copy_from_slice(&pending[idx].data);
                    writer.publish(Some((off, &pending[idx].data)), claims);
                    pending[idx].published_rev = Some(writer.revision);
                    writer.check(
                        off.saturating_sub(RUN_BYTES + CELL_BYTES),
                        end + RUN_BYTES + CELL_BYTES,
                        &format!("seed {seed} step {step} apply [{off}, {end})"),
                    );
                    if pending[idx].token.is_none() {
                        pending.remove(idx);
                    }
                } else {
                    finish(&mut writer, pending.remove(idx));
                }
            }
        }
        for item in pending {
            finish(&mut writer, item);
        }
        writer.check(0, writer.model.len(), &format!("seed {seed} drained"));

        // Keep W2 pending until W3 has tried to claim across the split.
        // Leave at least one whole overlay cell on each side of the split.
        for backward in [false, true] {
            let k = crossings[rng.below(crossings.len())];
            let (lo, hi) = (bounds[k], bounds[k + 1]);
            let split = lo + 2 * CELL_BYTES + rng.below(hi - lo - 4 * CELL_BYTES);
            let left = bounds[k - 1]..split;
            let right = split..bounds[k + 2];
            let (same, adjacent, changed) = if backward {
                (right, left, split..hi)
            } else {
                (left, right, lo..split)
            };
            let mut modified = committed[same.clone()].to_vec();
            for at in changed {
                modified[at - same.start] ^= 0xA5;
            }
            let w1 = spawn(&mut writer, same.start, modified);
            let w2 = spawn(&mut writer, same.start, committed[same].to_vec());
            assert!(w1.token.is_some() && w2.token.is_some());
            finish(&mut writer, w1);
            let w3 = spawn(&mut writer, adjacent.start, committed[adjacent].to_vec());
            finish(&mut writer, w3);
            writer.check(
                bounds[k - 1],
                bounds[k + 2],
                &format!("seed {seed} backward={backward} split={split}"),
            );
            finish(&mut writer, w2);
        }
        writer.check(0, writer.model.len(), &format!("seed {seed} final"));
        total_claims += writer.work.claims;
    }
    println!(
        "RECOGNIZE concurrent random same_range_races={same_range_races} joined={joined} claims={total_claims}"
    );
    assert!(same_range_races > 0 && joined > 0 && total_claims > 0);
}
