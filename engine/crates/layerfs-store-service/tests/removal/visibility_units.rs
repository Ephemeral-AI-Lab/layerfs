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

/// The many-path index answers every query as the linear scan does: exact
/// paths, `/`-boundary ancestors, longer markers, sibling prefixes, duplicate
/// markers at one path (the greatest frontier wins) and every serial. Each
/// linear answer comes from a fresh `Visibility` asked once, so it never
/// builds an index itself.
#[test]
fn indexed_markers_answer_as_linear_markers() {
    use layerfs_history::PathRemovalRecord;
    use layerfs_store_service::filesystem::tree::visibility::Visibility;
    let marker = |path: &str, frontier_serial| PathRemovalRecord {
        path: path.as_bytes().to_vec(),
        frontier_serial,
        removed_ms: 0,
    };
    let markers = vec![
        marker("a", 7),
        marker("a/b", 9),
        marker("a/b", 4),
        marker("", 3),
        marker("ab", 8),
        marker("c/d/e", 5),
    ];
    let indexed = Visibility::from_markers(7, markers.clone());
    // Eight frontier questions build the index; later queries read it.
    for _ in 0..8 {
        indexed.hidden_at("/a", 7);
    }
    for serial in 0..=12 {
        for path in [
            "/", "/a", "/a/b", "/a/b/c", "/a/bc", "/ab", "/c", "/c/d", "/c/d/e/f", "/x",
        ] {
            let linear = Visibility::from_markers(7, markers.clone());
            assert_eq!(
                indexed.hidden_at(path, serial),
                linear.hidden_at(path, serial),
                "hidden_at {path} at {serial}"
            );
        }
        let relatives: [&[u8]; 5] = [b"", b"a", b"a/b", b"/a", b"c/d/e"];
        for relative in relatives {
            let linear = Visibility::from_markers(7, markers.clone());
            assert_eq!(
                indexed.hidden_relative_at(relative, serial),
                linear.hidden_relative_at(relative, serial),
                "hidden_relative_at {relative:?} at {serial}"
            );
        }
    }
}
