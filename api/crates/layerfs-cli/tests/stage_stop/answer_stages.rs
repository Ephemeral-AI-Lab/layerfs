//! The `layerfs` command once its answer is written in full (stopfix v1
//! item 5, owner decision I2): a second `SIGINT` or `SIGTERM` then changes
//! neither the exit code nor the output. The command parks at its
//! `layerfs:Answered` point, which it reaches right after its answer's last
//! write (layerfs-project#373 N2: no later). And a signal wait that fails
//! (the test point `layerfs:WaitFails`) is reported, and leaves neither
//! signal blocked (N7).
use crate::fixture::call;
use crate::gate::{park, park_at};
use layerfs_home::json;
use nix::sys::signal::Signal;
use std::os::unix::process::ExitStatusExt;
use std::time::{Duration, Instant};

#[test]
fn answered_then_a_second_signal_keeps_the_code_and_the_output() {
    for (which, tag) in [(Signal::SIGINT, "int"), (Signal::SIGTERM, "term")] {
        let home = crate::common::tempdir(&format!("stage-answered-{tag}-home"));
        let src = crate::common::tempdir(&format!("stage-answered-{tag}-src"));
        std::fs::write(src.join("a.txt"), b"answered\n").unwrap();
        call(&home, &["home", "init"]);
        call(&home, &["store", "create", "s"]);
        let words = ["project", "init", "s/p", src.to_str().unwrap()];
        let mut parked = park(&home, &words, "layerfs", "Answered");
        parked.send(which);
        std::thread::sleep(Duration::from_millis(200));
        parked.send(which);
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            !parked.gone(),
            "{tag}: a second signal after the answer ended the process"
        );
        parked.go();
        let ended = parked.ended();
        assert_eq!(ended.status.code(), Some(0), "{tag}: {ended:?}");
        let answer = json::parse(ended.stdout.trim())
            .unwrap_or_else(|e| panic!("{tag}: the answer is cut: {e:?}: {ended:?}"));
        assert!(answer.get("commit").is_some(), "{tag}: {answer:?}");
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&src);
    }
}

/// N7: the signal thread's wait fails from its start. The command says so
/// on stderr, and a `SIGTERM` sent later ends it at once, by the signal,
/// instead of staying blocked for the rest of the call (here, a call
/// parked after its answer).
#[test]
fn a_failed_signal_wait_is_reported_and_a_signal_still_ends_the_call() {
    let home = crate::common::tempdir("stage-waitfails-home");
    let src = crate::common::tempdir("stage-waitfails-src");
    std::fs::write(src.join("a.txt"), b"answered\n").unwrap();
    call(&home, &["home", "init"]);
    call(&home, &["store", "create", "s"]);
    let words = ["project", "init", "s/p", src.to_str().unwrap()];
    let mut parked = park_at(&home, &words, "layerfs", &["Answered", "WaitFails"]);
    parked.send(Signal::SIGTERM);
    // bounded: a signal that stays blocked never ends it
    let until = Instant::now() + Duration::from_secs(10);
    while !parked.gone() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        parked.gone(),
        "SIGTERM stayed blocked after the signal wait failed"
    );
    let ended = parked.ended();
    assert_eq!(ended.status.signal(), Some(15), "{ended:?}");
    assert!(
        ended
            .stderr
            .contains("layerfs: waiting for SIGINT and SIGTERM failed"),
        "the failed wait was not reported: {ended:?}"
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&src);
}

/// #373 review F10: a signal already pending when the wait fails ends the
/// process only after the failure is reported. The signal thread parks
/// just before its wait fails (`layerfs:BeforeWaitFails`), the call after
/// its answer (`layerfs:Answered`, so it cannot end first); the `SIGTERM`
/// sent then stays pending until the signals are unblocked.
#[test]
fn a_signal_pending_when_the_wait_fails_ends_the_call_after_the_report() {
    let home = crate::common::tempdir("stage-waitfails-pending-home");
    let src = crate::common::tempdir("stage-waitfails-pending-src");
    std::fs::write(src.join("a.txt"), b"answered\n").unwrap();
    call(&home, &["home", "init"]);
    call(&home, &["store", "create", "s"]);
    let words = ["project", "init", "s/p", src.to_str().unwrap()];
    let points = ["BeforeWaitFails", "Answered", "WaitFails"];
    let mut parked = park_at(&home, &words, "layerfs", &points);
    parked.send(Signal::SIGTERM);
    parked.go();
    let ended = parked.ended();
    assert_eq!(ended.status.signal(), Some(15), "{ended:?}");
    assert!(
        ended
            .stderr
            .contains("layerfs: waiting for SIGINT and SIGTERM failed"),
        "the pending signal ended the call before the failed wait was reported: {ended:?}"
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&src);
}
