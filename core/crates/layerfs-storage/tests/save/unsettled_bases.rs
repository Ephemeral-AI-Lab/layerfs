//! A captured Save selects objects against delta bases whose wave is still
//! in flight (`save/publish/unsettled.rs`). Another writer may store such a
//! base first, with a deeper chain: every record of this Save must still read
//! back within the reader's budgets, whichever publication loses. A record
//! noted on a base that lost is checked before it is sent and stored again
//! FULL where a reader would refuse it. Metadata pages and leaves:
//! `unsettled_pages.rs`.
//!
//! `…_is_not_built_on`, the tests of an index read late and the chunk test
//! fail without the note. The large and rewritten file cases show a file built
//! on a base that lost to a chain full of bytes, not of records, reads back: a
//! reader charges a file's bases, not the file. The others are controls that
//! pass as well. `backstop_alone.rs` runs the races again with every other
//! check of selection off.
use crate::overlapped_waves::{payloads, reads_back, Peered, Script, Step};
use crate::{metadata::MemoryMetadata, support};
use layerfs_content::{
    file::mapping::encode_chunk_object, AdvisoryPredecessors, FinalizedConsumer, FinalizedObject,
    ObjectId, ObjectRole,
};
use layerfs_storage::{
    policy::{StoragePolicy, READ_OBJECT_LIMIT},
    port::{PackPersistence, PersistenceError},
};
use layerfs_storage::{Save, Storage, StorageResult, WriteOutcome};
use std::{
    cell::Cell,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

/// The default policy's whole-file chain depth cap.
pub(crate) fn cap() -> usize {
    usize::from(StoragePolicy::default().whole_file_delta_max_depth())
}

/// Version `at` of one 8 KiB file: each differs from the one before it in
/// eight bytes.
pub(crate) fn version(at: usize) -> FinalizedObject {
    let mut bytes = support::noise(8 * 1024);
    for edit in 0..at {
        bytes[edit * 97 % 8000..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
    }
    let canonical = support::assembled_small_object(&bytes);
    FinalizedObject::new(ObjectRole::WholeFile, canonical).unwrap()
}

pub(crate) fn on(object: FinalizedObject, base: &FinalizedObject) -> FinalizedObject {
    object.with_predecessors(AdvisoryPredecessors::explicit(base.id()).unwrap())
}

/// Another writer's Saves, one per object.
pub(crate) fn other_stores(store: &Arc<MemoryMetadata>, objects: &[FinalizedObject]) {
    let other = Storage::new(store.clone()).unwrap();
    for object in objects {
        let save = other.begin_save().unwrap();
        save.accept(object.clone()).unwrap();
        save.finish().unwrap();
    }
}

/// `version(0)` to `version(depth)`, each on the one before it.
pub(crate) fn chain(depth: usize) -> Vec<FinalizedObject> {
    let mut objects = vec![version(0)];
    for at in 1..=depth {
        objects.push(on(version(at), &objects[at - 1]));
    }
    objects
}

/// `version(at)` at the depth cap, on a chain of its own.
fn deep(at: usize) -> Vec<FinalizedObject> {
    let tail = version(at);
    let mut objects: Vec<FinalizedObject> = Vec::new();
    for below in 0..cap() {
        let mut bytes = tail.canonical().to_vec();
        let end = bytes.len();
        for edit in below..cap() {
            bytes[end - 8 * (edit + 1)..][..8].copy_from_slice(&(at as u64 + 1).to_be_bytes());
        }
        let object = FinalizedObject::new(ObjectRole::WholeFile, bytes).unwrap();
        objects.push(match objects.last() {
            Some(last) => on(object, last),
            None => object,
        });
    }
    objects.push(on(tail, &objects[cap() - 1]));
    objects
}

/// Every object reads back from a fresh handle, some at a time.
pub(crate) fn all_read_back(store: &Arc<MemoryMetadata>, objects: &[FinalizedObject]) {
    for some in objects.chunks(100) {
        reads_back(store, some);
    }
}

/// How a race that runs with selection's own checks off may end.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Alone {
    /// The Save is refused, with these words.
    Refused(&'static str),
    /// The Save succeeds: the race ends as it does with the checks on.
    Passes,
    /// The Save succeeds: a record on a base that lost was stored again FULL.
    Restored,
    /// The Save succeeds, and stored nothing again: the base proposed waited
    /// unsealed in the packer, so it was none.
    Stored,
}
thread_local! {
    /// Set while this thread's Saves run without selection's checks (#1439).
    static ALONE: Cell<Option<Alone>> = const { Cell::new(None) };
    /// Set while all a Save made is stored between a choice and its check.
    static KEPT: Cell<bool> = const { Cell::new(false) };
}
/// Unwinds out of a race whose Save was refused as expected.
struct Ended;

/// Runs `race` with selection's checks off. Whatever its Save ends with,
/// every object the Store then has reads back.
pub(crate) fn backstop_alone(race: fn(), end: Alone) {
    ALONE.set(Some(end));
    let ended = std::panic::catch_unwind(race);
    ALONE.set(None);
    match (ended, end) {
        (Ok(()), Alone::Passes | Alone::Restored | Alone::Stored) => {}
        (Ok(()), Alone::Refused(_)) => panic!("no record was refused: the case was not reached"),
        (Err(panic), _) if panic.is::<Ended>() => {}
        (Err(panic), _) => std::panic::resume_unwind(panic),
    }
}

/// The same with each choice kept across a landing: everything the Save made
/// is stored, or lost, between the choice of a delta and its check.
pub(crate) fn kept_across_a_landing(race: fn(), end: Alone) {
    KEPT.set(true);
    let ended = std::panic::catch_unwind(|| backstop_alone(race, end));
    KEPT.set(false);
    ended.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

/// The storage of the Save under test.
fn under_test(handle: Arc<dyn PackPersistence>) -> Storage {
    let storage = Storage::new(handle).unwrap();
    storage.set_save_settles(ALONE.get().is_none());
    storage.set_lands_late(u32::from(KEPT.get()));
    storage
}

/// The outcome of the Save of `objects` on `storage`. One refused as
/// expected left nothing unreadable, and made again it succeeds.
fn outcome_of(
    store: &Arc<MemoryMetadata>,
    storage: &Storage,
    objects: &[FinalizedObject],
    ended: StorageResult<WriteOutcome>,
) -> WriteOutcome {
    let error = match (ended, ALONE.get()) {
        (Ok(outcome), alone) => {
            let again = unsettled(storage)[2];
            match alone {
                Some(Alone::Restored) => assert!(again > 0, "nothing was stored again"),
                Some(Alone::Stored) => {
                    assert_eq!(again, 0, "stored again");
                    let absent = outcome.delta.absent_candidates;
                    assert!(absent > 0, "no base that waits unsealed was proposed");
                }
                _ => {}
            }
            return outcome;
        }
        (Err(error), None | Some(Alone::Passes | Alone::Restored | Alone::Stored)) => {
            panic!("the Save failed: {error:?}")
        }
        (Err(error), Some(Alone::Refused(words))) => {
            assert!(
                error.to_string().contains(words),
                "refused for another reason: {error:?}"
            );
            error
        }
    };
    let stored: Vec<_> = {
        let state = store.state.lock().unwrap();
        let has = |object: &&FinalizedObject| state.objects.contains_key(&object.id());
        objects.iter().filter(has).cloned().collect()
    };
    eprintln!("ALONE {error:?}, {} objects stored", stored.len());
    all_read_back(store, &stored);
    // The same objects again, on the same handle: now each base is stored.
    let save = storage.begin_save().unwrap();
    for object in objects {
        save.accept(object.clone()).unwrap();
    }
    save.finish().unwrap();
    all_read_back(store, objects);
    std::panic::resume_unwind(Box::new(Ended))
}

/// Each object the Save did not insert was one it made and sent, which lost:
/// none was found stored before the Save handled it, so the race took place.
fn all_lost(script: &Script, outcome: &WriteOutcome) {
    let lost = script.lost.lock().unwrap().len() as u64;
    assert_eq!(outcome.reused, lost, "found stored, not lost in a race");
}

/// This thread, for [`sleeps`]. Linux only.
fn this_thread() -> Option<PathBuf> {
    let thread = std::fs::read_link("/proc/thread-self").ok()?;
    Some(PathBuf::from("/proc").join(thread).join("stat"))
}

/// Whether `thread` waits for something: not merely for its turn to run.
/// Always, where that cannot be asked.
fn sleeps(thread: &Option<PathBuf>) -> bool {
    let Some(stat) = thread else { return true };
    let state = |stat: String| stat.rsplit_once(')')?.1.trim_start().chars().next();
    std::fs::read_to_string(stat).ok().and_then(state) == Some('S')
}

/// Opens the gate once the case is reached: the Save, on the calling thread,
/// sent three waves, or was handed more than `before` objects and then slept,
/// taking no more, for a while: it waits for the wave. A Save that does
/// neither fails the test.
fn release_when_reached(
    script: &Arc<Script>,
    handed: &Arc<AtomicUsize>,
    before: usize,
) -> thread::JoinHandle<()> {
    let (script, handed, saving) = (script.clone(), handed.clone(), this_thread());
    thread::spawn(move || {
        let started = Instant::now();
        let (mut last, mut since) = (0, Instant::now());
        while !script.is_open() {
            thread::sleep(Duration::from_millis(1));
            let now = handed.load(Ordering::SeqCst);
            if now != last || now <= before || !sleeps(&saving) {
                (last, since) = (now, Instant::now());
            }
            let sent = script.sent.load(Ordering::SeqCst);
            // On Linux the caller must also have slept throughout this
            // interval. Keep the conservative fallback without that signal.
            let quiet_ms = if saving.is_some() { 100 } else { 300 };
            if sent >= 3 || since.elapsed() > Duration::from_millis(quiet_ms) {
                script.open();
                break;
            }
            if started.elapsed() > Duration::from_secs(20) {
                script.open();
                panic!("the case was not reached: {now} objects handed over, {sent} waves sent");
            }
        }
    })
}

/// One captured Save of `first`, `late` and unlike files; its outcome.
/// `reused` counts the objects another writer stored first.
///
/// Another writer stores `theirs` while the Save's first wave is in flight,
/// before it registers. Only then is `late` handed over, and the wave stays
/// in flight until the Save sent two more, so it selected `late` without
/// waiting, or until it stops taking objects, so it waits for this wave.
pub(crate) fn first_wave_loses(
    store: &Arc<MemoryMetadata>,
    theirs: Vec<FinalizedObject>,
    first: &[FinalizedObject],
    late: &[FinalizedObject],
) -> WriteOutcome {
    noted_as_first_wave_loses(store, theirs, first, late).0
}

fn unsettled(storage: &Storage) -> [u64; 3] {
    storage.save_work().recent[0].selection.index.unsettled
}

/// [`first_wave_loses`], with what the Save noted of bases in flight: the
/// records noted, those whose base lost, and those stored again FULL.
pub(crate) fn noted_as_first_wave_loses(
    store: &Arc<MemoryMetadata>,
    theirs: Vec<FinalizedObject>,
    first: &[FinalizedObject],
    late: &[FinalizedObject],
) -> (WriteOutcome, [u64; 3]) {
    let more = payloads(160, 200);
    first_wave_loses_before(store, theirs, first, late, &more, &|save| save.finish())
}

/// How a Save ends once it was handed everything.
pub(crate) type End<'e> = &'e dyn for<'a> Fn(Save<'a>) -> StorageResult<WriteOutcome>;

/// The same with `more` as the unlike files after `late`, ended by `end`.
pub(crate) fn first_wave_loses_before(
    store: &Arc<MemoryMetadata>,
    theirs: Vec<FinalizedObject>,
    first: &[FinalizedObject],
    late: &[FinalizedObject],
    more: &[FinalizedObject],
    end: End<'_>,
) -> (WriteOutcome, [u64; 3]) {
    let (handle, script) = Peered::new(store.clone());
    let storage = under_test(handle);
    let (gate, other) = (script.clone(), store.clone());
    script
        .steps
        .lock()
        .unwrap()
        .push_back(Step::Other(Box::new(move || {
            other_stores(&other, &theirs);
            gate.wait();
        })));
    let handed = Arc::new(AtomicUsize::new(0));
    // The Save may wait for the wave before it was handed all of `first`.
    let before = if late.is_empty() { 0 } else { first.len() };
    let release = release_when_reached(&script, &handed, before);
    let objects = [first, late, more].concat();
    let ended = saved_by(&storage, &script, &objects, end, |at| {
        let started = Instant::now();
        while at == first.len() && !script.waiting.load(Ordering::SeqCst) {
            assert!(
                started.elapsed() < Duration::from_secs(8),
                "no wave was sent"
            );
            thread::sleep(Duration::from_millis(1));
        }
        handed.store(at + 1, Ordering::SeqCst);
    });
    release.join().unwrap();
    assert!(
        !script.timed_out(),
        "the wave was released by an event: {} handed over, {} waves sent",
        handed.load(Ordering::SeqCst),
        script.sent.load(Ordering::SeqCst),
    );
    let outcome = outcome_of(store, &storage, &objects, ended);
    all_lost(&script, &outcome);
    (outcome, unsettled(&storage))
}

/// One captured Save of `objects`, `before` called with the place of each
/// just before it is handed over. A Save that fails opens the gate, which
/// its own waves in flight may wait at.
pub(crate) fn saved(
    storage: &Storage,
    script: &Script,
    objects: &[FinalizedObject],
    before: impl Fn(usize),
) -> StorageResult<WriteOutcome> {
    saved_by(storage, script, objects, &|save| save.finish(), before)
}

fn saved_by(
    storage: &Storage,
    script: &Script,
    objects: &[FinalizedObject],
    end: End<'_>,
    before: impl Fn(usize),
) -> StorageResult<WriteOutcome> {
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    for (at, object) in objects.iter().enumerate() {
        before(at);
        if sink.accept(object.clone()).is_err() {
            script.open();
            return Err(save.take_failure().expect("the failure of the Save"));
        }
    }
    end(save)
}

pub(crate) fn empty() -> Arc<MemoryMetadata> {
    let store = Arc::new(MemoryMetadata::default());
    store.state.lock().unwrap().policy = StoragePolicy::default();
    store
}

/// This Save stores `version(depth)` FULL in its first wave and its edit in
/// the second, declared on it, while another writer wins the base at chain
/// depth `depth`.
fn a_declared_base_loses_at(depth: usize) -> [u64; 3] {
    let store = empty();
    let mut first = vec![version(depth)];
    first.extend(payloads(40, 0));
    let late = [on(version(depth + 1), &first[0])];
    let (outcome, noted) = noted_as_first_wave_loses(&store, chain(depth), &first, &late);
    assert_eq!(outcome.reused, 1, "the base lost, and nothing else");
    all_read_back(&store, &first);
    all_read_back(&store, &late);
    noted
}

#[test]
pub(crate) fn a_declared_base_in_flight_that_loses_to_a_full_chain_is_not_built_on() {
    assert_eq!(a_declared_base_loses_at(cap()), [1, 1, 1]);
}

/// Files of 120 KiB: four of them are all the bytes one chain may rebuild,
/// far below the depth cap.
fn large(at: usize) -> FinalizedObject {
    whole(&large_bytes(at))
}

fn large_bytes(at: usize) -> Vec<u8> {
    // Backwards, unlike every file of `payloads`.
    let mut bytes: Vec<u8> = support::noise(120 * 1024).into_iter().rev().collect();
    for edit in 0..at {
        bytes[edit * 97..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
    }
    bytes
}

fn whole(bytes: &[u8]) -> FinalizedObject {
    let canonical = support::assembled_small_object(bytes);
    FinalizedObject::new(ObjectRole::WholeFile, canonical).unwrap()
}

/// A file of this Save is in flight, on a base that lost to a chain with as
/// many bytes as one may have. Another writer stored the same file on a short
/// chain, and a version on it, which a file of this Save is then made on: that
/// walk passes through the other writer's record. The next file is declared
/// on this Save's own, and must be judged by the chain of that one.
#[test]
fn a_walk_through_the_other_writers_record_says_nothing_about_this_saves() {
    let store = empty();
    let mut theirs = vec![large(0)];
    // The last but one is at 4 records; the next, at one too many, is made on
    // the root, and one more on that.
    for at in 1..=5 {
        theirs.push(on(large(at), &theirs[at - 1]));
    }
    let mut objects = vec![large(3)];
    objects.extend(payloads(40, 0));
    objects.push(on(large(4), &large(3)));
    objects.extend(payloads(120, 40));
    objects.push(on(large(6), &large(5)));
    objects.push(on(large(7), &large(4)));
    objects.extend(payloads(120, 200));
    let outcome = a_later_wave_loses_too(&store, theirs, &objects);
    assert_eq!(outcome.reused, 2, "the base lost, and the file on it");
    all_read_back(&store, &objects);
}

/// Small objects of an earlier Save, enough to push every location kept
/// before them out of a Save's cache.
fn crowd() -> Vec<FinalizedObject> {
    let small = |nth: usize| unlike_chunk(&[&nth.to_le_bytes()[..], b"crowd"].concat());
    (0..3 * READ_OBJECT_LIMIT).map(small).collect()
}

/// This Save has a file on a base in flight, and another writer stores both:
/// the base at the end of a chain with as many bytes as one may have, the file
/// itself on a short one, and one more on it. This Save meets that record
/// while its own waits in the packer, on a walk that does not see the packer:
/// it reads a winner whose chain passes there, or, with `reads`, a stored
/// object. Two files are then declared on this Save's own record, in flight
/// now, the second once no location met before is kept any more. Both must be
/// judged by the chain of this Save's own.
fn a_file_waits_while_the_other_writers_is_met(reads: bool) {
    let store = empty();
    let crowd = crowd();
    {
        let earlier = Storage::new(store.clone()).unwrap();
        let save = earlier.begin_save().unwrap();
        for object in &crowd {
            save.accept(object.clone()).unwrap();
        }
        save.finish().unwrap();
    }
    let mut theirs = vec![large(0)];
    // The last is one too many on the one before, and is made on the root.
    for at in 1..=4 {
        theirs.push(on(large(at), &theirs[at - 1]));
    }
    // Most of it is new, unlike every other file: no index proposes a base.
    let mut part = large_bytes(4);
    let new = support::noise(115 * 1024).into_iter().map(|byte| !byte);
    part.splice(..115 * 1024, new);
    let part = whole(&part);
    theirs.push(on(part.clone(), &large(4)));

    let (handle, script) = Peered::new(store.clone());
    let storage = under_test(handle);
    let (gate, other, stores) = (script.clone(), store.clone(), theirs.clone());
    let wins = Box::new(move || {
        gate.wait();
        other_stores(&other, &stores);
    });
    script.steps.lock().unwrap().push_back(Step::Other(wins));
    // The files fill a pack, which the first wave carries; the chunks fill
    // waves and leave the pack of files open.
    let mut objects = vec![large(3)];
    if !reads {
        objects.push(part.clone());
    }
    objects.extend(payloads(12, 0));
    objects.extend(unlike_chunks(0, 140));
    objects.push(on(large(4), &large(3)));
    objects.extend(unlike_chunks(140, 140));
    let waits = objects.len();
    objects.extend(payloads(12, 12));
    objects.extend(unlike_chunks(280, 140));
    objects.push(on(large(7), &large(4)));
    objects.extend(crowd.iter().cloned());
    objects.push(on(large(8), &large(4)));
    objects.extend(payloads(40, 24));

    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    for (at, object) in objects.iter().enumerate() {
        if at == waits {
            script.open();
            let started = Instant::now();
            while !store.state.lock().unwrap().objects.contains_key(&part.id()) {
                assert!(started.elapsed() < Duration::from_secs(8), "not stored");
                thread::sleep(Duration::from_millis(1));
            }
            if reads {
                let read = save.read_objects(&[part.id(), crowd[0].id()]).unwrap();
                assert_eq!(read[0], part.canonical());
            }
        }
        if sink.accept(object.clone()).is_err() {
            panic!("the Save failed: {:?}", save.take_failure());
        }
    }
    let outcome = save.finish().unwrap();
    assert!(!script.timed_out(), "the wave was released by an event");
    let base = |object: FinalizedObject| store.state.lock().unwrap().objects[&object.id()].base;
    assert_eq!(base(large(3)), Some(large(2).id()), "the long chain");
    assert_eq!(base(large(4)), Some(large(0).id()), "the short chain");
    assert_eq!(base(part), Some(large(4).id()), "through the short chain");
    let lost = if reads { 2 } else { 3 };
    assert_eq!(outcome.reused, (crowd.len() + lost) as u64);
    assert_eq!(unsettled(&storage), [1, 1, 0], "the file, checked and kept");
    // This Save's own chain has no room for one more: both are on its root.
    for at in [7, 8] {
        assert_eq!(base(large(at)), Some(large(0).id()), "file {at}");
    }
    all_read_back(&store, &objects);
}

#[test]
fn a_winners_chain_through_a_file_not_sent_yet_says_nothing_about_that_file() {
    a_file_waits_while_the_other_writers_is_met(false);
}

#[test]
fn a_stored_chain_read_through_a_file_not_sent_yet_says_nothing_about_that_file() {
    a_file_waits_while_the_other_writers_is_met(true);
}

/// The same size, 100 KiB of it new in each version: two records of them are
/// all the encoded bytes one chain may read.
fn rewritten(at: usize) -> FinalizedObject {
    let mut bytes = support::noise_at(120 * 1024 * (at + 1), 120 * 1024);
    bytes[100 * 1024..].copy_from_slice(&support::noise(20 * 1024));
    bytes.reverse();
    let canonical = support::assembled_small_object(&bytes);
    FinalizedObject::new(ObjectRole::WholeFile, canonical).unwrap()
}

/// Pass without the wait too: a reader charges a file's bases only. What they
/// show is that both files built on such a base read back.
fn a_declared_base_loses_to_a_large_chain(file: fn(usize) -> FinalizedObject, depth: usize) {
    let store = empty();
    let mut theirs = vec![file(0)];
    for at in 1..=depth {
        theirs.push(on(file(at), &theirs[at - 1]));
    }
    let mut first = vec![file(depth)];
    first.extend(payloads(40, 0));
    // Two: a reader charges a file's bases, not the file.
    let next = on(file(depth + 1), &first[0]);
    let late = [next.clone(), on(file(depth + 2), &next)];
    let outcome = first_wave_loses(&store, theirs, &first, &late);
    assert_eq!(outcome.reused, 1, "the base lost, and nothing else");
    all_read_back(&store, &first);
    all_read_back(&store, &late);
}

#[test]
pub(crate) fn a_large_file_is_not_built_on_one_in_flight_that_loses_to_a_chain_full_of_bytes() {
    a_declared_base_loses_to_a_large_chain(large, 3);
}

#[test]
pub(crate) fn a_rewritten_file_is_not_built_on_one_in_flight_that_loses_to_a_chain_full_of_bytes() {
    a_declared_base_loses_to_a_large_chain(rewritten, 1);
}

/// Control, below the cap: the winner's chain has room for one more.
#[test]
fn a_declared_base_in_flight_that_loses_within_the_budgets_is_kept() {
    assert_eq!(a_declared_base_loses_at(cap() - 1), [1, 1, 0]);
}

/// The ring proposes an unpublished FULL file for each similar one of the
/// wave: they are held, their base is sent, and they are placed while it is
/// in flight.
#[test]
fn held_files_whose_base_loses_to_a_full_chain_read_back() {
    let store = empty();
    let mut first = vec![version(cap())];
    first.extend((1..=5).map(|more| version(cap() + more)));
    first.extend(payloads(40, 0));
    let (_, noted) = noted_as_first_wave_loses(&store, chain(cap()), &first, &[]);
    assert_eq!(noted, [5, 5, 5]);
    all_read_back(&store, &first);
}

#[test]
fn with_one_writer_no_base_is_lost_and_no_wave_waits_to_place_a_held_file() {
    let store = empty();
    let mut first: Vec<_> = (0..6).map(version).collect();
    first.extend(payloads(40, 0));
    let (_, noted) = noted_as_first_wave_loses(&store, Vec::new(), &first, &[]);
    assert_eq!(noted, [5, 0, 0]);
    all_read_back(&store, &first);
}

/// `version` of one 16 KiB chunk.
pub(crate) fn chunk(at: usize) -> FinalizedObject {
    let mut bytes = support::noise(16 * 1024);
    for edit in 0..at {
        bytes[edit * 197..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
    }
    unlike_chunk(&bytes)
}

fn unlike_chunk(bytes: &[u8]) -> FinalizedObject {
    FinalizedObject::new(ObjectRole::Chunk, encode_chunk_object(bytes).unwrap()).unwrap()
}

/// A chunk's declared base, in flight, loses to a chain at the chunk cap.
#[test]
pub(crate) fn a_chunk_is_not_built_on_a_chunk_in_flight_that_loses_to_a_full_chain() {
    let cap = usize::from(StoragePolicy::default().chunk_delta_max_depth());
    let store = empty();
    let mut theirs = vec![chunk(0)];
    for at in 1..=cap {
        theirs.push(on(chunk(at), &theirs[at - 1]));
    }
    // Enough chunks to fill a pack, which the first wave carries.
    let mut first = vec![chunk(cap)];
    let bytes = support::noise(33 * 32 * 1024);
    first.extend(bytes.chunks_exact(32 * 1024).skip(1).map(unlike_chunk));
    first.extend(payloads(40, 0));
    let late = [on(chunk(cap + 1), &first[0])];
    let (outcome, noted) = noted_as_first_wave_loses(&store, theirs, &first, &late);
    assert_eq!(outcome.reused, 1, "the base lost, and nothing else");
    assert_eq!(noted, [1, 1, 1], "stored again whole");
    all_read_back(&store, &first);
    all_read_back(&store, &late);
}

/// Chunks under a cap of 4: this Save's own whole chunk is
/// in flight, and another writer stores it at depth 3 with one more on it, at
/// the cap. The Save's next chunk is declared on that one, whose cost is the
/// cap only once the wave has lost.
#[test]
pub(crate) fn a_chunk_is_not_built_on_one_whose_base_in_flight_loses() {
    let store = empty();
    store.state.lock().unwrap().policy = StoragePolicy::new(1, 131_072, 16, 4);
    let theirs = chunk_chain(4);
    let mut first = vec![chunk(3)];
    first.extend(unlike_chunks(0, 32));
    first.extend(payloads(40, 0));
    let late = [on(chunk(5), &theirs[4])];
    let outcome = first_wave_loses(&store, theirs, &first, &late);
    assert_eq!(outcome.reused, 1, "the base lost, and nothing else");
    all_read_back(&store, &first);
    all_read_back(&store, &late);
}

/// Control: whichever publication another writer's chain lands before, whatever part
/// of it this Save already sent, selected or holds, everything reads back.
#[test]
fn a_chain_stored_before_any_publication_leaves_every_object_readable() {
    // First, next, middle and last scripted arrival. Load visits all twelve.
    chain_before_publication([0, 1, 5, 11]);
}

pub(crate) fn chain_before_publication(turns: impl IntoIterator<Item = usize>) {
    let mut lost = 0;
    let mut noted = [0; 3];
    // Four families of similar files spread over the waves, half of them
    // declaring the file one round before, between unlike files.
    let filler = payloads(300, 0);
    let mut objects: Vec<FinalizedObject> = Vec::new();
    let mut last: Option<FinalizedObject> = None;
    for (round, unlike) in filler.chunks(10).enumerate() {
        let mut similar = version(round);
        if let Some(last) = last.as_ref().filter(|_| round % 2 == 1) {
            similar = on(similar, last);
        }
        last = Some(similar.clone());
        objects.push(similar);
        objects.extend_from_slice(unlike);
    }
    let theirs: Arc<Vec<_>> = Arc::new((0..30).map(deep).collect());
    for turn in turns {
        let store = empty();
        let (handle, script) = Peered::new(store.clone());
        let storage = Storage::new(handle).unwrap();
        let steps = (0..64).map(|at| match at == turn {
            true => {
                let (other, theirs) = (store.clone(), theirs.clone());
                Step::Other(Box::new(move || {
                    theirs.iter().for_each(|chain| other_stores(&other, chain));
                }))
            }
            false => Step::Slow(Duration::from_millis(3)),
        });
        script.steps.lock().unwrap().extend(steps);
        let save = storage.begin_save().unwrap();
        let mut sink = save.captured_sink();
        for object in &objects {
            sink.accept(object.clone()).unwrap();
        }
        save.finish().unwrap();
        lost += script.lost.lock().unwrap().len();
        for (sum, more) in noted.iter_mut().zip(unsettled(&storage)) {
            *sum += more;
        }
        assert!(script.broken.lock().unwrap().is_empty(), "turn {turn}");
        all_read_back(&store, &objects);
    }
    assert!(lost > 0, "some turn lost an object to the other writer");
    assert!(noted.iter().all(|count| *count > 0), "fixture: {noted:?}");
}

/// The same at the root: another writer stores this Save's own chunk whole,
/// and a chain on it up to the cap. The next chunk is declared on the last of
/// those, which is stored and has no room, so the record is made on the root:
/// the one object of that chain this Save still has to land. It is noted.
#[test]
pub(crate) fn a_chunk_rebased_onto_a_root_in_flight_that_loses_is_noted_and_kept() {
    let store = empty();
    store.state.lock().unwrap().policy = StoragePolicy::new(1, 131_072, 16, 4);
    let theirs = chunk_chain(4);
    let mut first = vec![chunk(0)];
    first.extend(unlike_chunks(0, 32));
    first.extend(payloads(40, 0));
    let late = [on(chunk(5), &theirs[4])];
    let (outcome, noted) = noted_as_first_wave_loses(&store, theirs, &first, &late);
    assert_eq!(outcome.reused, 1, "the root lost, and nothing else");
    assert_eq!(noted, [1, 1, 0], "read on the winner, and kept");
    assert_eq!(base_of(&store, &late[0]), Some(first[0].id()), "re-based");
    all_read_back(&store, &first);
    all_read_back(&store, &late);
}

/// The same with whole files, at their cap.
#[test]
pub(crate) fn a_file_rebased_onto_a_root_in_flight_that_loses_is_noted_and_kept() {
    let store = empty();
    let theirs = chain(cap());
    let mut first = vec![version(0)];
    first.extend(payloads(40, 0));
    let late = [on(version(cap() + 1), &theirs[cap()])];
    let (outcome, noted) = noted_as_first_wave_loses(&store, theirs, &first, &late);
    assert_eq!(outcome.reused, 1, "the root lost, and nothing else");
    assert_eq!(noted, [1, 1, 0], "read on the winner, and kept");
    assert_eq!(base_of(&store, &late[0]), Some(first[0].id()), "re-based");
    all_read_back(&store, &first);
    all_read_back(&store, &late);
}

/// The object `object`'s stored record was made on.
fn base_of(store: &Arc<MemoryMetadata>, object: &FinalizedObject) -> Option<ObjectId> {
    store.state.lock().unwrap().objects[&object.id()].base
}

/// Another writer can win an object this Save has not even sent: the first
/// file waits in its open pack, on its stored base at depth one, while the
/// other writer stores it and versions after it up to `last` at the depth
/// cap. Only then does this Save read the similarity index (chunks never ask
/// it), which proposes one of them for a new file. No wave is in flight here:
/// this is the plain, one-connection path.
fn a_late_read_index_proposes(edited: usize, last: usize) {
    let store = empty();
    other_stores(&store, &[version(0)]);
    let first = on(version(edited), &version(0));
    let theirs: Vec<_> = (1..=last).map(version).collect();
    a_late_read_index_proposes_one_of(&store, first, &theirs, version(last + 1));
}

/// The same for any `first` file that stays unsent, another writer's
/// `theirs`, `first` among them, and the new file `late`.
fn a_late_read_index_proposes_one_of(
    store: &Arc<MemoryMetadata>,
    first: FinalizedObject,
    theirs: &[FinalizedObject],
    late: FinalizedObject,
) {
    let mut objects = vec![first];
    objects.extend((0..400_u32).map(|nth| {
        let mut bytes = support::noise(32 * 1024);
        bytes[..4].copy_from_slice(&nth.to_le_bytes());
        let canonical = encode_chunk_object(&bytes).unwrap();
        FinalizedObject::new(ObjectRole::Chunk, canonical).unwrap()
    }));
    let (handle, script) = Peered::alone(store.clone());
    let storage = under_test(handle);
    let save = storage.begin_save().unwrap();
    for object in &objects {
        save.accept(object.clone()).unwrap();
    }
    for object in theirs {
        other_stores(store, std::slice::from_ref(object));
    }
    objects.push(late.clone());
    let accepted = save.accept(late);
    let ended = accepted.and_then(|_| save.finish());
    let outcome = outcome_of(store, &storage, &objects, ended);
    all_lost(&script, &outcome);
    assert_eq!(outcome.reused, 1, "the first file lost, and nothing else");
    all_read_back(store, &objects);
}

/// The first file is the root of the other writer's chain: whole there, and
/// in this Save an unsent delta, since a file this Save stores whole has the
/// index read at once. Its base shares no window of the signature with it, so
/// the other writer finds none. The file the index proposes has no room, and
/// that root, which waits in this Save's open pack, is no base: the new file
/// is stored whole, and nothing is refused (`unsettled_roots.rs`).
#[test]
pub(crate) fn an_index_read_late_proposes_a_file_whose_root_is_not_sent_yet() {
    let store = empty();
    store.state.lock().unwrap().policy = StoragePolicy::new(1, 131_072, 4, 4);
    let whole = |bytes: &[u8]| {
        let canonical = support::assembled_small_object(bytes);
        FinalizedObject::new(ObjectRole::WholeFile, canonical).unwrap()
    };
    let noise = support::noise(8 * 1024);
    let base = whole(&noise);
    let file = |at: usize| {
        let mut bytes = noise.clone();
        bytes.iter_mut().step_by(12).for_each(|byte| *byte ^= 0xff);
        for edit in 0..at {
            bytes[edit * 997..][..8].copy_from_slice(&(edit as u64 + 1).to_le_bytes());
        }
        whole(&bytes)
    };
    other_stores(&store, std::slice::from_ref(&base));
    let theirs: Vec<_> = (0..=4).map(file).collect();
    let first = on(file(0), &base);
    a_late_read_index_proposes_one_of(&store, first, &theirs, file(5));
    assert_eq!(base_of(&store, &file(0)), None, "fixture: not a root");
    assert_eq!(base_of(&store, &file(4)), Some(file(3).id()), "fixture");
    assert_eq!(base_of(&store, &file(5)), None, "stored whole");
}

#[test]
pub(crate) fn an_index_read_late_proposes_a_file_not_sent_yet() {
    a_late_read_index_proposes(cap(), cap());
}

#[test]
pub(crate) fn an_index_read_late_proposes_a_file_whose_chain_passes_through_one_not_sent_yet() {
    a_late_read_index_proposes(cap() - 1, cap());
}

/// One captured Save of `first`, `late` and unlike files, whose first wave
/// commits only once the Save sent two more, or waits for it. Another writer
/// stores `theirs` just before it does.
pub(crate) fn a_later_wave_loses_too(
    store: &Arc<MemoryMetadata>,
    theirs: Vec<FinalizedObject>,
    objects: &[FinalizedObject],
) -> WriteOutcome {
    let (handle, script) = Peered::new(store.clone());
    let storage = under_test(handle);
    let (gate, other) = (script.clone(), store.clone());
    script
        .steps
        .lock()
        .unwrap()
        .push_back(Step::Other(Box::new(move || {
            gate.wait();
            other_stores(&other, &theirs);
        })));
    let handed = Arc::new(AtomicUsize::new(0));
    let release = release_when_reached(&script, &handed, 0);
    let ended = saved(&storage, &script, objects, |at| {
        handed.store(at + 1, Ordering::SeqCst);
    });
    release.join().unwrap();
    assert!(!script.timed_out(), "the wave was released by an event");
    let outcome = outcome_of(store, &storage, objects, ended);
    all_lost(&script, &outcome);
    outcome
}

/// `count` unlike chunks, enough to fill packs, from the `skip`th.
pub(crate) fn unlike_chunks(skip: usize, count: usize) -> Vec<FinalizedObject> {
    let bytes = support::noise_at((skip + 1) * 32 * 1024, count * 32 * 1024);
    bytes.chunks_exact(32 * 1024).map(unlike_chunk).collect()
}

/// Versions 0 to `depth` of the chunk, each on the one before.
fn chunk_chain(depth: usize) -> Vec<FinalizedObject> {
    let mut objects = vec![chunk(0)];
    for at in 1..=depth {
        objects.push(on(chunk(at), &objects[at - 1]));
    }
    objects
}

pub(crate) fn chunk_cap() -> usize {
    usize::from(StoragePolicy::default().chunk_delta_max_depth())
}

/// A chunk of the first wave loses to a record made on a chunk this Save has
/// in its second, there at the cap and in the Store whole. The Save reads the
/// winner to compare it; no other reader sees that chain so deep, and the
/// Save must not fail on it.
#[test]
pub(crate) fn a_winner_on_a_chunk_of_a_later_wave_does_not_fail_the_save() {
    let store = empty();
    let stored = chunk_chain(chunk_cap() - 1);
    other_stores(&store, &stored);
    let first = chunk(chunk_cap() + 20);
    let second = on(chunk(chunk_cap()), stored.last().unwrap());
    let mut objects = vec![first.clone()];
    objects.extend(unlike_chunks(0, 32));
    objects.extend(payloads(40, 0));
    objects.push(second.clone());
    objects.extend(unlike_chunks(32, 32));
    objects.extend(payloads(120, 40));
    let theirs = vec![chunk(chunk_cap()), on(first, &second)];
    let outcome = a_later_wave_loses_too(&store, theirs, &objects);
    assert_eq!(outcome.reused, 2, "both lost");
    all_read_back(&store, &objects);
}

/// A chunk's declared base loses to a record at the cap whose own base this
/// Save made too, whole, and has not sent: the winner's chain is not read
/// through it.
#[test]
pub(crate) fn a_winners_chain_is_not_read_through_a_chunk_not_sent_yet() {
    let store = empty();
    let theirs = chunk_chain(chunk_cap());
    let mut objects = vec![chunk(chunk_cap())];
    objects.extend(unlike_chunks(0, 32));
    objects.extend(payloads(40, 0));
    // Some more chunks seal its group: only then can this Save read it.
    objects.push(chunk(chunk_cap() - 1));
    objects.extend(unlike_chunks(32, 8));
    objects.push(on(chunk(chunk_cap() + 1), &objects[0]));
    objects.extend(unlike_chunks(40, 24));
    objects.extend(payloads(120, 40));
    let outcome = a_later_wave_loses_too(&store, theirs, &objects);
    assert_eq!(outcome.reused, 2, "the base and the one below it lost");
    all_read_back(&store, &objects);
}

/// The next Save of `storage` builds on `version(cap())`, which another writer
/// stored at the cap, and nothing is read back to make that right.
fn the_next_save_builds_on_the_stored_one(
    case: &str,
    store: &Arc<MemoryMetadata>,
    storage: &Storage,
) {
    let before = storage.diagnostics().read_back;
    let mut next = vec![on(version(cap() + 1), &version(cap()))];
    next.extend(payloads(120, 200));
    let outcome = saved(storage, &Script::default(), &next, |_| ())
        .unwrap_or_else(|error| panic!("{case}: {error}"));
    assert_eq!(outcome.reused, 0, "{case}");
    assert_eq!(storage.diagnostics().read_back, before, "{case}");
    all_read_back(store, &chain(cap()));
    all_read_back(store, &next);
}

/// However a Save that lost a file ended, the next one on its handle sees that
/// file as it is stored, at the cap, and builds nothing on its own record: it
/// is right without the checks of selection and without a read back.
#[test]
fn the_next_save_of_a_handle_builds_on_what_another_writer_stored() {
    let refused = || {
        let status = "no".to_owned();
        PersistenceError::Refused { status }
    };
    let uncertain = || PersistenceError::Uncertain;
    let mut objects = vec![version(cap())];
    objects.extend(payloads(120, 0));
    for (case, first, second) in [
        ("finished", None, None),
        ("a later wave refused", None, Some(refused())),
        ("a later wave uncertain", None, Some(uncertain())),
        ("refused", Some(refused()), None),
        ("uncertain", Some(uncertain()), None),
        ("dropped", None, None),
        ("panicked", None, None),
    ] {
        let store = empty();
        let (handle, script) = Peered::new(store.clone());
        let storage = Storage::new(handle).unwrap();
        storage.set_save_settles(false);
        let fails = first.is_some() || second.is_some();
        let stored_after = first.is_some();
        {
            let mut steps = script.steps.lock().unwrap();
            let other = store.clone();
            steps.push_back(first.map_or_else(
                || Step::Other(Box::new(move || other_stores(&other, &chain(cap())))),
                Step::Fail,
            ));
            steps.extend(second.map(Step::Fail));
        }
        let unfinished = || {
            let save = storage.begin_save().unwrap();
            let mut sink = save.captured_sink();
            for object in &objects {
                sink.accept(object.clone()).unwrap();
            }
            assert!(script.sent.load(Ordering::SeqCst) > 0, "{case}: no wave");
            if case == "panicked" {
                std::panic::resume_unwind(Box::new(Ended));
            }
        };
        match case {
            "dropped" => unfinished(),
            "panicked" => {
                let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(unfinished));
                assert!(ended.unwrap_err().is::<Ended>());
            }
            _ => {
                let ended = saved(&storage, &script, &objects, |_| ());
                assert_eq!(ended.is_err(), fails, "{case}: {:?}", ended.err());
            }
        }
        if stored_after {
            other_stores(&store, &chain(cap()));
        }
        script.steps.lock().unwrap().clear();
        the_next_save_builds_on_the_stored_one(case, &store, &storage);
    }
    // Without peers the file loses while it waits in its open pack.
    let store = empty();
    let (handle, script) = Peered::alone(store.clone());
    let storage = Storage::new(handle).unwrap();
    storage.set_save_settles(false);
    let save = storage.begin_save().unwrap();
    save.accept(version(cap())).unwrap();
    for chunk in unlike_chunks(0, 400) {
        save.accept(chunk).unwrap();
    }
    other_stores(&store, &chain(cap()));
    let outcome = save.finish().unwrap();
    all_lost(&script, &outcome);
    assert_eq!(outcome.reused, 1, "the file lost");
    the_next_save_builds_on_the_stored_one("no peers", &store, &storage);
}

/// While this Save makes a file, another writer stores the same file and one
/// built on it. The index, read only then, names that one as the base: the
/// record would be on itself, and is lost to the stored one anyway. The Save,
/// which lost an object before, goes on.
#[test]
fn an_index_read_late_proposes_a_file_built_on_this_very_one() {
    let store = empty();
    let (handle, script) = Peered::new(store.clone());
    let storage = Storage::new(handle).unwrap();
    // Chunks never ask the index. The first one loses.
    let mut objects = unlike_chunks(0, 700);
    let (other, lost) = (store.clone(), objects[0].clone());
    let wins = Box::new(move || other_stores(&other, &[lost]));
    script.steps.lock().unwrap().push_back(Step::Other(wins));
    let other = store.clone();
    *script.at_index.lock().unwrap() = Some(Box::new(move || {
        other_stores(&other, &[version(5), version(6)]);
    }));
    objects.push(version(5));
    let outcome = saved(&storage, &script, &objects, |_| ()).unwrap();
    assert!(
        script.at_index.lock().unwrap().is_none(),
        "no index was read"
    );
    all_lost(&script, &outcome);
    let built = store.state.lock().unwrap().objects[&version(6).id()];
    assert_eq!(built.base, Some(version(5).id()), "not built on it");
    assert_eq!(outcome.reused, 2, "the chunk and the file lost");
    all_read_back(&store, &objects);
    all_read_back(&store, &[version(6)]);
}

/// A declared base can be built on this very object too. A version is in
/// flight and the next one, not stored when it was located, is made on it.
/// Another writer stores the next one, and the first on it, before the wave
/// commits: the first loses, and the declared base is one on the object itself,
/// which is stored again whole before it is sent. `alike` fill a pack with the
/// first, so that the first wave carries it.
fn a_declared_base_on_the_object_itself(
    at: fn(usize) -> FinalizedObject,
    alike: Vec<FinalizedObject>,
) {
    let store = empty();
    let mut objects = vec![at(5)];
    objects.extend(alike);
    objects.extend(payloads(40, 0));
    objects.push(on(at(6), &at(5)));
    objects.extend(payloads(120, 40));
    let theirs = vec![at(6), on(at(5), &at(6))];
    let outcome = a_later_wave_loses_too(&store, theirs, &objects);
    let stored = store.state.lock().unwrap().objects[&at(5).id()];
    assert_eq!(stored.base, Some(at(6).id()), "not built on it");
    assert_eq!(outcome.reused, 2, "both lost");
    all_read_back(&store, &objects);
}

#[test]
fn a_declared_base_that_loses_to_one_built_on_this_very_file_is_dropped() {
    a_declared_base_on_the_object_itself(version, vec![]);
}

#[test]
fn a_declared_base_that_loses_to_one_built_on_this_very_chunk_is_dropped() {
    a_declared_base_on_the_object_itself(chunk, unlike_chunks(0, 32));
}
