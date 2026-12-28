//! The hidden-path filter's contract (#1699): a hidden name is a relative
//! path. A `hid` with a leading `/` matches nothing rather than matching
//! wrongly, so a marker that arrives un-normalized fails safe (the path is
//! listed as it always was) instead of failing silent (the bind's own
//! whiteout listed as a user change).
use layerfs_daemon::workspace::is_hidden;

#[test]
fn a_leading_slash_hidden_name_matches_nothing() {
    assert!(!is_hidden("/keep", "/keep"));
    assert!(!is_hidden("/keep/inner", "/keep"));
    assert!(!is_hidden("/other", "/keep"));
    // The normalized form still matches: the guard rejects only the
    // un-normalized shape.
    assert!(is_hidden("/keep", "keep"));
    assert!(is_hidden("/keep/inner", "keep"));
    assert!(!is_hidden("/keepx", "keep"));
    assert!(!is_hidden("keep", "keep"));
}
