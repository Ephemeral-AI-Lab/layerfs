//! A wait that a test may shorten.
use std::time::Duration;

/// `shipped`, or the shorter wait that the environment variable `name`
/// holds: a hidden one, for tests only, `LAYERFS_TEST_<WHAT>_MS`. Every
/// value but a number of milliseconds from 1 to `shipped` is ignored, so
/// no value makes a wait longer than the shipped one.
pub fn test_wait(name: &str, shipped: Duration) -> Duration {
    shorter(std::env::var(name).ok().as_deref(), shipped)
}

/// [`test_wait`] for a variable that holds `value`.
pub fn shorter(value: Option<&str>, shipped: Duration) -> Duration {
    value
        .and_then(|text| text.parse().ok())
        .map(Duration::from_millis)
        .filter(|wait| !wait.is_zero() && *wait <= shipped)
        .unwrap_or(shipped)
}
