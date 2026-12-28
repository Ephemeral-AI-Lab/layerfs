//! A file a conflicted merge wrote markers into is followed by its inode and
//! by the name it has in the installed merge, not only by the path the
//! conflict was reported at (#1584): neither a rename of the file or of a
//! folder above it, on either side, nor a second hard link lets a Commit
//! publish the marker block.
use crate::live;
use crate::support;

use layerfs_history::CommitOutcome;
use layerfs_store_service::store::{
    BoundWorkspace, CommitError, CommitFailure, CommitOptions, CommitSuccess,
};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use std::{cell::Cell, rc::Rc};
use support::Change;

type Committed = Result<CommitSuccess, Box<CommitFailure>>;

const BLOCK: &[u8] = b"<<<<<<< workspace\nour line\n=======\ntheir line\n>>>>>>> lane\n";
const RESOLVED: &[u8] = b"resolved line\n";

fn commit(workspace: &BoundWorkspace) -> Committed {
    workspace.commit_captured(&CommitOptions {
        caller: None,
        force: false,
        message: Some("moved markers".into()),
        expected: None,
        writeback: false,
    })
}

/// The paths a Commit was refused on; `case` names it when it was not.
fn refused(case: &str, result: Committed) -> Vec<String> {
    match result.map_err(|failure| failure.error) {
        Err(CommitError::Markers(paths)) => paths,
        Err(other) => panic!("{case}: not refused on markers: {other:?}"),
        Ok(success) => panic!("{case}: committed: {:?}", success.history),
    }
}

fn published(case: &str, result: Committed) {
    let success = result.unwrap_or_else(|failure| panic!("{case}: {failure:?}"));
    assert!(
        matches!(success.history, Some(CommitOutcome::Committed { .. })),
        "{case}: {:?}",
        success.history
    );
}

/// `/src/login.ts`, `/src/lib/deep.ts` and the hard links `/h/one` and
/// `/h/two`, each of one line.
fn fixture(label: &str) -> support::Fixture {
    let fixture = support::Fixture::new(label, |source| {
        std::fs::create_dir_all(source.join("src/lib")).unwrap();
        std::fs::create_dir(source.join("h")).unwrap();
        std::fs::write(source.join("src/login.ts"), b"base line\n").unwrap();
        std::fs::write(source.join("src/lib/deep.ts"), b"base line\n").unwrap();
        std::fs::write(source.join("h/one"), b"base line\n").unwrap();
        std::fs::hard_link(source.join("h/one"), source.join("h/two")).unwrap();
        7
    });
    fixture.fork("lane");
    fixture
}

/// One case: what each side did before the merge, what the Workspace does
/// with the conflict, and where the next Commit still finds a marker block.
struct Case {
    name: &'static str,
    ours: &'static [Change<'static>],
    theirs: &'static [Change<'static>],
    then: &'static [Change<'static>],
    /// What it does next, once a Commit was refused; nothing when empty.
    after: &'static [Change<'static>],
    /// Every path a block is left at.
    marked: &'static [&'static str],
}

const OURS: &[Change<'static>] = &[Change::Write("/src/login.ts", b"our line \n")];
const THEIRS: &[Change<'static>] = &[Change::Write("/src/login.ts", b"theirline\n")];
const THEIRS_MOVED: &[Change<'static>] = &[
    Change::Write("/src/login.ts", b"theirline\n"),
    Change::Rename("/src", "/app"),
];

const CASES: &[Case] = &[
    Case {
        name: "they renamed the folder",
        ours: OURS,
        theirs: THEIRS_MOVED,
        then: &[],
        after: &[],
        marked: &["/app/login.ts"],
    },
    Case {
        name: "they renamed the file",
        ours: OURS,
        theirs: &[
            Change::Write("/src/login.ts", b"theirline\n"),
            Change::Rename("/src/login.ts", "/src/auth.ts"),
        ],
        then: &[],
        after: &[],
        marked: &["/src/auth.ts"],
    },
    Case {
        name: "they renamed the folder, saved again with its block",
        ours: OURS,
        theirs: THEIRS_MOVED,
        then: &[Change::SaveOver("/app/login.ts", BLOCK)],
        after: &[],
        marked: &["/app/login.ts"],
    },
    Case {
        name: "they renamed the folder, we rename it on and save again",
        ours: OURS,
        theirs: THEIRS_MOVED,
        then: &[
            Change::Rename("/app", "/web"),
            Change::SaveOver("/web/login.ts", BLOCK),
        ],
        after: &[],
        marked: &["/web/login.ts"],
    },
    Case {
        name: "we rename the file after the conflict",
        ours: OURS,
        theirs: THEIRS,
        then: &[Change::Rename("/src/login.ts", "/auth.ts")],
        after: &[],
        marked: &["/auth.ts"],
    },
    Case {
        name: "we rename the folder after the conflict",
        ours: OURS,
        theirs: THEIRS,
        then: &[Change::Rename("/src", "/app")],
        after: &[],
        marked: &["/app/login.ts"],
    },
    Case {
        name: "we rename the folder after the conflict and save again",
        ours: OURS,
        theirs: THEIRS,
        then: &[
            Change::Rename("/src", "/app"),
            Change::SaveOver("/app/login.ts", BLOCK),
        ],
        after: &[],
        marked: &["/app/login.ts"],
    },
    Case {
        name: "we rename the file and put a clean one at its name",
        ours: OURS,
        theirs: THEIRS,
        then: &[
            Change::Rename("/src/login.ts", "/src/old.ts"),
            Change::Create("/src/login.ts", RESOLVED),
        ],
        after: &[],
        marked: &["/src/old.ts"],
    },
    Case {
        name: "a hard link, resolved by saving over the other name",
        ours: &[Change::Write("/h/one", b"our line \n")],
        theirs: &[Change::Write("/h/two", b"theirline\n")],
        then: &[Change::SaveOver("/h/one", RESOLVED)],
        after: &[],
        marked: &["/h/two"],
    },
    Case {
        name: "a hard link, the reported name removed",
        ours: &[Change::Write("/h/one", b"our line \n")],
        theirs: &[Change::Write("/h/two", b"theirline\n")],
        then: &[Change::Unlink("/h/one")],
        after: &[],
        marked: &["/h/two"],
    },
    Case {
        name: "saved again and refused, then renamed",
        ours: OURS,
        theirs: THEIRS,
        then: &[Change::SaveOver("/src/login.ts", BLOCK)],
        after: &[Change::Rename("/src/login.ts", "/src/auth.ts")],
        marked: &["/src/auth.ts"],
    },
    Case {
        name: "renamed and refused, then saved again",
        ours: OURS,
        theirs: THEIRS,
        then: &[Change::Rename("/src/login.ts", "/src/auth.ts")],
        after: &[Change::SaveOver("/src/auth.ts", BLOCK)],
        marked: &["/src/auth.ts"],
    },
    Case {
        name: "moved to another folder and refused, then saved again",
        ours: OURS,
        theirs: THEIRS_MOVED,
        then: &[Change::Rename("/app/login.ts", "/h/login.ts")],
        after: &[Change::SaveOver("/h/login.ts", BLOCK)],
        marked: &["/h/login.ts"],
    },
    Case {
        name: "at its path in another folder and refused, then that renamed",
        ours: OURS,
        theirs: THEIRS,
        then: &[
            Change::Rename("/src", "/old"),
            Change::Mkdir("/src"),
            Change::Rename("/old/login.ts", "/src/login.ts"),
        ],
        after: &[
            Change::Rename("/src", "/web"),
            Change::SaveOver("/web/login.ts", BLOCK),
        ],
        marked: &["/web/login.ts"],
    },
    Case {
        name: "the block copied into another file put at its path, then renamed",
        ours: OURS,
        theirs: THEIRS,
        then: &[
            Change::Write("/src/lib/deep.ts", BLOCK),
            Change::Unlink("/src/login.ts"),
            Change::Rename("/src/lib/deep.ts", "/src/login.ts"),
        ],
        after: &[Change::Rename("/src/login.ts", "/src/auth.ts")],
        marked: &["/src/auth.ts"],
    },
];

/// Each case is refused at the path that holds the block now, twice, and
/// publishes once that path is resolved.
#[test]
fn a_moved_or_linked_marker_block_still_refuses() {
    let mut failed = Vec::new();
    for (index, case) in CASES.iter().enumerate() {
        // Every case is run, so one failing run shows which are wrong.
        let run = std::panic::AssertUnwindSafe(|| run(index, case));
        if std::panic::catch_unwind(run).is_err() {
            failed.push(case.name);
        }
    }
    assert!(
        failed.is_empty(),
        "{} of {}: {failed:#?}",
        failed.len(),
        CASES.len()
    );
}

fn run(index: usize, case: &Case) {
    let name = case.name;
    let fixture = fixture(&format!("markers-moved-{index}"));
    let workspace = live::bind(&fixture, 111, "lane");
    live::change(&workspace, case.ours);
    fixture.workspace_commit("lane", case.theirs, 112, || {});
    let merged = commit(&workspace).unwrap_or_else(|failure| panic!("{name}: {failure:?}"));
    assert!(merged.history.is_none(), "{name}: {:?}", merged.history);
    let report = merged.merge.as_ref().expect("a merge ran");
    assert_eq!(report.conflicts.len(), 1, "{name}: {:?}", report.conflicts);

    live::change(&workspace, case.then);
    if !case.after.is_empty() {
        assert_eq!(refused(name, commit(&workspace)).len(), 1, "{name}");
        live::change(&workspace, case.after);
    }
    for path in case.marked {
        let bytes = live::live(&workspace, path).unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(bytes.starts_with(b"<<<<<<< "), "{name}: {path}: {bytes:?}");
    }
    for _ in 0..2 {
        assert_eq!(refused(name, commit(&workspace)), case.marked, "{name}");
    }
    for path in case.marked {
        live::change(&workspace, &[Change::SaveOver(path, RESOLVED)]);
    }
    published(name, commit(&workspace));
    for path in case.marked {
        let text = live::committed(&fixture, "lane", path);
        assert_eq!(text.as_deref(), Some("resolved line\n"), "{name}: {path}");
    }
    assert_eq!(workspace.pending_conflicts().unwrap(), None, "{name}");
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A file that shows a marker block as text is no conflict: moved onto the
/// conflict's path it is refused there, and back at its own it is not.
#[test]
fn a_file_with_an_example_block_is_not_followed_from_the_conflicts_path() {
    let fixture = fixture("markers-example");
    let workspace = live::bind(&fixture, 120, "lane");
    live::change(&workspace, &[Change::Create("/doc.md", BLOCK)]);
    published("example", commit(&workspace));
    live::change(&workspace, OURS);
    fixture.workspace_commit("lane", THEIRS, 121, || {});
    let merged = commit(&workspace).unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(merged.history.is_none(), "{:?}", merged.history);
    let there = [
        Change::Rename("/src/login.ts", "/src/keep.ts"),
        Change::Rename("/doc.md", "/src/login.ts"),
    ];
    live::change(&workspace, &there);
    let paths = ["/src/keep.ts", "/src/login.ts"];
    assert_eq!(refused("example there", commit(&workspace)), paths);
    let back = [
        Change::Rename("/src/login.ts", "/doc.md"),
        Change::Rename("/src/keep.ts", "/src/login.ts"),
        Change::SaveOver("/src/login.ts", RESOLVED),
    ];
    live::change(&workspace, &back);
    published("example back", commit(&workspace));
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A conflict that wrote no block (two modes) on a file that shows one is
/// refused at its path only, as before: the file is not followed.
#[test]
fn a_conflict_that_wrote_no_block_follows_no_file() {
    let fixture = fixture("markers-mode-example");
    let workspace = live::bind(&fixture, 122, "lane");
    let doc = [Change::Mkdir("/docs"), Change::Create("/docs/a.md", BLOCK)];
    live::change(&workspace, &doc);
    published("example", commit(&workspace));
    live::change(&workspace, &[Change::Mode("/docs/a.md", 0o755)]);
    fixture.workspace_commit("lane", &[Change::Mode("/docs/a.md", 0o600)], 123, || {});
    let merged = commit(&workspace).unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(merged.history.is_none(), "{:?}", merged.history);
    assert_eq!(refused("mode", commit(&workspace)), ["/docs/a.md"]);
    live::change(&workspace, &[Change::SaveOver("/docs/a.md", BLOCK)]);
    assert_eq!(refused("saved", commit(&workspace)), ["/docs/a.md"]);
    live::change(&workspace, &[Change::Rename("/docs", "/guide")]);
    published("renamed", commit(&workspace));
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A conflict the in-lane step finds follows its files the same way: the
/// head moves, with the folder renamed, as the Commit takes the lane, and the
/// Workspace renames it once more.
#[test]
fn a_conflict_found_in_the_lane_follows_its_moved_file() {
    let fixture = Rc::new(fixture("markers-moved-lane"));
    let workspace = live::bind(&fixture, 117, "lane");
    live::change(&workspace, OURS);
    fixture.workspace_commit("lane", &[Change::Create("/other", b"other\n")], 118, || {});
    let head = fixture.clone();
    let moved = Rc::new(Cell::new(false));
    let once = moved.clone();
    let recording = Recording::start();
    mark_phases(Some(Box::new(move |name, end| {
        if name == "lane" && !end && !once.replace(true) {
            head.workspace_commit("lane", THEIRS_MOVED, 119, || {});
        }
    })));
    let merged = commit(&workspace);
    mark_phases(None);
    drop(recording);
    assert!(moved.get(), "the lane was reached");
    let merged = merged.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(merged.history.is_none(), "{:?}", merged.history);
    let report = merged.merge.as_ref().expect("a merge ran");
    assert!(report.lane_paths.is_some(), "found in the lane: {report:?}");
    live::change(&workspace, &[Change::Rename("/app", "/web")]);
    for _ in 0..2 {
        assert_eq!(refused("lane", commit(&workspace)), ["/web/login.ts"]);
    }
    live::change(&workspace, &[Change::SaveOver("/web/login.ts", RESOLVED)]);
    published("lane", commit(&workspace));
    workspace.close().unwrap();
    let fixture = Rc::into_inner(fixture).expect("the mark let go of it");
    fixture.cleanup();
}

/// In a merge that changes more paths than a report lists, the renamed file
/// is not listed; its folder still leads to what is saved over it.
#[test]
fn a_marked_file_past_the_listed_paths_is_followed_by_its_folder() {
    const FILES: usize = 4200;
    let fixture = support::Fixture::new("markers-many", |source| {
        std::fs::create_dir(source.join("src")).unwrap();
        for file in 0..FILES {
            std::fs::write(source.join(format!("src/a{file:04}")), b"base line\n").unwrap();
        }
        std::fs::write(source.join("src/login.ts"), b"base line\n").unwrap();
        FILES + 2
    });
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 124, "lane");
    live::change(&workspace, OURS);
    let paths: Vec<String> = (0..FILES).map(|file| format!("/src/a{file:04}")).collect();
    let many: Vec<Change> = paths
        .iter()
        .map(|path| Change::Write(path, b"theirline\n"))
        .collect();
    fixture.workspace_commit("lane", &many, 125, || {});
    fixture.workspace_commit("lane", THEIRS_MOVED, 126, || {});
    let merged = commit(&workspace).unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(merged.history.is_none(), "{:?}", merged.history);
    let report = merged.merge.as_ref().expect("a merge ran");
    assert!(report.written_truncated);
    assert!(!report.written.iter().any(|path| path == "/app/login.ts"));
    live::change(&workspace, &[Change::SaveOver("/app/login.ts", BLOCK)]);
    for _ in 0..2 {
        assert_eq!(refused("many", commit(&workspace)), ["/app/login.ts"]);
    }
    live::change(&workspace, &[Change::SaveOver("/app/login.ts", RESOLVED)]);
    published("many", commit(&workspace));
    workspace.close().unwrap();
    fixture.cleanup();
}

/// A conflicted file removed after the merge, at the path it moved to, is a
/// resolution: nothing is left to refuse.
#[test]
fn a_moved_conflicted_file_can_be_resolved_by_removing_it() {
    let fixture = fixture("markers-moved-removed");
    let workspace = live::bind(&fixture, 113, "lane");
    live::change(&workspace, OURS);
    fixture.workspace_commit("lane", THEIRS_MOVED, 114, || {});
    let merged = commit(&workspace).unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(merged.history.is_none(), "{:?}", merged.history);
    live::change(&workspace, &[Change::Unlink("/app/login.ts")]);
    published("removed", commit(&workspace));
    assert_eq!(live::committed(&fixture, "lane", "/app/login.ts"), None);
    workspace.close().unwrap();
    fixture.cleanup();
}

/// Only the uncommitted addition needs protection. In the reverse
/// direction the other side's file already belongs to Branch history.
#[test]
fn a_replaced_folder_cannot_swallow_an_unpublished_addition() {
    const ADDED: &[Change<'static>] = &[Change::Create("/src/lib/new.ts", b"new file\n")];
    const REPLACED: &[Change<'static>] = &[
        Change::Unlink("/src/lib/deep.ts"),
        Change::Rmdir("/src/lib"),
        Change::Create("/src/lib", b"now a file\n"),
    ];
    for (name, ours, theirs, protect) in [
        ("we added, they replaced", ADDED, REPLACED, true),
        ("we replaced, they added", REPLACED, ADDED, false),
    ] {
        let fixture = fixture("folder-replaced");
        let workspace = live::bind(&fixture, 115, "lane");
        live::change(&workspace, ours);
        fixture.workspace_commit("lane", theirs, 116, || {});
        let result = commit(&workspace);
        if protect {
            let failure = result.unwrap_err();
            assert!(
                matches!(failure.error, CommitError::LocalFileLoss { .. }),
                "{failure:?}"
            );
            assert!(failure.published.is_none() && failure.locally_settled);
            assert!(!workspace.has_pending_merge().unwrap());
            assert_eq!(
                live::live(&workspace, "/src/lib/new.ts").unwrap(),
                b"new file\n"
            );
            assert_eq!(
                live::committed(&fixture, "lane", "/src/lib").as_deref(),
                Some("now a file\n")
            );
            assert_eq!(live::committed(&fixture, "lane", "/src/lib/new.ts"), None);
        } else {
            let report = result.as_ref().ok().and_then(|done| done.merge.clone());
            published(name, result);
            let report = report.expect("a merge ran");
            assert!(report.conflicts.is_empty(), "{name}: {report:?}");
            assert!(report.lww.is_empty(), "{name}: {report:?}");
            let committed = |path| live::committed(&fixture, "lane", path);
            assert_eq!(
                committed("/src/lib").as_deref(),
                Some("now a file\n"),
                "{name}"
            );
            assert_eq!(committed("/src/lib/new.ts"), None, "{name}");
            assert_eq!(live::live(&workspace, "/src/lib").unwrap(), b"now a file\n");
            assert!(live::live(&workspace, "/src/lib/new.ts").is_err(), "{name}");
        }
        workspace.close().unwrap();
        fixture.cleanup();
    }
}
