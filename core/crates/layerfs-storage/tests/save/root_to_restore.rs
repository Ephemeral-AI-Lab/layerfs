//! A root this Save holds as a delta on a base that lost (#432). The other writer stored the root whole
//! and built the winner of its base on it, so the Save's own record of the
//! root is on itself until it is stored again (`publish/unsettled.rs`). A
//! later object is declared on the top of the other writer's chain, which is
//! at the depth cap: it is re-based to that root.
use crate::overlapped_waves::{payloads, Peered, Step};
use crate::unsettled_bases::{
    all_read_back, cap, chunk, chunk_cap, empty, on, other_stores, unlike_chunks, version,
};
use layerfs_content::{FinalizedConsumer, FinalizedObject};
use layerfs_storage::Storage;
use std::{
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant},
};

/// One captured Save of the base, `fill`, the root on that base, `open`,
/// `seal` and the later object. The first wave commits, after the other
/// writer's chain, once three waves are sent: the root is selected by then.
fn ends(
    make: impl Fn(usize) -> FinalizedObject,
    cap: usize,
    fill: Vec<FinalizedObject>,
    open: Vec<FinalizedObject>,
    seal: Vec<FinalizedObject>,
) -> Result<String, String> {
    let store = empty();
    let (root, base) = (make(1), make(2));
    let mut theirs = vec![root.clone()];
    for at in 2..=cap + 1 {
        theirs.push(on(make(at), &theirs[at - 2]));
    }
    let late = on(make(cap + 2), theirs.last().unwrap());
    let mut objects = vec![base.clone()];
    objects.extend(fill);
    objects.push(on(root.clone(), &base));
    objects.extend(open);
    objects.extend(seal);
    objects.push(late.clone());

    let (handle, script) = Peered::new(store.clone());
    let (gate, other, stores) = (script.clone(), store.clone(), theirs.clone());
    script
        .steps
        .lock()
        .unwrap()
        .push_back(Step::Other(Box::new(move || {
            gate.wait();
            other_stores(&other, &stores);
        })));
    let opener = script.clone();
    let opened = thread::spawn(move || {
        let started = Instant::now();
        while opener.sent.load(Ordering::SeqCst) < 3
            && started.elapsed() < Duration::from_millis(500)
        {
            thread::sleep(Duration::from_millis(1));
        }
        opener.open();
        opener.sent.load(Ordering::SeqCst) >= 3
    });
    let storage = Storage::new(handle).unwrap();
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    let mut failed = None;
    for (at, object) in objects.iter().enumerate() {
        if sink.accept(object.clone()).is_err() {
            failed = Some(format!("at {at}: {:?}", save.take_failure()));
            break;
        }
    }
    let ended = match failed {
        Some(error) => {
            drop(save);
            Err(error)
        }
        None => save.finish().map_err(|error| format!("{error:?}")),
    };
    println!("three waves sent: {}", opened.join().unwrap());
    let outcome = ended.inspect_err(|_| {
        // Refused: made again with nobody beside it, it succeeds.
        let save = storage.begin_save().unwrap();
        for object in &objects {
            save.accept(object.clone()).unwrap();
        }
        save.finish().unwrap();
        all_read_back(&store, &objects);
    })?;
    all_read_back(&store, &objects);
    let state = store.state.lock().unwrap();
    let based = |object: &FinalizedObject| match state.objects[&object.id()].base {
        Some(id) if id == root.id() => "root",
        Some(id) if id == base.id() => "base",
        Some(_) => "other",
        None => "whole",
    };
    Ok(format!(
        "root {} base {} late {} reused {}",
        based(&root),
        based(&base),
        based(&late),
        outcome.reused,
    ))
}

fn small_files(count: usize) -> Vec<FinalizedObject> {
    let small = |file: FinalizedObject| {
        let bytes = file.canonical()[64..][..8 * 1024].to_vec();
        let canonical = crate::support::assembled_small_object(&bytes);
        FinalizedObject::new(file.role(), canonical).unwrap()
    };
    payloads(count, 400).into_iter().map(small).collect()
}

/// Prints how each case ended and fails if a Save was refused.
fn all(cases: impl Iterator<Item = (String, Result<String, String>)>) {
    let mut refused = 0;
    for (case, ended) in cases {
        refused += usize::from(ended.is_err());
        println!("CASE {case}: {ended:?}");
    }
    assert_eq!(refused, 0, "a valid Save was refused");
}

/// The root, a file, becomes sealed and not sent in the later file's wave.
#[test]
fn a_file_rebased_to_a_root_still_to_be_stored_again_is_not_refused() {
    all([0, 60, 100, 130, 160, 200].into_iter().map(|seal| {
        let ended = ends(
            version,
            cap(),
            payloads(40, 0),
            unlike_chunks(0, 700),
            small_files(seal),
        );
        (format!("files {seal}"), ended)
    }));
}

/// The same with chunks.
#[test]
fn a_chunk_rebased_to_a_root_still_to_be_stored_again_is_not_refused() {
    all([0, 20, 35, 50, 70, 100].into_iter().map(|seal| {
        let mut fill = unlike_chunks(0, 32);
        fill.extend(payloads(40, 0));
        let ended = ends(
            chunk,
            chunk_cap(),
            fill,
            payloads(200, 40),
            unlike_chunks(32, seal),
        );
        (format!("chunks {seal}"), ended)
    }));
}

/// This Save's own object is read by the Save itself while it waits to be
/// sent and its base lost to a chain at the cap: a Commit's producer reads
/// pages it gave the Save before. The answer is the bytes it gave.
fn reads_its_own(
    make: impl Fn(usize) -> FinalizedObject,
    cap: usize,
    fill: Vec<FinalizedObject>,
    open: Vec<FinalizedObject>,
    raced: bool,
) {
    let store = empty();
    let base = make(cap);
    let mut theirs = vec![make(0)];
    for at in 1..=cap {
        theirs.push(on(make(at), &theirs[at - 1]));
    }
    let own = on(make(cap + 1), &base);
    let mut objects = vec![base];
    objects.extend(fill);
    objects.push(own.clone());
    objects.extend(open);
    let (handle, script) = Peered::new(store.clone());
    let (gate, other) = (script.clone(), store.clone());
    script
        .steps
        .lock()
        .unwrap()
        .push_back(Step::Other(Box::new(move || {
            gate.wait();
            if raced {
                other_stores(&other, &theirs);
            }
        })));
    let opener = script.clone();
    let opened = thread::spawn(move || {
        let started = Instant::now();
        while opener.sent.load(Ordering::SeqCst) < 3
            && started.elapsed() < Duration::from_millis(500)
        {
            thread::sleep(Duration::from_millis(1));
        }
        opener.open();
        opener.sent.load(Ordering::SeqCst) >= 3
    });
    let storage = Storage::new(handle).unwrap();
    let save = storage.begin_save().unwrap();
    let mut sink = save.captured_sink();
    for object in &objects {
        assert!(
            sink.accept(object.clone()).is_ok(),
            "{:?}",
            save.take_failure()
        );
    }
    println!("three waves sent: {}", opened.join().unwrap());
    // The base is stored on the other writer's chain: this Save's own is whole.
    let theirs = store
        .state
        .lock()
        .unwrap()
        .objects
        .get(&objects[0].id())
        .map(|row| row.base.is_some());
    println!("READ raced {raced}: the base was stored by the other writer: {theirs:?}");
    let sent = store.state.lock().unwrap().objects.contains_key(&own.id());
    println!("READ raced {raced}: the object was stored before the read: {sent}");
    let read = save.read_objects(&[own.id()]);
    println!("READ raced {raced}: {:?}", read.as_ref().map(|_| "bytes"));
    let read = read.expect("a read of the Save's own object");
    assert_eq!(read[0], own.canonical());
    save.finish().unwrap();
    all_read_back(&store, &objects);
    let state = store.state.lock().unwrap();
    println!(
        "READ raced {raced}: at the end the base is the other writer's: {}, the object on a base: {}",
        state.objects[&objects[0].id()].base.is_some(),
        state.objects[&own.id()].base.is_some()
    );
}

#[test]
fn a_save_reads_its_own_file_whose_base_lost() {
    reads_its_own(version, cap(), payloads(40, 0), unlike_chunks(0, 700), true);
}

#[test]
fn a_save_reads_its_own_file_with_one_writer() {
    reads_its_own(
        version,
        cap(),
        payloads(40, 0),
        unlike_chunks(0, 700),
        false,
    );
}

#[test]
fn a_save_reads_its_own_page_whose_base_lost() {
    let page = |at| crate::unsettled_pages::directory(0, at as u64);
    let mut fill: Vec<_> = (1..=150)
        .map(|nth| crate::unsettled_pages::directory(nth, 0))
        .collect();
    fill.extend(payloads(40, 0));
    reads_its_own(page, chunk_cap(), fill, payloads(200, 40), true);
}

/// Just before the later chunk, one more is declared on a chunk of the same
/// wave: everything sealed is sent, and the root is stored again whole.
fn restored_just_before() -> impl Iterator<Item = (String, Result<String, String>)> {
    [70, 90, 100, 110, 120].into_iter().map(|seal| {
        let mut fill = unlike_chunks(0, 32);
        fill.extend(payloads(40, 0));
        let mut sealing = unlike_chunks(32, seal);
        let mut bytes = sealing[0].canonical().to_vec();
        let end = bytes.len();
        bytes[end - 8..].copy_from_slice(b"an edit.");
        let edit = FinalizedObject::new(sealing[0].role(), bytes).unwrap();
        sealing.push(on(edit, &sealing[0]));
        let ended = ends(chunk, chunk_cap(), fill, payloads(200, 40), sealing);
        (format!("chunks {seal} and one on the first"), ended)
    })
}

/// The later chunk is judged after that, whatever was prepared before it.
#[test]
fn a_chunk_is_not_refused_for_what_its_root_was_before_it_was_stored_again() {
    all(restored_just_before());
}

/// And on the root as it then is, whole: what the walk of a trial ahead
/// counted before that is forgotten too, so the same is stored with workers
/// and without.
#[test]
fn a_chunk_is_rebased_to_the_root_stored_again_with_workers_and_without() {
    for (case, ended) in restored_just_before() {
        println!("CASE {case}: {ended:?}");
        let ended = ended.expect("a valid Save was refused");
        assert!(
            ended.starts_with("root whole base root late root"),
            "{case}: {ended}"
        );
    }
}
