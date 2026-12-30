//! The Windows foreground owner observes one result on its original process.
#![cfg(windows)]
use layerfs_os::process::wait;
use std::time::{Duration, Instant};

#[test]
fn a_final_status_or_an_error_wins_over_the_deadline() {
    let end = Instant::now();
    let status: Result<Option<i32>, i32> = wait(end, Duration::ZERO, || Ok(Some(42)));
    assert_eq!(status, Ok(Some(42)));
    let error: Result<Option<i32>, i32> = wait(end, Duration::ZERO, || Err(23));
    assert_eq!(error, Err(23));
}

#[test]
fn a_pending_child_reaches_the_deadline_without_a_second_observation() {
    let mut checks = 0;
    let pending: Result<Option<i32>, i32> = wait(Instant::now(), Duration::ZERO, || {
        checks += 1;
        Ok(None)
    });
    assert_eq!(pending, Ok(None));
    assert_eq!(checks, 1);
}
