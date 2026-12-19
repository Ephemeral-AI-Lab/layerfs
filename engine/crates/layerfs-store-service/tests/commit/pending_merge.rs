//! `BoundWorkspace::has_pending_merge` answers whether a merge is installed
//! and not yet committed; `pending_conflicts` lists that merge's conflicted
//! paths. The two agree at every step of a conflict: none on a clean
//! Workspace, every path listed and the merge present once a Commit
//! conflicted and while a retry is refused on its markers, none again once
//! the conflicts are resolved and the Commit publishes. The presence answer
//! holds under concurrent polls.
//!
//! Two answers are not driven here. `BindingPoisoned` needs a thread to
//! unwind under the pending lock, and nothing done under it can unwind, so no
//! public call poisons it. A merge with no conflicted path (a writeback
//! fold-back with no conflict before it, `resolve.rs`) needs a refused
//! install over a live kernel mount: the Linux mount tests
//! `layerfs-daemon` `writeback_faults4` (`lifecycle.rs`) drive it.
//! `writer_reopen::fold_back_verdicts` folds back over an existing conflict
//! on `/a.txt`, so its list is never empty.
use crate::{live, support};
use layerfs_history::CommitOutcome;
use layerfs_store_service::store::{
    BoundWorkspace, CommitError, CommitFailure, CommitOptions, CommitSuccess,
};
use support::Change;

/// Presence polls per thread.
const POLLS: usize = 10_000;
/// Threads polling the presence answer at once.
const POLLERS: usize = 4;

type Committed = Result<CommitSuccess, Box<CommitFailure>>;

fn commit(workspace: &BoundWorkspace) -> Committed {
    workspace.commit_captured(&CommitOptions {
        caller: None,
        force: false,
        message: Some("pending merge".into()),
        expected: None,
        writeback: false,
    })
}

/// `count` paths to conflict on, in path order.
fn paths(count: usize) -> Vec<String> {
    (0..count)
        .map(|n| format!("/conflict-{n:04}.txt"))
        .collect()
}

/// Creates each path with its side's bytes.
fn creates<'a>(paths: &'a [String], sides: &'a [String]) -> Vec<Change<'a>> {
    paths
        .iter()
        .zip(sides)
        .map(|(path, bytes)| Change::Create(path.as_str(), bytes.as_bytes()))
        .collect()
}

/// Gives `workspace` `count` files, publishes another Workspace's version of
/// them over the head it is bound to, then commits `workspace`: the Commit
/// conflicts on every path and publishes nothing. Returns the conflicted
/// paths in path order.
fn conflict(fixture: &support::Fixture, workspace: &BoundWorkspace, count: usize) -> Vec<String> {
    let paths = paths(count);
    let (our_bytes, their_bytes): (Vec<String>, Vec<String>) = (0..count)
        .map(|n| (format!("our change {n}\n"), format!("their change {n}\n")))
        .unzip();
    live::change(workspace, &creates(&paths, &our_bytes));
    let theirs = live::bind(fixture, 204, "lane");
    live::change(&theirs, &creates(&paths, &their_bytes));
    let published = commit(&theirs).unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(
        matches!(published.history, Some(CommitOutcome::Committed { .. })),
        "{:?}",
        published.history
    );
    theirs.close().unwrap();
    let merged = commit(workspace).unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(merged.history.is_none(), "{:?}", merged.history);
    let report = merged.merge.as_ref().expect("the head moved: a merge ran");
    let conflicted: Vec<&str> = report.conflicts.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(conflicted, paths);
    paths
}

/// Re-saves every conflicted file without its marker block.
fn resolve(workspace: &BoundWorkspace, paths: &[String]) {
    let resolved: Vec<Change> = paths
        .iter()
        .map(|path| Change::SaveOver(path.as_str(), b"resolved on our side\n"))
        .collect();
    live::change(workspace, &resolved);
}

/// An installed Store with a Branch `lane` forked from its base.
fn installed(label: &str) -> support::Fixture {
    let fixture = support::Fixture::new(label, |source| {
        std::fs::write(source.join("readme.txt"), b"base\n").unwrap();
        1
    });
    fixture.fork("lane");
    fixture
}

#[test]
fn presence_and_listed_paths_agree_through_a_conflict() {
    let fixture = installed("pending-presence");
    let workspace = live::bind(&fixture, 201, "lane");
    // A clean Workspace: nothing is pending and no path is listed.
    assert_eq!(workspace.has_pending_merge().ok(), Some(false));
    assert_eq!(workspace.pending_conflicts().unwrap(), None);

    // The Commit conflicted: the merge is pending and every path is listed.
    let paths = conflict(&fixture, &workspace, 100);
    assert_eq!(workspace.has_pending_merge().ok(), Some(true));
    assert_eq!(workspace.pending_conflicts().unwrap(), Some(paths.clone()));

    // A retry over files that still hold their markers is refused, and the
    // merge stays pending with its paths.
    let retry = commit(&workspace).map_err(|failure| failure.error);
    match retry {
        Err(CommitError::Markers(refused)) => assert_eq!(refused, paths),
        Err(other) => panic!("not refused on markers: {other:?}"),
        Ok(success) => panic!("committed: {:?}", success.history),
    }
    assert_eq!(workspace.has_pending_merge().ok(), Some(true));
    assert_eq!(workspace.pending_conflicts().unwrap(), Some(paths.clone()));

    // Resolved, then published: nothing is pending and no path is listed.
    resolve(&workspace, &paths);
    let published = commit(&workspace).unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(
        matches!(published.history, Some(CommitOutcome::Committed { .. })),
        "{:?}",
        published.history
    );
    assert_eq!(workspace.has_pending_merge().ok(), Some(false));
    assert_eq!(workspace.pending_conflicts().unwrap(), None);
    assert_eq!(
        live::committed(&fixture, "lane", &paths[0]).as_deref(),
        Some("resolved on our side\n")
    );

    workspace.close().unwrap();
    fixture.cleanup();
}

#[test]
fn a_thousand_conflicted_paths_stay_present_under_concurrent_polls() {
    let fixture = installed("pending-presence-wide");
    let workspace = live::bind(&fixture, 205, "lane");
    let paths = conflict(&fixture, &workspace, 1_000);
    assert_eq!(workspace.has_pending_merge().ok(), Some(true));
    assert_eq!(workspace.pending_conflicts().unwrap(), Some(paths.clone()));

    // Every poll of every thread sees the merge, and agrees with the list.
    std::thread::scope(|scope| {
        for _ in 0..POLLERS {
            scope.spawn(|| {
                for poll in 0..POLLS {
                    let pending = workspace.has_pending_merge().ok();
                    assert_eq!(pending, Some(true));
                    if poll % 1_000 == 0 {
                        let listed = workspace
                            .pending_conflicts()
                            .map(|listed| listed.is_some())
                            .ok();
                        assert_eq!(pending, listed);
                    }
                }
            });
        }
    });
    assert_eq!(workspace.has_pending_merge().ok(), Some(true));
    assert_eq!(workspace.pending_conflicts().unwrap(), Some(paths.clone()));

    resolve(&workspace, &paths);
    let published = commit(&workspace).unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(
        matches!(published.history, Some(CommitOutcome::Committed { .. })),
        "{:?}",
        published.history
    );
    assert_eq!(workspace.has_pending_merge().ok(), Some(false));
    assert_eq!(workspace.pending_conflicts().unwrap(), None);

    workspace.close().unwrap();
    fixture.cleanup();
}
