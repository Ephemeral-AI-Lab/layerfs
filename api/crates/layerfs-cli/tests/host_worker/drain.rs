#![cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]
//! Explicit drain, and idle exit with nobody asking (about 10 s: the idle
//! limit is shortened to 8 s, and what a held hello is given to 2 s). The
//! other idle cases are in `idle.rs`.

use crate::fixture;

use fixture::Fixture;
use std::time::{Duration, Instant};

#[test]
fn management_drains_independently_of_full_ordinary_pool() {
    let home = Fixture::new();
    let mut worker = home.start();
    // Each stream has received its hello. All eight ordinary threads are
    // waiting for these connections, with no operation admitted yet.
    let connections: Vec<_> = (0..8).map(|_| home.dial(false)).collect();
    let ping = home.ping();
    assert_eq!(ping.get_int("ordinary"), Some(8));

    home.drain();
    assert!(home.paths.try_hold().unwrap().is_none());
    for connection in connections {
        let refusal = connection.request("store.call");
        assert_eq!(
            refusal.get("error").unwrap().get_text("code"),
            Some("Unavailable")
        );
        assert!(refusal
            .get("error")
            .unwrap()
            .get_text("message")
            .unwrap()
            .contains("draining"));
    }
    assert!(worker.wait(Duration::from_secs(5)).success());
    assert!(home.paths.try_hold().unwrap().is_some());
    assert!(!home.paths.socket.exists());
    assert!(!home.paths.writes.exists());
    assert!(!home.paths.control.exists());
}

#[test]
fn idle_worker_releases_endpoints_even_after_abandoned_hellos() {
    let home = Fixture::new();
    let last_call = Instant::now();
    let mut worker = home.start_with_waits(&[
        ("LAYERFS_TEST_HOST_WORKER_IDLE_MS", 8_000),
        ("LAYERFS_TEST_HOST_INGRESS_MS", 2_000),
    ]);
    home.ping();
    std::thread::sleep(Duration::from_secs(4));
    // Both have consumed a hello, but neither sent a complete operation.
    drop(home.dial(false));
    let pending = home.dial(false);
    // The held one is dropped after its 2 s, well before the idle limit, and
    // nothing wakes the worker after that: it looks at its idle time by
    // itself, and exits 1 s after it, about 5.5 s from here. Either of them
    // counted as a call would keep it 9 s from here.
    assert!(worker.wait(Duration::from_millis(7_300)).success());
    drop(pending);
    assert!(last_call.elapsed() >= Duration::from_secs(8));
    assert!(home.paths.try_hold().unwrap().is_some());
    assert!(!home.paths.socket.exists());
    assert!(!home.paths.writes.exists());
    assert!(!home.paths.control.exists());
}
