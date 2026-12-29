#![cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]
//! Explicit drain, and idle exit with nobody asking (about 6 s: the idle
//! limit is shortened to 5 s, and what a held hello is given to 1 s). The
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
        ("LAYERFS_TEST_HOST_WORKER_IDLE_MS", 3_000),
        ("LAYERFS_TEST_HOST_INGRESS_MS", 500),
    ]);
    home.ping();
    std::thread::sleep(Duration::from_millis(1_500));
    // Both have consumed a hello, but neither sent a complete operation.
    drop(home.dial(false));
    let pending = home.dial(false);
    // The held hello expires after 0.5 s. The worker exits about 2.5 s
    // from here, including 1 s unpublished. Counting either hello as a
    // call would keep it for at least 4 s.
    assert!(worker.wait(Duration::from_millis(3_500)).success());
    drop(pending);
    assert!(last_call.elapsed() >= Duration::from_secs(3));
    assert!(home.paths.try_hold().unwrap().is_some());
    assert!(!home.paths.socket.exists());
    assert!(!home.paths.writes.exists());
    assert!(!home.paths.control.exists());
}
