//! An empty Commit id given to a write's guard (`--expected ""`,
//! `--unchanged-since ""`, as a failed shell lookup leaves it) is refused
//! `InvalidInput` before a route is chosen: nothing is sent to the host
//! worker, streamed input included, and nothing is committed. The direct
//! route's refusal is the library's (`layerfs-api` `file_family`).
#![cfg(all(feature = "machine", any(target_os = "macos", target_os = "linux")))]

use crate::writes::*;
use layerfs_home::json;

const NOT_AN_ID: &str = "`` is not a Commit id: give its 66 characters, or a prefix of 8 or more";

/// Each write with each empty guard, refused and not routed.
fn refuse_every_empty_guard(path: &std::path::Path) {
    let changes: &[u8] = br#"[{"op":"write","path":"/z","content":"z\n"}]"#;
    let calls: [(&[&str], &[u8]); 6] = [
        (
            &["file", "write", "shop/api", "work", "/hello"],
            b"streamed\n",
        ),
        (
            &[
                "file",
                "edit",
                "shop/api",
                "work",
                "/hello",
                "--old-string",
                "hello",
                "--new-string",
                "bye",
            ],
            b"",
        ),
        (&["file", "rm", "shop/api", "work", "/hello"], b""),
        (&["file", "mv", "shop/api", "work", "/hello", "/moved"], b""),
        (
            &["file", "cp", "shop/api", "work", "/hello", "/copied"],
            b"",
        ),
        (&["file", "apply", "shop/api", "work"], changes),
    ];
    let routed_before = routed(path);
    for (words, stdin) in calls {
        for guard in ["--expected", "--unchanged-since"] {
            let mut words = words.to_vec();
            words.extend([guard, "", "-m", "guarded"]);
            let answer = refused(path, &words, stdin, "InvalidInput");
            assert!(json::print(&answer).contains(NOT_AN_ID), "{answer:?}");
        }
    }
    let cp = [
        "file", "cp", "shop/api", "work", "/hello", "/c", "--from", "",
    ];
    refused(path, &cp, b"", "InvalidInput");
    assert_eq!(
        routed(path),
        routed_before,
        "an empty guard reached the worker"
    );
}

#[test]
fn an_empty_guard_is_refused_before_the_worker_route() {
    let home = prepare(&["work"]);
    warm(&home);
    let path = &home.paths.home;
    let before = commits(path, "shop/api", "work");
    refuse_every_empty_guard(path);
    assert_eq!(commits(path, "shop/api", "work"), before);
    assert_eq!(read(path, "work", "/hello"), "hello\n");
    // the same write with its guard given reaches the worker and commits
    let head = ok(path, &["branch", "get", "shop/api", "work"], b"");
    let head = head.get_text("commit").unwrap().to_owned();
    let words = [
        "file",
        "write",
        "shop/api",
        "work",
        "/hello",
        "--expected",
        &head,
    ];
    let routed_before = routed(path);
    let answer = ok(path, &words, b"guarded\n");
    assert_eq!(answer.get_text("outcome"), Some("committed"), "{answer:?}");
    assert_eq!(routed(path), routed_before + 1);
    assert_eq!(commits(path, "shop/api", "work"), before + 1);
    drain(&home);
}
