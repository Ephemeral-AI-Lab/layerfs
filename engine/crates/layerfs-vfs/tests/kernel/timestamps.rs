//! SETATTR's modification time: every instant of a signed 64-bit second and a
//! nanosecond in `[0, 10^9)` converts exactly, `(i64::MIN, 0)` included.
use layerfs_vfs::{requests::write::time, Time};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The instant `seconds + nanoseconds / 10^9`, built without `time`.
fn instant(seconds: i64, nanoseconds: u32) -> SystemTime {
    let whole = if seconds < 0 {
        UNIX_EPOCH.checked_sub(Duration::from_secs(seconds.unsigned_abs()))
    } else {
        UNIX_EPOCH.checked_add(Duration::from_secs(seconds.unsigned_abs()))
    };
    whole
        .and_then(|whole| whole.checked_add(Duration::from_nanos(nanoseconds.into())))
        .unwrap()
}

#[test]
fn converts_every_signed_second_exactly() {
    for (seconds, nanoseconds) in [
        (i64::MIN, 0),
        (i64::MIN, 1),
        (i64::MIN, 999_999_999),
        (i64::MIN + 1, 0),
        (-2, 800_000_000),
        (-1, 0),
        (-1, 999_999_999),
        (0, 0),
        (0, 1),
        (1_600_000_000, 123_456_789),
        (i64::MAX, 999_999_999),
    ] {
        assert_eq!(
            time(instant(seconds, nanoseconds)),
            Some(Time {
                seconds,
                nanoseconds,
            }),
            "({seconds}, {nanoseconds})"
        );
    }
}
