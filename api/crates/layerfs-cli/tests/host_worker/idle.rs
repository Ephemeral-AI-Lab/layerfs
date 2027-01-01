#![cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]
//! Idle exit, with the worker's idle limit shortened: under management
//! polling (about 5 s) and with callers waiting at the mark (about 7 s).

use crate::fixture;
use crate::proof;

use fixture::Fixture;
use layerfs_store::admin::host_worker::server;
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

/// The idle limit of the workers here.
const IDLE: Duration = Duration::from_secs(4);

fn start(home: &Fixture) -> fixture::Worker {
    home.start_with("LAYERFS_TEST_HOST_WORKER_IDLE_MS", IDLE.as_millis() as u64)
}

#[test]
fn a_worker_is_shipped_with_a_sixty_second_idle_limit() {
    assert_eq!(server::IDLE, Duration::from_secs(60));
    assert_eq!(server::IDLE_CHECK, Duration::from_secs(5));
    assert_eq!(server::INGRESS, Duration::from_secs(5));
}

#[test]
fn management_polling_does_not_keep_an_idle_worker_alive() {
    // §8.3/§12: a doctor or `machine get --live` ping observes the worker;
    // only calls keep it warm.
    let home = Fixture::new();
    let began = Instant::now();
    let mut worker = start(&home);
    home.ping();
    while began.elapsed() < Duration::from_secs(12) && home.paths.control.exists() {
        if catch_unwind(AssertUnwindSafe(|| home.ping())).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    // well under a new idle limit after the last ping
    assert!(worker.wait(Duration::from_secs(3)).success());
    assert!(began.elapsed() >= IDLE);
    assert!(!home.paths.socket.exists());
}

#[test]
fn connections_waiting_at_the_idle_mark_keep_the_worker_accepting() {
    // Ordinary connections that are accepted but not yet admitted span the
    // idle mark, so the worker must not drain under them.
    let home = proof::create();
    let mut worker = start(&home);
    home.ping();
    let began = Instant::now();
    std::thread::sleep(IDLE / 2);
    let mut waiting = VecDeque::new();
    while began.elapsed() < IDLE + Duration::from_secs(2) {
        waiting.push_back(home.dial(false));
        if waiting.len() > 3 {
            waiting.pop_front();
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let ping = home.ping();
    assert_eq!(ping.get_text("state"), Some("ready"));

    // Once they close, the idle worker first removes its socket names, then
    // exits. A call made then finds no endpoint and runs direct (#833); it
    // is never reset in a dying listen queue. Once the old worker is gone
    // the next call starts the next worker in the background.
    drop(waiting);
    // (sooner than an idle limit counted from the last of them)
    let removed = Instant::now() + IDLE * 2 / 3;
    while home.paths.socket.exists() {
        assert!(Instant::now() < removed, "the idle worker kept its socket");
        std::thread::sleep(Duration::from_millis(20));
    }
    proof::assert_reads(proof::spawn_reads(&home, 1, false));
    assert!(worker.wait(Duration::from_secs(10)).success());
    proof::assert_reads(proof::spawn_reads(&home, 1, false));
    let next = home.ping();
    assert_ne!(next.get_int("pid"), Some(worker.pid()));
    home.drain();
    proof::wait_for("the next worker to release its lock", || {
        home.paths.try_hold().unwrap()
    });
}
