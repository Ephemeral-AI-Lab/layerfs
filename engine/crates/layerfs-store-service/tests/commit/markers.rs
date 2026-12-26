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

use layerfs_content::compare::text::MAXIMUM_TEXT_BYTES;
use layerfs_content::merge::paths_with_markers;
use layerfs_history::CommitOutcome;
use layerfs_store_service::store::{
    BoundWorkspace, CommitError, CommitFailure, CommitOptions, CommitSuccess,
};
use layerfs_store_service::telemetry::Recording;
use layerfs_telemetry::timer::{Timing, TimingNode};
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
        caller: None,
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

/// `len` bytes of distinct text lines for `tag`, with no marker line.
fn lines(tag: &str, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len + 64);
    let mut line = 0_usize;
    while out.len() < len {
        out.extend_from_slice(format!("{tag} line {line:08}\n").as_bytes());
        line += 1;
    }
    out
}

/// The merge seeds a verdict for each conflicted file it writes, from the
/// bytes it wrote (#272 P3). Each seed agrees with a fresh scan of the
/// merged root (#278 §1), the windowed scan too: the add/add conflict's file
/// is over `MAXIMUM_TEXT_BYTES`. Every file the merge writes for a conflict
/// holds a block (both sides of a text conflict, or the kept side of a
/// modify/delete one), so every seed is marked. A mode-only conflict writes
/// no file and gets no seed: the retry reads it once and finds no block.
#[test]
fn seeded_verdicts_agree_with_a_fresh_scan_of_the_merged_root() {
    let fixture = support::Fixture::new("markers-seeded", |source| {
        std::fs::write(source.join("readme.txt"), b"base\n").unwrap();
        std::fs::write(source.join("m.txt"), b"mode\n").unwrap();
        std::fs::write(source.join("d.txt"), b"delete me\n").unwrap();
        3
    });
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 97, "lane");
    let side = 700 * 1024;
    let (our_big, their_big) = (lines("ours", side), lines("theirs", side));
    assert!(our_big.len() as u64 <= MAXIMUM_TEXT_BYTES);
    let ours = [
        Change::Create("/small.txt", b"our small\n"),
        Change::SaveOver("/big.txt", &our_big),
        Change::Mode("/m.txt", 0o755),
        Change::Unlink("/d.txt"),
    ];
    live::change(&workspace, &ours);
    let theirs = [
        Change::Create("/small.txt", b"their small\n"),
        Change::SaveOver("/big.txt", &their_big),
        Change::Mode("/m.txt", 0o600),
        Change::Write("/d.txt", b"changed on their side\n"),
    ];
    fixture.workspace_commit("lane", &theirs, 98, || {});
    let (merged, _, _) = commit(&workspace);
    let merged = merged.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(merged.history.is_none(), "{:?}", merged.history);
    let report = merged.merge.as_ref().expect("a merge ran");
    let conflicted: Vec<String> = report.conflicts.iter().map(|c| c.path.clone()).collect();
    assert_eq!(conflicted, ["/big.txt", "/d.txt", "/m.txt", "/small.txt"]);
    let seeded = report.verdicts.clone();
    assert_eq!(seeded.len(), 3, "{seeded:?}");
    assert!(seeded.iter().all(|seed| seed.1), "{seeded:?}");
    let big = live::live(&workspace, "/big.txt").unwrap();
    assert!(
        big.len() as u64 > MAXIMUM_TEXT_BYTES,
        "windowed: {}",
        big.len()
    );
    // A fresh scan of the installed merged root, with no verdict given.
    let operation = workspace.operation().unwrap();
    let root = operation.workspace().base().unwrap().identity();
    let fresh = Timing::disabled("markers", |scope| {
        paths_with_markers(operation.ports(), root, &conflicted, &[], scope)
    })
    .0
    .unwrap();
    drop(operation);
    let scanned: Vec<(&str, bool)> = fresh.iter().map(|f| (f.0.as_str(), f.2)).collect();
    assert_eq!(
        scanned,
        [
            ("/big.txt", true),
            ("/d.txt", true),
            ("/m.txt", false),
            ("/small.txt", true)
        ]
    );
    for (root, marked) in &seeded {
        let scan = fresh.iter().find(|f| f.1 == *root).expect("a seeded root");
        assert_eq!(scan.2, *marked, "{}", scan.0);
    }
    let unseeded: Vec<&str> = fresh
        .iter()
        .filter(|f| seeded.binary_search_by_key(&f.1, |s| s.0).is_err())
        .map(|f| f.0.as_str())
        .collect();
    assert_eq!(unseeded, ["/m.txt"]);
    // The retry decides the seeded files by their verdicts and reads only
    // the unseeded one.
    let (result, checks, reads) = commit(&workspace);
    assert_eq!(refused(result), ["/big.txt", "/d.txt", "/small.txt"]);
    assert_eq!((checks, reads), (1, 1));
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A resolved file over `MAXIMUM_TEXT_BYTES` is scanned in 1 MiB windows
/// (#272 §8, #278 §1): one that still holds a block past its first window is
/// refused, and one with no block is accepted and published.
#[test]
fn an_oversized_resolved_file_is_accepted() {
    let fixture = support::Fixture::new("markers-oversized", |source| {
        std::fs::write(source.join("readme.txt"), b"base\n").unwrap();
        1
    });
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 99, "lane");
    live::change(&workspace, &[Change::Create("/a.txt", b"our a\n")]);
    fixture.workspace_commit(
        "lane",
        &[Change::Create("/a.txt", b"their a\n")],
        100,
        || {},
    );
    let (merged, _, _) = commit(&workspace);
    let merged = merged.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(merged.history.is_none(), "{:?}", merged.history);
    let size = 3 * MAXIMUM_TEXT_BYTES as usize;
    // A block in the third window: read, and refused.
    let mut marked = lines("resolved", size);
    marked.extend_from_slice(b"<<<<<<< ours\nleft\n=======\nright\n>>>>>>> theirs\n");
    live::change(&workspace, &[Change::SaveOver("/a.txt", &marked)]);
    let (result, checks, reads) = commit(&workspace);
    assert_eq!(refused(result), ["/a.txt"]);
    assert_eq!((checks, reads), (1, 1));
    // No block: read, and published.
    let resolved = lines("resolved", size);
    live::change(&workspace, &[Change::SaveOver("/a.txt", &resolved)]);
    let (result, checks, reads) = commit(&workspace);
    let published = result.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(
        matches!(published.history, Some(CommitOutcome::Committed { .. })),
        "{:?}",
        published.history
    );
    assert_eq!((checks, reads), (1, 1));
    assert_eq!(workspace.pending_conflicts().unwrap(), None);
    assert_eq!(live::live(&workspace, "/a.txt").unwrap(), resolved);
    workspace.close().unwrap();
    fixture.cleanup();
}

#[test]
fn hard_linked_conflict_reports_every_path_and_refuses_until_all_resolved() {
    let fixture = support::Fixture::new("markers-hardlink", |source| {
        std::fs::create_dir_all(source.join("h")).unwrap();
        std::fs::write(source.join("h/one"), b"base line\n").unwrap();
        std::fs::hard_link(source.join("h/one"), source.join("h/two")).unwrap();
        3
    });
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 101, "lane");
    live::change(&workspace, &[Change::Write("/h/one", b"our line\n")]);
    fixture.workspace_commit(
        "lane",
        &[Change::Write("/h/two", b"their line\n")],
        102,
        || {},
    );
    let (merged, _, _) = commit(&workspace);
    let merged = merged.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(merged.history.is_none(), "{:?}", merged.history);
    let report = merged.merge.as_ref().expect("a merge ran");
    let conflict_paths: Vec<&str> = report.conflicts.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(conflict_paths, ["/h/one", "/h/two"]);
    assert_eq!(report.written, ["/h/one", "/h/two"]);
    assert!(!report.written_truncated);
    // Resolving `/h/one` by replacing it leaves `/h/two` with conflict markers:
    // the next Commit must still be refused on `/h/two`.
    live::change(
        &workspace,
        &[
            Change::Unlink("/h/one"),
            Change::Create("/h/one", b"resolved line\n"),
        ],
    );
    let (result, _, _) = commit(&workspace);
    assert_eq!(refused(result), ["/h/two"]);
    // Resolving `/h/two` allows the Commit to publish.
    live::change(
        &workspace,
        &[
            Change::Unlink("/h/two"),
            Change::Create("/h/two", b"resolved line\n"),
        ],
    );
    let (result, _, _) = commit(&workspace);
    let published = result.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(
        matches!(published.history, Some(CommitOutcome::Committed { .. })),
        "{:?}",
        published.history
    );
    assert_eq!(workspace.pending_conflicts().unwrap(), None);
    workspace.close().unwrap();
    fixture.cleanup();
}
