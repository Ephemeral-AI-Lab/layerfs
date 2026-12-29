#![cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]

use crate::proof;

use std::process::Stdio;
use std::time::{Duration, Instant};

#[test]
#[ignore = "load: tools/run_tests.py load"]
fn twenty_cli_reads_clear_the_backlog_and_leave_management_available() {
    // the worker accepts 16 callers and runs 8; the rest wait to be accepted
    let (callers, accepted) = (20, 16);
    let home = proof::create();
    let before = proof::commits(&home);
    let mut worker = home.start();
    let initial = home.ping();
    proof::assert_reads(proof::spawn_reads(&home, 3, false));
    let warm = proof::pool(&home, 0, 0, 0);
    assert_eq!(warm.get_int("stores"), Some(1), "{warm:?}");
    assert!(proof::lease_file(&home, worker.pid()).is_file());

    #[cfg(target_os = "linux")]
    let idle_threads = proof::threads(worker.pid());

    let gate = proof::lock_store(&home);
    let reads = proof::spawn_reads(&home, callers, false);
    let full = proof::pool(&home, accepted, 8, accepted - 8);
    assert_eq!(full.get_text("state"), Some("ready"));
    assert_eq!(full.get_int("control"), Some(1));
    assert_eq!(full.get_int("stores"), Some(1));
    assert_eq!(full.get_text("generation"), initial.get_text("generation"));
    #[cfg(target_os = "linux")]
    {
        proof::wait_for("all caller sockets to connect", || {
            reads.iter().all(proof::Cli::connected).then_some(())
        });
        // Three listeners and the wake pair plus accepted ordinary sockets
        // and up to two reserved management connections.
        assert!(proof::sockets(worker.pid()) <= 5 + accepted as usize + 2);
        assert_eq!(proof::threads(worker.pid()), idle_threads);
    }
    drop(gate);

    proof::assert_reads(reads);
    let after = proof::pool(&home, 0, 0, 0);
    assert_eq!(after.get_int("stores"), Some(1));
    assert_eq!(after.get_int("pid"), Some(worker.pid()));
    assert_eq!(proof::commits(&home), before);
    home.drain();
    assert!(worker.wait(Duration::from_secs(5)).success());
    assert!(!proof::lease_file(&home, worker.pid()).exists());
}

#[test]
fn callers_queued_behind_slow_calls_wait_past_the_hello_deadline() {
    // §16.1 C7: 8 calls hold every ordinary thread past the ready
    // deadline. The queued callers have three times that long for hello.
    // Shorten both bounds together, only for these 20 callers.
    let ready = Duration::from_secs(2);
    let home = proof::create();
    let before = proof::commits(&home);
    let mut worker = home.start();
    // read only once this worker is up, or the CLI would start its own
    home.ping();
    proof::assert_reads(proof::spawn_reads(&home, 1, false));
    let gate = proof::lock_store(&home);
    let reads = proof::spawn_reads_with_ready(&home, 20, false, Some(ready));
    proof::pool(&home, 16, 8, 8);
    std::thread::sleep(ready + Duration::from_millis(500));
    let held = proof::pool(&home, 16, 8, 8);
    assert_eq!(held.get_text("state"), Some("ready"));
    drop(gate);

    proof::assert_reads(reads);
    assert_eq!(
        proof::pool(&home, 0, 0, 0).get_int("pid"),
        Some(worker.pid())
    );
    assert_eq!(proof::commits(&home), before);
    home.drain();
    assert!(worker.wait(Duration::from_secs(5)).success());
}

#[test]
fn a_caller_behind_a_wedged_worker_is_refused_before_sending() {
    // §11: a caller that gets no hello within its bound is refused
    // `Unavailable` naming the load, and nothing was sent. The bound is
    // three times the ready wait, shortened here to 1 s.
    let home = proof::create();
    let mut worker = home.start();
    // read only once this worker is up, or the CLI would start its own
    home.ping();
    proof::assert_reads(proof::spawn_reads(&home, 1, false));
    let signal = |name: &str| {
        let status = std::process::Command::new("kill")
            .args([name, &worker.pid().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    };
    signal("-STOP");
    let began = Instant::now();
    let mut read = std::process::Command::new(env!("CARGO_BIN_EXE_layerfs"))
        .args(["file", "read", "shop/api", "main", "/hello", "--json"])
        .env("LAYERFS_ROOT", crate::root::root_of(&home.paths.home))
        .env("LAYERFS_CALLER", crate::fixture::CALLER)
        .env("LAYERFS_TEST_HOST_READY_MS", "1000")
        .env_remove("LAYERFS_TRACE")
        .env_remove("LAYERFS_TRACE_STEP")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    while read.try_wait().unwrap().is_none() {
        if began.elapsed() > Duration::from_secs(15) {
            let _ = read.kill();
            signal("-CONT");
            panic!("the queued read was not bounded");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let waited = began.elapsed();
    signal("-CONT");
    let output = read.wait_with_output().unwrap();
    assert!(!output.status.success(), "{output:?}");
    let text = String::from_utf8_lossy(if output.stdout.is_empty() {
        &output.stderr
    } else {
        &output.stdout
    })
    .into_owned();
    let refusal = layerfs_home::json::parse(text.trim()).unwrap();
    assert_eq!(refusal.get_text("error"), Some("Unavailable"), "{text}");
    let message = refusal.get_text("message").unwrap_or_default();
    assert!(
        message.contains("no call thread was free within 3 s"),
        "{text}"
    );
    assert!(message.contains("no operation was sent"), "{text}");
    assert!(waited >= Duration::from_secs(3), "{waited:?}");
    // The resumed worker serves the next call.
    proof::assert_reads(proof::spawn_reads(&home, 1, false));
    home.drain();
    assert!(worker.wait(Duration::from_secs(5)).success());
}
