//! Wall time for persisted timestamps. Deadlines use a monotonic clock.
use std::time::{SystemTime, UNIX_EPOCH};

/// Milliseconds since the Unix epoch, or zero for a clock before it.
fn millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

/// Signed record timestamp, saturated at the largest representable value.
pub fn now_ms() -> i64 {
    millis().min(i64::MAX as u128) as i64
}

/// Milliseconds for records that historically cast the unsigned count to i64.
pub fn wrapping_ms() -> i64 {
    millis() as i64
}
