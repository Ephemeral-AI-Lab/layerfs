//! The `layerfs` command once its answer is written in full (stopfix v1
//! item 5, owner decision I2): a second `SIGINT` or `SIGTERM` then changes
//! neither the exit code nor the output. The command parks at its
//! `layerfs:Answered` point, which it reaches right after its answer's last
//! write (layerfs-project#373 N2: no later). And a signal wait that fails
//! (the test point `layerfs:WaitFails`) is reported, and leaves neither
//! signal blocked (N7): one then ends the call with exit 3 until its answer
//! is written, and changes nothing after (#373 review 7).
use crate::fixture::call;
use crate::gate::{park, park_at, park_named};
use layerfs_home::json;
use nix::sys::signal::Signal;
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

/// The points of a call whose signal wait fails from its start, parked
/// while the call runs (before its Init's install, so before its answer).
fn running_with_a_failed_wait(first: Option<&str>) -> Vec<String> {
    let points = ["project.init:BeforeInstall", "layerfs:WaitFails"];
    first.into_iter().chain(points).map(str::to_owned).collect()
}

/// N7 and #373 review 7: the signal thread's wait fails from its start.
/// The command says so on stderr, and a `SIGTERM` sent while the call runs
/// ends it at once with exit 3, outcome unknown, instead of staying
/// blocked for the rest of the call or ending it by the signal's default
/// action.
#[test]
fn a_failed_signal_wait_is_reported_and_a_signal_still_ends_the_call() {
    a_signal_after_a_failed_wait_exits_3(Signal::SIGTERM);
}

/// #373 review 7: a `SIGINT` alike, which by its default action a shell
/// would show as 130, the code of a clean `Stopped`.
#[test]
fn a_sigint_after_a_failed_wait_exits_3_not_130() {
    a_signal_after_a_failed_wait_exits_3(Signal::SIGINT);
}

fn a_signal_after_a_failed_wait_exits_3(signal: Signal) {
    let tag = format!("{signal}").to_lowercase();
    let home = crate::common::tempdir(&format!("stage-waitfails-{tag}-home"));
    let src = crate::common::tempdir(&format!("stage-waitfails-{tag}-src"));
    std::fs::write(src.join("a.txt"), b"answered\n").unwrap();
    call(&home, &["home", "init"]);
    call(&home, &["store", "create", "s"]);
    let words = ["project", "init", "s/p", src.to_str().unwrap()];
    let mut parked = park_named(&home, &words, &running_with_a_failed_wait(None));
    parked.send(signal);
    // bounded: a signal that stays blocked never ends it
    let until = Instant::now() + Duration::from_secs(10);
    while !parked.gone() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        parked.gone(),
        "{signal} stayed blocked after the signal wait failed"
    );
    let ended = parked.ended();
    assert_eq!(ended.status.code(), Some(3), "{ended:?}");
    assert!(
        ended
            .stderr
            .contains("layerfs: waiting for SIGINT and SIGTERM failed"),
        "the failed wait was not reported: {ended:?}"
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&src);
}

/// #373 review 7: once the answer is written, a signal after a failed
/// wait changes neither the exit code nor the output, as with a working
/// wait (I2). The call parks after its answer (`layerfs:Answered`).
#[test]
fn a_signal_after_the_answer_changes_nothing_when_the_wait_failed() {
    let home = crate::common::tempdir("stage-waitfails-answered-home");
    let src = crate::common::tempdir("stage-waitfails-answered-src");
    std::fs::write(src.join("a.txt"), b"answered\n").unwrap();
    call(&home, &["home", "init"]);
    call(&home, &["store", "create", "s"]);
    let words = ["project", "init", "s/p", src.to_str().unwrap()];
    let mut parked = park_at(&home, &words, "layerfs", &["Answered", "WaitFails"]);
    parked.send(Signal::SIGTERM);
    // the signal is taken on the signal thread, which is not parked
    std::thread::sleep(Duration::from_millis(200));
    assert!(!parked.gone(), "a signal after the answer ended the call");
    parked.go();
    let ended = parked.ended();
    assert_eq!(ended.status.code(), Some(0), "{ended:?}");
    let answer = json::parse(ended.stdout.trim()).expect("the answer, in full");
    assert!(answer.get("commit").is_some(), "{answer:?}");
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
/// process only after the failure is reported, with exit 3 (#373 review
/// 7). The signal thread parks just before its wait fails
/// (`layerfs:BeforeWaitFails`), the call before its Init's install (so it
/// cannot end first); the `SIGTERM` sent then stays pending until the
/// signals are unblocked.
#[test]
fn a_signal_pending_when_the_wait_fails_ends_the_call_after_the_report() {
    let home = crate::common::tempdir("stage-waitfails-pending-home");
    let src = crate::common::tempdir("stage-waitfails-pending-src");
    std::fs::write(src.join("a.txt"), b"answered\n").unwrap();
    call(&home, &["home", "init"]);
    call(&home, &["store", "create", "s"]);
    let words = ["project", "init", "s/p", src.to_str().unwrap()];
    let points = running_with_a_failed_wait(Some("layerfs:BeforeWaitFails"));
    let mut parked = park_named(&home, &words, &points);
    parked.send(Signal::SIGTERM);
    parked.go();
    let ended = parked.ended();
    assert_eq!(ended.status.code(), Some(3), "{ended:?}");
    assert!(
        ended
            .stderr
            .contains("layerfs: waiting for SIGINT and SIGTERM failed"),
        "the pending signal ended the call before the failed wait was reported: {ended:?}"
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&src);
}
