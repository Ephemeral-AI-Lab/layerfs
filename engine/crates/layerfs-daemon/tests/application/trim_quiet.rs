//! When the daemon gives freed memory back (layerfs-project#352): once per
//! burst of Commits and unmounts, after it stays quiet, and by the longest
//! wait under a steady stream. The loop runs with short periods and a
//! counting trim; every wait is bounded. A burst's notes come `STILL / 20`
//! apart, so only a scheduler stall of over 230 ms could end it early.
use layerfs_daemon::application::internals::{trim_after_quiet, Quiet};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

const STILL: Duration = Duration::from_millis(250);

fn started(longest: Duration) -> (Arc<Quiet>, Arc<AtomicUsize>) {
    let quiet = Arc::new(Quiet::default());
    let trims = Arc::new(AtomicUsize::new(0));
    let (watched, counted) = (quiet.clone(), trims.clone());
    thread::spawn(move || {
        trim_after_quiet(&watched, STILL, longest, || {
            counted.fetch_add(1, Ordering::SeqCst);
            true
        })
    });
    (quiet, trims)
}

/// Waits until `trims` reaches `want`, failing after `within`.
fn trims_reach(trims: &AtomicUsize, want: usize, within: Duration) {
    let until = Instant::now() + within;
    while trims.load(Ordering::SeqCst) < want {
        let now = trims.load(Ordering::SeqCst);
        assert!(Instant::now() < until, "{now} trims, want {want}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn nothing_noted_trims_nothing_and_a_burst_trims_once() {
    let (quiet, trims) = started(Duration::from_secs(60));
    thread::sleep(STILL * 2);
    assert_eq!(trims.load(Ordering::SeqCst), 0);
    for _ in 0..5 {
        quiet.note();
        thread::sleep(STILL / 20);
    }
    assert_eq!(trims.load(Ordering::SeqCst), 0, "trimmed before quiet");
    trims_reach(&trims, 1, Duration::from_secs(5));
    thread::sleep(STILL * 2);
    assert_eq!(trims.load(Ordering::SeqCst), 1);
    quiet.note();
    trims_reach(&trims, 2, Duration::from_secs(5));
}

#[test]
fn steady_notes_still_trim_by_the_longest_wait() {
    let longest = STILL * 2;
    let (quiet, trims) = started(longest);
    let until = Instant::now() + longest * 3;
    while Instant::now() < until && trims.load(Ordering::SeqCst) < 2 {
        quiet.note();
        thread::sleep(STILL / 4);
    }
    let done = trims.load(Ordering::SeqCst);
    assert!(done >= 2, "{done} trims under steady notes");
}
