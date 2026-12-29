//! A record noted on a base in flight that loses is stored again whole before
//! it is sent (`save/publish/unsettled.rs`, #414): also in the publication a
//! Save prepares and leaves to its caller, and in a wave split over several
//! publications. A failed call to the Store then fails the Save as itself, and
//! damage in the winner's chain is reported, never stored whole over.
use crate::metadata::MemoryMetadata;
use crate::overlapped_waves::{payloads, Peered, Step};
use crate::support;
use crate::unsettled_bases::{
    all_read_back, cap, chain, empty, first_wave_loses_before, on, other_stores, saved,
    unlike_chunks, version,
};
use layerfs_content::{FinalizedObject, ObjectRole};
use layerfs_storage::{
    location::ObjectLocation,
    port::{PackPersistence, PersistenceError},
    PreparedTail, Storage, StorageError, StorageResult, WriteOutcome,
};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, OnceLock},
};

/// The file whose base in flight loses at the depth cap.
fn late() -> FinalizedObject {
    on(version(cap() + 1), &version(cap()))
}

/// The wave that carries its base.
fn first() -> Vec<FinalizedObject> {
    [vec![version(cap())], payloads(40, 0)].concat()
}

/// A record is stored again in the last publication, which the Save prepares
/// and leaves to its caller: `end` publishes it.
fn in_a_prepared_tail(end: impl Fn(&MemoryMetadata, PreparedTail<'_>) -> WriteOutcome) {
    let store = empty();
    let (first, late) = (first(), [late()]);
    let (outcome, noted) =
        first_wave_loses_before(&store, chain(cap()), &first, &late, &[], &|save| {
            let tail = save.finish_prepared()?;
            let batch = tail.publication().expect("a last publication");
            let is_late = |row: &&ObjectLocation| row.object_id == late[0].id();
            let row = batch.objects.iter().find(is_late);
            assert_eq!(row.expect("carried by the tail").base, None, "not whole");
            Ok(end(&store, tail))
        });
    assert_eq!(outcome.reused, 1, "the base lost, and nothing else");
    assert_eq!(noted, [1, 1, 1]);
    all_read_back(&store, &first);
    all_read_back(&store, &late);
}

#[test]
fn a_record_stored_again_in_a_prepared_tail_is_published_whole() {
    in_a_prepared_tail(|_, tail| tail.publish().unwrap());
}

/// As a Commit that carries the publication in its own transaction does.
#[test]
fn a_record_stored_again_in_a_fused_commit_is_published_whole() {
    in_a_prepared_tail(|store, tail| {
        let answer = store.publish(tail.publication().unwrap()).unwrap();
        assert!(answer.lost.is_empty(), "nothing else was raced");
        tail.acknowledged().unwrap()
    });
}

/// Rows of one pack are carried by two publications, one of them with the
/// record stored again.
fn split(store: &MemoryMetadata) -> bool {
    let state = store.state.lock().unwrap();
    let packs = |batch: &layerfs_storage::port::Publication| -> BTreeSet<i64> {
        batch.objects.iter().map(|row| row.pack_id).collect()
    };
    let late_id = late().id();
    let carries = |batch: &&layerfs_storage::port::Publication| {
        batch
            .objects
            .iter()
            .any(|row| row.object_id == late_id && row.base.is_none())
    };
    let with = state.registrations.iter().find(carries).expect("sent");
    let mut others = state.registrations.iter().filter(|batch| !carries(batch));
    others.any(|batch| !packs(batch).is_disjoint(&packs(with)))
}

/// Files of 45,000 bytes, unlike any other.
pub(crate) fn medium(skip: usize, count: usize) -> Vec<FinalizedObject> {
    support::noise_at(45_000 * (skip + 1), 45_000 * count)
        .chunks_exact(45_000)
        .map(|bytes| {
            let canonical = support::assembled_small_object(bytes);
            FinalizedObject::new(ObjectRole::WholeFile, canonical).unwrap()
        })
        .collect()
}

/// A wave takes as many bytes as a publication may carry, and the packs left
/// open by the wave before come on top.
#[test]
fn a_record_stored_again_in_a_wave_split_over_publications_reads_back() {
    let mut splits = 0;
    let mut first = vec![version(cap())];
    first.extend(medium(0, 100));
    let late = [late()];
    let files = medium(100, 170);
    for count in [80, 110, 140, 170] {
        let store = empty();
        let more = &files[..count];
        let (outcome, noted) =
            first_wave_loses_before(&store, chain(cap()), &first, &late, more, &|save| {
                save.finish()
            });
        assert_eq!(outcome.reused, 1, "the base lost, and nothing else");
        assert_eq!(noted, [1, 1, 1]);
        for some in [&first[..], &late, more] {
            all_read_back(&store, some);
        }
        splits += usize::from(split(&store));
    }
    println!("SPLIT {splits} of 4");
    assert!(splits > 0, "no wave with that record was split");
}

/// Flips one byte of every pack that carries one of `objects`.
fn damage(store: &MemoryMetadata, objects: &[FinalizedObject]) {
    let mut state = store.state.lock().unwrap();
    let packs: BTreeSet<i64> = objects
        .iter()
        .map(|object| state.objects[&object.id()].pack_id)
        .collect();
    for id in packs {
        let pack = state.packs.get_mut(&id).unwrap();
        let mut body = pack.body.as_ref().clone();
        let last = body.len() - 1;
        body[last] ^= 0x55;
        pack.body = Arc::new(body);
    }
}

/// What the Save does at its read number `nth` after its base's winner is
/// stored.
type Fault = fn(&MemoryMetadata) -> Result<(), PersistenceError>;

/// The Save's files: a base, forty unlike files, and the late file, chosen
/// while its base is in flight; what follows makes the Save wait for that wave.
fn objects() -> &'static [FinalizedObject] {
    static OBJECTS: OnceLock<Vec<FinalizedObject>> = OnceLock::new();
    OBJECTS.get_or_init(|| {
        let more = [unlike_chunks(0, 140), payloads(20, 200)].concat();
        [first(), vec![late()], more].concat()
    })
}

/// Immutable input only. Each race writes it into a fresh Store.
fn winner() -> &'static [FinalizedObject] {
    static CHAIN: OnceLock<Vec<FinalizedObject>> = OnceLock::new();
    CHAIN.get_or_init(|| chain(cap()))
}

/// The base in flight loses, then `fault` at read `nth`. How the Save ended,
/// and which call that read was; `None` when the Save read less often.
/// `gated` holds the base's wave at the gate, so a wave that does not carry
/// it takes the script's step first.
fn faulted(
    store: &Arc<MemoryMetadata>,
    nth: usize,
    fault: Fault,
    gated: bool,
) -> (StorageResult<WriteOutcome>, Option<&'static str>) {
    let (handle, script) = Peered::new(store.clone());
    let storage = Storage::new(handle).unwrap();
    let (other, hook) = (store.clone(), script.clone());
    // The script's one step goes to whichever publication reaches the peer
    // first: a wave that does not carry the base would then land it before
    // the other writer's store. The rival store is pinned to the base's
    // own wave, so the base loses whichever wave takes the step (#1718).
    let base = objects()[0].id();
    script
        .rivals
        .lock()
        .unwrap()
        .insert(base, winner().to_vec());
    if gated {
        *script.gated.lock().unwrap() = Some(base);
    }
    let reached = Arc::new(Mutex::new(None));
    let seen = reached.clone();
    let wins = Box::new(move || {
        hook.wait();
        other_stores(&other, winner());
        let mut reads = 0;
        *hook.at_read.lock().unwrap() = Some(Box::new(move |call| {
            reads += 1;
            if reads != nth + 1 {
                return Ok(());
            }
            *seen.lock().unwrap() = Some(call);
            fault(&other)
        }));
    });
    script.steps.lock().unwrap().push_back(Step::Other(wins));
    let waits = 41 + 1 + 140;
    let ended = saved(&storage, &script, objects(), |at| {
        if at == waits {
            script.open();
        }
    });
    assert!(!script.timed_out(), "the wave was released by an event");
    *script.at_read.lock().unwrap() = None;
    let reached = *reached.lock().unwrap();
    (ended, reached)
}

/// Every read of the Save after the race fails once.
#[test]
fn a_failed_call_while_a_record_is_checked_fails_the_save_as_itself() {
    for (fault, busy) in [
        ((|_| Err(PersistenceError::Busy)) as Fault, true),
        (|_| Err(PersistenceError::BackendUnavailable), false),
    ] {
        let mut nth = 0;
        loop {
            let store = empty();
            let (ended, reached) = faulted(&store, nth, fault, false);
            if reached.is_none() {
                ended.unwrap();
                break;
            }
            match ended {
                Err(StorageError::Busy) if busy => {}
                Err(StorageError::Io(_)) if !busy => {}
                other => panic!("read {nth}: {other:?}"),
            }
            all_read_back(&store, winner());
            nth += 1;
        }
        println!("FAULTS {nth} reads after the race, busy {busy}");
        assert!(nth > 1, "too few reads: {nth}");
    }
}

/// The pack of the winner's root holds what another one of its chain does: it
/// is whole, and not the one its row named.
fn swap(store: &MemoryMetadata) {
    let mut state = store.state.lock().unwrap();
    let [one, two] = [0, 1].map(|at| state.objects[&version(at).id()].pack_id);
    let mut pack = state.packs[&two].clone();
    pack.info.pack_id = one;
    state.packs.insert(one, pack);
}

/// The winner's chain is damaged just before each read of the Save after the
/// race. Such a read fails the Save, as `said`, and nothing is stored on the
/// damage, or it is one of the last: a lookup of locations after which no pack
/// is read, with the late file stored whole. Either way everything of this Save that is stored
/// reads back beside the damage; only the winner, the other writer's, does not.
fn damaged_at_each_read(what: &str, fault: Fault, said: fn(&StorageError) -> bool) {
    let (mut nth, mut unreadable, mut well) = (0, 0, Vec::new());
    loop {
        let store = empty();
        let (ended, read) = faulted(&store, nth, fault, false);
        let Some(call) = read else {
            ended.unwrap();
            break;
        };
        let row = |id| store.state.lock().unwrap().objects.get(&id).copied();
        let stored = |object: &&FinalizedObject| row(object.id()).is_some();
        let stored: Vec<_> = objects()[1..].iter().filter(stored).cloned().collect();
        all_read_back(&store, &stored);
        match ended {
            Ok(_) => {
                assert_eq!(row(late().id()).unwrap().base, None, "read {nth}");
                assert_eq!(stored.len(), objects().len() - 1);
                well.push((nth, call));
            }
            Err(error) => {
                assert!(row(late().id()).is_none(), "read {nth}: stored, {error:?}");
                assert!(said(&error), "read {nth}: {error:?}");
                unreadable += usize::from(matches!(error, StorageError::Unreadable { .. }));
            }
        }
        nth += 1;
    }
    println!("DAMAGE {what}: {nth} reads, ended well {well:?}, {unreadable} unreadable");
    assert!(well.len() < nth, "{what}: no read met the damage");
    let last = well.iter().map(|(nth, _)| *nth).eq(nth - well.len()..nth);
    assert!(last, "{what}: {well:?} of {nth}");
}

#[test]
fn damage_in_the_winners_chain_is_reported_and_not_stored_over() {
    // The bytes do not decode.
    let malformed = |error: &StorageError| matches!(error, StorageError::Io(_));
    let damaged = |store: &MemoryMetadata| {
        damage(store, winner());
        Ok(())
    };
    damaged_at_each_read("a pack", damaged, malformed);
    // A sound pack that is not the one the row describes.
    let another = |error: &StorageError| match error {
        StorageError::Unreadable { cause } => matches!(**cause, StorageError::Integrity(_)),
        error => matches!(error, StorageError::Integrity(_)),
    };
    let swapped = |store: &MemoryMetadata| {
        swap(store);
        Ok(())
    };
    damaged_at_each_read("another pack", swapped, another);
}

/// Whichever wave takes the script's step, the wave that carries the base
/// lands after the other writer's store: the base loses, and the file noted
/// on it is stored whole. A wave that does not carry the base can take the
/// step first; then the base's wave must still land after the other writer's
/// store, not before it (#1718).
#[test]
fn the_base_loses_whichever_wave_takes_the_script_step() {
    let store = empty();
    // No read meets the fault: the race alone is what is checked.
    let (ended, _) = faulted(&store, 1_000, (|_| Ok(())) as Fault, true);
    let outcome = ended.unwrap();
    assert_eq!(outcome.reused, 1, "the base lost, and nothing else");
    let state = store.state.lock().unwrap();
    assert_eq!(state.objects[&late().id()].base, None, "stored whole");
}

/// A lost object is compared with the winner, not with this Save's own record
/// of it: a winner that does not read fails the Save, in flight or not.
#[test]
fn a_lost_object_is_compared_with_the_stored_record() {
    let mut objects = first();
    objects.extend(payloads(120, 200));
    for damaged in [false, true] {
        let store = empty();
        let (handle, script) = Peered::new(store.clone());
        let storage = Storage::new(handle).unwrap();
        let wins = move |store: &MemoryMetadata| {
            if damaged {
                damage(store, &[version(cap())]);
            }
        };
        let other = store.clone();
        let step = Box::new(move || {
            other_stores(&other, &chain(cap()));
            wins(&other);
        });
        script.steps.lock().unwrap().push_back(Step::Other(step));
        let in_flight = saved(&storage, &script, &objects, |_| ());

        // Nothing in flight: the file loses while it waits in its open pack.
        let store = empty();
        let storage = Storage::new(store.clone()).unwrap();
        let save = storage.begin_save().unwrap();
        save.accept(version(cap())).unwrap();
        for chunk in unlike_chunks(0, 400) {
            save.accept(chunk).unwrap();
        }
        other_stores(&store, &chain(cap()));
        wins(&store);
        for ended in [in_flight, save.finish()] {
            match ended {
                Ok(outcome) if !damaged => assert_eq!(outcome.reused, 1, "it lost"),
                Err(StorageError::Io(_)) if damaged => {}
                other => panic!("damaged {damaged}: {other:?}"),
            }
        }
    }
}
