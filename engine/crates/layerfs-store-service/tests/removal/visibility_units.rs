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

/// A `Visibility` asked many questions answers each one as a fresh one asked
/// once (a linear scan): before, at and after the question that builds its
/// index, for doubled, leading and trailing slashes, a longer marker, a
/// sibling's prefix and duplicate markers in any order, and from several
/// threads at once. The marker table is the one of pull request #1412.
#[test]
fn answers_stay_linear_across_the_question_that_builds_the_index() {
    use layerfs_history::PathRemovalRecord;
    use layerfs_store_service::filesystem::tree::visibility::Visibility;
    let markers: Vec<_> = [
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
    .into_iter()
    .map(|(path, frontier_serial)| PathRemovalRecord {
        path: path.as_bytes().to_vec(),
        frontier_serial,
        removed_ms: 0,
    })
    .collect();
    let paths: Vec<&str> = "/ /a /a/ /a/b /a//b /a//b/c /a/b/c /a/b/c/d /a/b/c/d/e /ab /a/bc \
        /dup /dup/x //a //z /other /dir/sub /dir/sub/file /dir/sub/file/extra"
        .split(' ')
        .collect();
    let linear =
        |path: &str, serial| Visibility::from_markers(0, markers.clone()).hidden_at(path, serial);
    // Every path takes a turn at each question before, at and after the build.
    for first in 0..paths.len() {
        let seen = Visibility::from_markers(0, markers.clone());
        for (question, path) in paths.iter().cycle().skip(first).take(24).enumerate() {
            let serial = (question % 13) as u64;
            assert_eq!(
                seen.hidden_at(path, serial),
                linear(path, serial),
                "{path:?} at {serial}, question {question}"
            );
        }
    }
    let shared = Visibility::from_markers(0, markers.clone());
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                for path in &paths {
                    for serial in 0..=12 {
                        assert_eq!(shared.hidden_at(path, serial), linear(path, serial));
                    }
                }
            });
        }
    });
    for (path, frontier) in [
        ("/dup", Some(9)),
        ("/a/", Some(11)),
        ("/a//b/c", Some(11)),
        ("//z", Some(4)),
        ("/ab", Some(12)),
        ("/a/bc", Some(6)),
        ("/other", None),
        ("/", None),
    ] {
        assert_eq!(shared.hidden(path), frontier, "{path}");
    }
}
