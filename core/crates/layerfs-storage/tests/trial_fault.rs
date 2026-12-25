//! A worker held, slow or panicking inside a chunk's trial (#433),
//! compiled only when the `trial-fault` feature is enabled:
//! `cargo test -p layerfs-storage --features trial-fault --test trial_fault`
//!
//! A trial calls nothing a test controls, so only this feature's gate holds a
//! worker in one. The scenario and its fixtures are the `save` binary's; with
//! them come the tests of those modules, which run here once more.
#![cfg(feature = "trial-fault")]
#[path = "support/chain_provider.rs"]
mod chains;
#[path = "support/memory_metadata.rs"]
mod metadata;
// The normal tests of this file use the rest.
#[allow(dead_code)]
#[path = "save/overlapped_waves.rs"]
mod overlapped_waves;
#[path = "support/mod.rs"]
mod support;
#[path = "save/trials_ahead.rs"]
mod trials_ahead;
// `overlapped_waves` stores through it; its tests run here once more too.
#[allow(dead_code)]
#[path = "save/unsettled_bases.rs"]
mod unsettled_bases;

use layerfs_content::{FinalizedObject, ObjectId};
use layerfs_storage::{Storage, StorageError};
use overlapped_waves::{a_chunk_over_a_losing_base, Full, Hold, Hook, Lands};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};
use trials_ahead::{chunk, chunk_bytes, Store};

/// When the worker that has `n`'s trial ends it, which the landing dropped.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Late {
    /// Held from its claim until the Save has finished.
    AfterTheSave,
    /// Held from its claim until the Save has dropped the trial and reads the
    /// object it lost: the slice goes on with that slot dropped.
    WithinTheSlice,
    /// The same, and then it panics.
    Panics,
}

/// A worker held inside a trial, and what it met.
#[derive(Debug, Default)]
struct Met {
    claimed: AtomicBool,
    dropped: AtomicBool,
    release: AtomicBool,
    left: AtomicBool,
}

#[derive(Debug)]
struct Held(Late, Arc<Met>);

/// Waits up to ten seconds for `flag`; whether it came.
fn comes(flag: &AtomicBool) -> bool {
    let until = Instant::now() + Duration::from_secs(10);
    while !flag.load(Ordering::SeqCst) && Instant::now() < until {
        thread::sleep(Duration::from_millis(1));
    }
    flag.load(Ordering::SeqCst)
}

impl Hold for Held {
    fn arm(&self, storage: &Storage, chunk: ObjectId) {
        let (late, met) = (self.0, self.1.clone());
        storage.set_trial_gate(Arc::new(move |id| {
            if id == chunk && !met.claimed.swap(true, Ordering::SeqCst) {
                assert!(comes(&met.release), "fixture: never released");
                met.left.store(true, Ordering::SeqCst);
                assert!(late != Late::Panics, "a trial that panics, late");
            }
        }));
    }
    fn wait_claimed(&self) {
        assert!(comes(&self.1.claimed), "fixture: no worker had the trial");
    }
    /// The worker has the trial and is still in it. But for
    /// [`Late::AfterTheSave`], the Save goes on once that worker has left.
    fn at_drop(&self) -> Hook {
        let (late, met) = (self.0, self.1.clone());
        Box::new(move || {
            let claimed = met.claimed.load(Ordering::SeqCst);
            assert!(claimed, "fixture: dropped before a worker had it");
            let left = met.left.load(Ordering::SeqCst);
            assert!(!left, "fixture: the worker was not held at the drop");
            met.dropped.store(true, Ordering::SeqCst);
            if late != Late::AfterTheSave {
                met.release.store(true, Ordering::SeqCst);
                assert!(comes(&met.left), "fixture: the worker stayed held");
            }
        })
    }
    fn end(&self) {
        let dropped = self.1.dropped.load(Ordering::SeqCst);
        assert!(dropped, "fixture: nothing was dropped");
        let late = self.0 == Late::AfterTheSave;
        assert_eq!(late, !self.1.left.load(Ordering::SeqCst), "fixture");
        self.1.release.store(true, Ordering::SeqCst);
        assert!(comes(&self.1.left), "fixture: the worker stayed held");
    }
}

/// On fewer than four CPUs there is no worker to hold.
fn has_workers() -> bool {
    thread::available_parallelism().map_or(1, usize::from) > 3
}

/// A worker that ends a dropped trial late, or panics in it, changes nothing
/// that is stored.
fn a_late_worker_changes_nothing_stored(lands: Lands, full: Full) {
    if !has_workers() {
        eprintln!("NOT_RUN: fewer than four CPUs, so no workers");
        return;
    }
    for settles in [true, false] {
        let plain = a_chunk_over_a_losing_base(lands, full, settles, true, None);
        for late in [Late::AfterTheSave, Late::WithinTheSlice, Late::Panics] {
            let held: Arc<dyn Hold> = Arc::new(Held(late, Arc::default()));
            let stored = a_chunk_over_a_losing_base(lands, full, settles, true, Some(held));
            assert!(
                stored == plain,
                "{lands:?} {full:?} settles {settles} {late:?}: another base"
            );
        }
    }
}

#[test]
fn a_worker_late_with_a_dropped_trial_changes_nothing_stored() {
    a_late_worker_changes_nothing_stored(Lands::Before, Full::Depth);
}

#[test]
fn a_worker_late_with_a_dropped_trial_changes_nothing_stored_by_bytes() {
    a_late_worker_changes_nothing_stored(Lands::Before, Full::Bytes);
}

#[test]
fn a_worker_late_where_the_chunk_itself_lands_the_wave_changes_nothing_stored() {
    a_late_worker_changes_nothing_stored(Lands::AtItself, Full::Depth);
}

#[test]
fn a_worker_late_where_the_chunk_itself_lands_the_wave_changes_nothing_by_bytes() {
    a_late_worker_changes_nothing_stored(Lands::AtItself, Full::Bytes);
}

/// A worker that panics in a trial the Save waits for fails that Save, and no
/// other: the next ones store what they store alone.
#[test]
fn a_trial_that_panics_fails_its_save_alone() {
    let store = Store::new();
    let bases: Vec<FinalizedObject> = (0..60).map(|n| chunk(&chunk_bytes(n, 0), None)).collect();
    store.save(&bases);
    let edits: Vec<FinalizedObject> = (0..60_u64)
        .map(|n| chunk(&chunk_bytes(n, 1), Some(bases[n as usize].id())))
        .collect();
    let claimed = Arc::new(AtomicBool::new(false));
    let (seen, of) = (claimed.clone(), edits[40].id());
    let storage = Storage::new(store.0.clone()).unwrap();
    storage.set_trial_gate(Arc::new(move |id| {
        if id == of {
            seen.store(true, Ordering::SeqCst);
            panic!("a trial that panics");
        }
    }));
    let save = storage.begin_save().unwrap();
    let ended = edits
        .iter()
        .try_for_each(|object| save.accept(object.clone()))
        .and_then(|()| save.finish().map(drop));
    if claimed.load(Ordering::SeqCst) {
        let error = ended.unwrap_err();
        assert!(
            matches!(error, StorageError::Integrity("encode worker")),
            "{error:?}"
        );
    } else {
        // No worker had it: the Save's own thread made the trial.
        println!("NOT_RUN: no worker had the trial that panics");
        ended.unwrap();
    }
    let (outcome, _) = store.save(&edits);
    assert_eq!(outcome.reused + outcome.delta.prefix_selected, 60);
}

/// A Save waits for a worker that is slow with a trial it has, and stores what
/// it stores without one.
#[test]
fn a_slow_trial_is_waited_for() {
    let digest = |slow: bool| {
        let store = Store::new();
        let bases: Vec<_> = (0..60).map(|n| chunk(&chunk_bytes(n, 0), None)).collect();
        store.save(&bases);
        let storage = Storage::new(store.0.clone()).unwrap();
        if slow {
            storage.set_trial_gate(Arc::new(|_| {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }));
        }
        let save = storage.begin_save().unwrap();
        for n in 0..60_u64 {
            save.accept(chunk(&chunk_bytes(n, 1), Some(bases[n as usize].id())))
                .unwrap();
        }
        save.finish().unwrap();
        store.digest()
    };
    assert_eq!(digest(true), digest(false));
}
