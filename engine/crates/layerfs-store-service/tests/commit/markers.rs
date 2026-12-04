//! A Commit over a pending conflicted merge checks the conflicted files for
//! a complete marker block, and decides a file whose content root it holds a
//! verdict for without reading it (#272 P3). The merge seeds the verdicts
//! from the bytes it wrote; a refusal keeps them; a changed root is read,
//! and a block re-saved with CRLF line endings still refuses (#276); a
//! published Commit clears the pending merge with its verdicts. Each check is
//! a `markers` timing node of the Commit, with one `markers.read` node per
//! file it read.
use crate::live;
use crate::support;

use layerfs_history::CommitOutcome;
use layerfs_store_service::store::{
    BoundWorkspace, CommitError, CommitFailure, CommitOptions, CommitSuccess,
};
use layerfs_store_service::telemetry::Recording;
use layerfs_telemetry::timer::TimingNode;
use support::Change;

type Committed = Result<CommitSuccess, Box<CommitFailure>>;

fn count(node: &TimingNode, name: &str) -> usize {
    let mut found = usize::from(node.name() == name);
    for child in node.children() {
        found += count(child, name);
    }
    found
}

/// One Commit: its result, the marker checks it ran and the files they read.
fn commit(workspace: &BoundWorkspace) -> (Committed, usize, usize) {
    let recording = Recording::start();
    let result = workspace.commit_captured(&CommitOptions {
        force: false,
        message: Some("markers".into()),
        expected: None,
        writeback: false,
    });
    let reports = recording.finish();
    let roots: Vec<_> = reports.iter().filter_map(|report| report.root()).collect();
    // A root finished inside a phase is attached beneath it.
    let checks = roots.iter().map(|root| count(root, "markers")).sum();
    let reads = roots.iter().map(|root| count(root, "markers.read")).sum();
    (result, checks, reads)
}

fn refused(result: Committed) -> Vec<String> {
    match result.map_err(|failure| failure.error) {
        Err(CommitError::Markers(paths)) => paths,
        Err(other) => panic!("not refused on markers: {other:?}"),
        Ok(success) => panic!("committed: {:?}", success.history),
    }
}

#[test]
fn a_retry_decides_untouched_conflicts_by_their_verdicts() {
    let fixture = support::Fixture::new("markers-verdicts", |source| {
        std::fs::write(source.join("readme.txt"), b"base\n").unwrap();
        1
    });
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 95, "lane");
    let ours = [
        Change::Create("/a.txt", b"our a\n"),
        Change::Create("/b.txt", b"our b\n"),
    ];
    live::change(&workspace, &ours);
    let theirs = [
        Change::Create("/a.txt", b"their a\n"),
        Change::Create("/b.txt", b"their b\n"),
    ];
    fixture.workspace_commit("lane", &theirs, 96, || {});
    // Both files conflict: the merge installs them with markers, publishes
    // nothing, and seeds a marked verdict for each.
    let (merged, checks, _) = commit(&workspace);
    let merged = merged.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(merged.history.is_none(), "{:?}", merged.history);
    let verdicts = &merged.merge.as_ref().expect("a merge ran").verdicts;
    assert!(
        verdicts.len() == 2 && verdicts.iter().all(|v| v.1),
        "{verdicts:?}"
    );
    assert_eq!(checks, 0, "no pending merge before it");
    // Untouched: refused by the seeded verdicts, then by the ones the
    // refusal kept, reading no file.
    for _ in 0..2 {
        let (result, checks, reads) = commit(&workspace);
        assert_eq!(refused(result), ["/a.txt", "/b.txt"]);
        assert_eq!((checks, reads), (1, 0));
    }
    // `/a.txt` re-saved with CRLF line endings, its block intact (#276): its
    // new root is read and still refused.
    let merged = String::from_utf8(live::live(&workspace, "/a.txt").unwrap()).unwrap();
    assert!(!merged.contains('\r'), "the merge writes LF: {merged:?}");
    let crlf = merged.replace('\n', "\r\n");
    let resaved = [
        Change::Unlink("/a.txt"),
        Change::Create("/a.txt", crlf.as_bytes()),
    ];
    live::change(&workspace, &resaved);
    let (result, checks, reads) = commit(&workspace);
    assert_eq!(refused(result), ["/a.txt", "/b.txt"]);
    assert_eq!((checks, reads), (1, 1));
    // `/a.txt` resolved: its new root is read, `/b.txt` is not.
    let resolved = [
        Change::Unlink("/a.txt"),
        Change::Create("/a.txt", b"resolved a\n"),
    ];
    live::change(&workspace, &resolved);
    let (result, checks, reads) = commit(&workspace);
    assert_eq!(refused(result), ["/b.txt"]);
    assert_eq!((checks, reads), (1, 1));
    // `/b.txt` resolved: its new root is read, and `/a.txt` passes by the
    // unmarked verdict the last check kept. The Commit publishes.
    let resolved = [
        Change::Unlink("/b.txt"),
        Change::Create("/b.txt", b"resolved b\n"),
    ];
    live::change(&workspace, &resolved);
    let (result, checks, reads) = commit(&workspace);
    let published = result.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(
        matches!(published.history, Some(CommitOutcome::Committed { .. })),
        "{:?}",
        published.history
    );
    assert_eq!((checks, reads), (1, 1));
    // The published Commit cleared the pending merge and its verdicts.
    assert_eq!(workspace.pending_conflicts().unwrap(), None);
    live::change(&workspace, &[Change::Write("/readme.txt", b"next\n")]);
    let (result, checks, _) = commit(&workspace);
    result.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert_eq!(checks, 0, "nothing pending to check");
    for (path, bytes) in [("/a.txt", "resolved a\n"), ("/b.txt", "resolved b\n")] {
        let committed = live::committed(&fixture, "lane", path);
        assert_eq!(committed.as_deref(), Some(bytes), "{path}");
    }
    workspace.close().unwrap();
    fixture.cleanup();
}
