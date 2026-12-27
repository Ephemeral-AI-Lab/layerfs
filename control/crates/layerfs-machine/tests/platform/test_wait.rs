//! A hidden test variable can only shorten a wait.
use layerfs_machine::shorter;
use std::time::Duration;

#[test]
fn only_a_number_from_one_to_the_shipped_wait_is_taken() {
    let shipped = Duration::from_secs(10);
    assert_eq!(shorter(None, shipped), shipped);
    for ignored in [
        "",
        " ",
        "0",
        "-1",
        "+",
        "1.5",
        "2s",
        " 5",
        "0x10",
        "10001",
        "18446744073709551616",
    ] {
        assert_eq!(shorter(Some(ignored), shipped), shipped, "{ignored:?}");
    }
    for (taken, ms) in [
        ("1", 1),
        ("2000", 2_000),
        ("9999", 9_999),
        ("10000", 10_000),
    ] {
        assert_eq!(
            shorter(Some(taken), shipped),
            Duration::from_millis(ms),
            "{taken}"
        );
    }
}
