//! A test of a wait this process would read from its environment: the test
//! runs again in a process of its own, with the hidden variable that
//! shortens the wait (`layerfs_machine::test_wait`), so no other test of
//! this process sees it.
use std::process::Command;

const AGAIN: &str = "LAYERFS_TEST_SHORTENED";

/// Whether this process is the one with the shortened waits: the test goes
/// on there. Elsewhere it runs `test` (its full name) again with each of
/// `waits` (a variable and its milliseconds) and checks that it passed.
pub fn shortened(test: &str, waits: &[(&str, u64)]) -> bool {
    if std::env::var(AGAIN).as_deref() == Ok(test) {
        return true;
    }
    let mut again = Command::new(std::env::current_exe().unwrap());
    again
        .args(["--exact", test, "--test-threads", "1", "--nocapture"])
        .env(AGAIN, test);
    for (name, ms) in waits {
        again.env(name, ms.to_string());
    }
    let ran = again.output().unwrap();
    let out = String::from_utf8_lossy(&ran.stdout);
    let err = String::from_utf8_lossy(&ran.stderr);
    println!("{out}{err}");
    // a name that matches no test passes too, with none run
    assert!(
        ran.status.success() && out.contains("test result: ok. 1 passed"),
        "{test} failed with its waits shortened: {}",
        ran.status
    );
    false
}
