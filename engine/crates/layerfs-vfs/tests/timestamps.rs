#![cfg(target_os = "linux")]

use layerfs_vfs::{requests::write::time, Time};
use std::time::{Duration, UNIX_EPOCH};

#[test]
fn converts_the_minimum_signed_timestamp() {
    let duration = Duration::from_secs(i64::MIN.unsigned_abs());
    let instant = UNIX_EPOCH.checked_sub(duration).unwrap();
    assert_eq!(
        time(instant),
        Some(Time {
            seconds: i64::MIN,
            nanoseconds: 0,
        })
    );
}
