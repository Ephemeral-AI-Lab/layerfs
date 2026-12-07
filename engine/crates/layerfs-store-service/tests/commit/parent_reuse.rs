//! #344: a base file the Workspace emptied and rewrote as appends reuses a
//! saved root with the same bytes instead of chunking it again. The overlay
//! follows the file from empty and captures its whole-content digest, the
//! Commit looks the digest up among the recorded ones and reuses the stored
//! root on a hit, recording the pair on a miss. A rewrite with different
//! bytes misses and is chunked as before. Only files at or above the
//! small-file floor (#768, 128 KiB by default) take part: a smaller file's
//! pair is never recorded and answers no reuse. Each constructed file is a
//! `file` timing node of the Commit; a reused root runs none.
use crate::live;
use crate::support;

use layerfs_store_service::store::{BoundWorkspace, CommitFailure, CommitOptions, CommitSuccess};
use layerfs_store_service::telemetry::Recording;
use layerfs_telemetry::timer::TimingNode;
use support::Change;

type Committed = Result<CommitSuccess, Box<CommitFailure>>;

/// Above the small-file floor, so the pair (digest, length) -> root is
/// recorded and asked for.
const BYTES: usize = 140_000;

/// Deterministic ASCII content, so the committed text compares as a string.
fn content() -> Vec<u8> {
    (0..BYTES).map(|i| b'a' + (i % 26) as u8).collect()
}

/// `content` shifted by one letter, of the same length.
fn shifted() -> Vec<u8> {
    content()
        .into_iter()
        .map(|b| if b == b'z' { b'a' } else { b + 1 })
        .collect()
}

fn fixture(label: &str) -> support::Fixture {
    let bytes = content();
    let fixture = support::Fixture::new(label, move |source| {
        std::fs::write(source.join("a.txt"), &bytes).unwrap();
        1
    });
    fixture.fork("lane");
    fixture
}

fn count(node: &TimingNode, name: &str) -> usize {
    let mut found = usize::from(node.name() == name);
    for child in node.children() {
        found += count(child, name);
    }
    found
}

/// One Commit: its result and the files it chunked.
fn commit(workspace: &BoundWorkspace) -> (Committed, usize) {
    let recording = Recording::start();
    let result = workspace.commit_captured(&CommitOptions {
        force: false,
        message: Some("reuse".into()),
        expected: None,
        writeback: false,
    });
    let reports = recording.finish();
    let files = reports
        .iter()
        .filter_map(|report| report.root())
        .map(|root| count(root, "file"))
        .sum();
    (result, files)
}

/// Empties `/a.txt` and writes `bytes` back as one append, the shape an
/// `O_TRUNC` open and its writes take.
fn rewrite(workspace: &BoundWorkspace, bytes: &[u8]) {
    live::change(
        workspace,
        &[Change::Truncate("/a.txt"), Change::Write("/a.txt", bytes)],
    );
}

#[test]
fn an_identical_rewrite_in_place_is_not_chunked_again() {
    let fixture = fixture("parent-reuse-identical");
    let workspace = live::bind(&fixture, 1, "lane");
    let bytes = content();
    // The first rewrite misses (the fixture's native import records no
    // pairs), builds the file and records the pair (digest, length) -> root.
    rewrite(&workspace, &bytes);
    let (first, first_files) = commit(&workspace);
    first.unwrap_or_else(|failure| panic!("first commit: {:?}", failure.error));
    assert_eq!(first_files, 1);
    // The second rewrite hits the recorded pair and chunks nothing.
    rewrite(&workspace, &bytes);
    let (second, files) = commit(&workspace);
    second.unwrap_or_else(|failure| panic!("second commit: {:?}", failure.error));
    assert_eq!(files, 0);
    assert_eq!(live::live(&workspace, "/a.txt"), Ok(bytes.clone()));
    // `file.read` answers one reply window: a prefix of the stored text is
    // the written bytes' prefix.
    let stored = live::committed(&fixture, "lane", "/a.txt").unwrap();
    assert!(!stored.is_empty());
    assert_eq!(stored.as_bytes(), &bytes[..stored.len()]);
}

/// A rewrite with different bytes of the same length has a digest the Store
/// never recorded: no reuse, the file is chunked again, and the stored bytes
/// are the new ones.
#[test]
fn a_rewrite_with_different_bytes_is_chunked_again() {
    let fixture = fixture("parent-reuse-different");
    let workspace = live::bind(&fixture, 1, "lane");
    let bytes = shifted();
    rewrite(&workspace, &bytes);
    let (result, files) = commit(&workspace);
    result.unwrap_or_else(|failure| panic!("commit: {:?}", failure.error));
    assert_eq!(files, 1);
    assert_eq!(live::live(&workspace, "/a.txt"), Ok(bytes.clone()));
    let stored = live::committed(&fixture, "lane", "/a.txt").unwrap();
    assert!(!stored.is_empty());
    assert_eq!(stored.as_bytes(), &bytes[..stored.len()]);
}
