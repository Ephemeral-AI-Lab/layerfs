//! The `project.hide_path` visibility filter's marker-read classification,
//! moved out of `read/visibility.rs`: product source holds no tests (the
//! product-boundary guard).

use layerfs_history::HistoryError;
use layerfs_store_service::filesystem::tree::visibility::unsupported;
use layerfs_store_service::store::PortError;
use std::sync::Arc;

/// A provider without the marker bodies sees none; every other read failure
/// is a refusal, never an empty marker set (fail closed).
#[test]
fn only_unsupported_marker_reads_mean_no_markers() {
    assert!(unsupported(&Arc::new(PortError::History(
        HistoryError::Unsupported("path_removals")
    ))));
    assert!(!unsupported(&Arc::new(PortError::History(
        HistoryError::Busy
    ))));
    assert!(!unsupported(&Arc::new(PortError::Poisoned)));
}

/// The #818 seam: markers already in memory filter exactly as read ones do.
/// The governing frontier is the maximum over the path and its `/`-boundary
/// ancestors, and it hides an entry at a node whose serial is at or below it.
#[test]
fn markers_in_memory_filter_as_read_ones() {
    use layerfs_history::PathRemovalRecord;
    use layerfs_store_service::filesystem::tree::visibility::Visibility;
    let marker = |path: &str, frontier_serial| PathRemovalRecord {
        path: path.as_bytes().to_vec(),
        frontier_serial,
        removed_ms: 0,
    };
    let seen = Visibility::from_markers(7, vec![marker("a", 7), marker("a/b", 9)]);
    assert_eq!(seen.serial(), 7);
    assert_eq!(seen.hidden("/a"), Some(7));
    assert_eq!(seen.hidden("/a/b/c"), Some(9));
    assert_eq!(seen.hidden("/ab"), None, "a sibling with a shared prefix");
    assert_eq!(seen.hidden("/"), None);
    assert_eq!(seen.hidden_at("/a", 8), None, "a later node sees the path");
    assert_eq!(seen.hidden_at("/a/b", 8), Some(9));
    let none = Visibility::from_markers(0, Vec::new());
    assert_eq!((none.serial(), none.hidden("/a")), (0, None));
}

/// An indexed `Visibility` answers as a linear scan of the same markers: for
/// the path itself, an ancestor, a longer marker, a sibling that shares a
/// prefix, duplicate markers, the empty marker and repeated slashes, at every
/// serial (#419).
#[test]
fn indexed_markers_answer_as_linear_markers() {
    use layerfs_history::PathRemovalRecord;
    use layerfs_store_service::filesystem::tree::visibility::Visibility;
    let marker = |path: &str, frontier_serial| PathRemovalRecord {
        path: path.as_bytes().to_vec(),
        frontier_serial,
        removed_ms: 0,
    };
    let markers = [
        ("", 4),
        ("a", 6),
        ("a/", 11),
        ("a/b", 8),
        ("a//b", 10),
        ("a/b/c/d", 5),
        ("ab", 12),
        ("a/bc", 3),
        ("dup", 3),
        ("dup", 9),
        ("dup", 5),
        ("dir/sub", 2),
        ("dir/sub/file", 7),
    ]
    .map(|(path, frontier_serial)| marker(path, frontier_serial))
    .to_vec();
    let paths = "/ /a /a/ /a/b /a//b /a//b/c /a/b/c /a/b/c/d /a/b/c/d/e /ab /a/bc /dup /dup/x \
        //a //z /other /dir/sub /dir/sub/file /dir/sub/file/extra";
    let linear = Visibility::from_markers(0, markers.clone());
    let mut indexed = Visibility::from_markers(0, markers);
    indexed.index();
    indexed.index();
    for path in std::iter::once("").chain(paths.split(' ')) {
        let relative = path.strip_prefix('/').unwrap_or(path).as_bytes();
        for serial in 0..=12 {
            assert_eq!(
                indexed.hidden_at(path, serial),
                linear.hidden_at(path, serial),
                "{path:?} at {serial}"
            );
            assert_eq!(
                indexed.hidden_relative_at(relative, serial),
                linear.hidden_relative_at(relative, serial),
                "{path:?} relative at {serial}"
            );
        }
        assert_eq!(indexed.hidden(path), linear.hidden(path), "{path:?}");
    }
    assert_eq!(indexed.hidden("/dup"), Some(9), "the highest of duplicates");
    assert_eq!(indexed.hidden("/a/"), Some(11), "a non-root trailing slash");
    assert_eq!(indexed.hidden("/a//b/c"), Some(11), "repeated slashes");
    assert_eq!(indexed.hidden("//z"), Some(4), "the empty marker");
    assert_eq!(indexed.hidden("/ab"), Some(12), "a sibling's shared prefix");
    assert_eq!(indexed.hidden("/a/bc"), Some(6), "the ancestor's frontier");
    assert_eq!(indexed.hidden("/"), None, "the root is never hidden");
    assert_eq!(indexed.hidden_at("/a/bc", 7), None, "a serial above it");
    let mut none = Visibility::from_markers(0, Vec::new());
    none.index();
    none.index();
    assert_eq!(none.hidden("/a"), None);
}
