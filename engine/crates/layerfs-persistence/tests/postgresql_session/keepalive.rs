//! A quiet connection to a Store asks after a minute whether the server is
//! still there; what the URL says wins (layerfs-project#544).
use layerfs_persistence::internals::postgresql_keepalives;
use std::time::Duration;

#[test]
fn a_quiet_connection_sends_keepalives_as_the_url_says_or_after_a_minute() {
    let seconds = Duration::from_secs;
    for (query, expected) in [
        ("", (true, seconds(60), Some(seconds(10)))),
        ("?connect_timeout=3", (true, seconds(60), Some(seconds(10)))),
        (
            "?keepalives_idle=7200",
            (true, seconds(7200), Some(seconds(10))),
        ),
        (
            "?keepalives_interval=5",
            (true, seconds(60), Some(seconds(5))),
        ),
        ("?keepalives=0", (false, seconds(60), Some(seconds(10)))),
    ] {
        let url = format!("postgres://someone@db.example/store{query}");
        assert_eq!(postgresql_keepalives(&url), expected, "{query}");
    }
}
