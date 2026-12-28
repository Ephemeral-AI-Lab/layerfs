//! The in-lane merge step and the `.lww` rules the pre-lane merge loaded
//! (#341): reused when every rule file keeps its identity at the head,
//! loaded again when a rule file changed, appeared or vanished. A reuse
//! reads no text at all, so when the in-lane change needs no text merge,
//! the `merge.read` timing nodes under `merge.lane` say which way one
//! Commit went; the conflict and `.lww` outcomes say the rest.
use crate::live;
use crate::support;

use layerfs_history::CommitOutcome;
use layerfs_protocol::sdk::SdkValue;
use layerfs_store_service::store::{BoundWorkspace, CommitFailure, CommitOptions, CommitSuccess};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use layerfs_telemetry::timer::{TimingNode, TimingReport};
use std::path::Path;
use std::sync::Once;
use std::{cell::Cell, rc::Rc};
use support::Change;

fn tmp() {
    static SET: Once = Once::new();
    SET.call_once(|| std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR")));
}

fn options() -> CommitOptions {
    CommitOptions {
        caller: None,
        force: false,
        message: Some("lane rules".into()),
        expected: None,
        writeback: false,
    }
}

/// A base with `/.lww` governing `governed.txt` (through `include` when not
/// empty) and the file itself.
fn rules_base(include: Option<&str>) -> impl FnOnce(&Path) -> usize {
    let include = include.map(str::to_owned);
    move |source| {
        let root = match &include {
            Some(_) => "governed.txt\n%include rules/extra\n",
            None => "governed.txt\n",
        };
        std::fs::write(source.join(".lww"), root.as_bytes()).unwrap();
        if let Some(text) = &include {
            std::fs::create_dir(source.join("rules")).unwrap();
            std::fs::write(source.join("rules/extra"), text.as_bytes()).unwrap();
        }
        std::fs::write(source.join("governed.txt"), b"base\n").unwrap();
        if include.is_some() {
            // `.lww`, `rules/`, `rules/extra`, `governed.txt`.
            4
        } else {
            2
        }
    }
}

fn write_change(path: &str, bytes: &[u8]) -> SdkValue {
    SdkValue::map([
        ("op", SdkValue::text("write")),
        ("path", SdkValue::text(path)),
        ("bytes", SdkValue::Bytes(bytes.to_vec())),
    ])
}

/// Commits `workspace`; `during` runs once on the Commit thread at the
/// start of the lane phase, moving the head under the taking lane. Returns
/// the answer and the thread's timing reports.
fn commit_in_the_lane(
    workspace: &BoundWorkspace,
    during: impl FnOnce() + 'static,
) -> (Result<CommitSuccess, Box<CommitFailure>>, Vec<TimingReport>) {
    let pending = Rc::new(Cell::new(Some(Box::new(during) as Box<dyn FnOnce()>)));
    let take = pending.clone();
    let recording = Recording::start();
    mark_phases(Some(Box::new(move |name, end| {
        if name == "lane" && !end {
            if let Some(during) = take.take() {
                during();
            }
        }
    })));
    let result = workspace.commit_captured(&options());
    mark_phases(None);
    assert!(pending.take().is_none(), "the lane was reached");
    (result, recording.finish())
}

/// `merge.read` nodes under a `merge.lane` one: text the in-lane step
/// read, rule files or conflict sides alike.
fn lane_text_reads(reports: &[TimingReport]) -> usize {
    fn count(node: &TimingNode, inside: bool) -> usize {
        let inside = inside || node.name() == "merge.lane";
        let own = usize::from(inside && node.name() == "merge.read");
        own + node
            .children()
            .iter()
            .map(|child| count(child, inside))
            .sum::<usize>()
    }
    reports
        .iter()
        .filter_map(|report| report.root())
        .map(|root| count(root, false))
        .sum()
}

/// The newest `.lww` decision about `path` in the combined report.
fn decided(merge: &layerfs_store_service::store::MergeReport, path: &str) -> bool {
    merge
        .lww
        .iter()
        .rev()
        .find(|decision| decision.path == path)
        .unwrap_or_else(|| panic!("no .lww decision for {path}: {merge:?}"))
        .kept_ours
}

/// The head moves before the lane with a file the rule keeps ours against
/// (ours is newer), then moves again as the lane is taken, touching only an
/// unrelated file. The in-lane step reuses the pre-lane rules: it reads no
/// rule text, and the pre-lane decision stands.
#[test]
fn unchanged_rule_files_are_not_reloaded_in_the_lane() {
    tmp();
    let fixture = support::Fixture::new("lane-rules-same", rules_base(None));
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 61, "lane");
    live::change(
        &workspace,
        &[
            Change::Write("/governed.txt", b"ours\n"),
            Change::Mtime("/governed.txt", 300),
        ],
    );
    fixture.workspace_commit(
        "lane",
        &[
            Change::Write("/governed.txt", b"theirs\n"),
            Change::Mtime("/governed.txt", 200),
        ],
        62,
        || {},
    );
    let fixture_ptr = &fixture as *const support::Fixture as usize;
    let (committed, reports) = commit_in_the_lane(&workspace, move || {
        // SAFETY: `fixture` outlives this Commit, which runs on this thread;
        // the hook is removed after it.
        let fixture = unsafe { &*(fixture_ptr as *const support::Fixture) };
        fixture.apply("lane", vec![write_change("/unrelated.txt", b"q\n")]);
    });
    let committed = committed.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(
        matches!(committed.history, Some(CommitOutcome::Committed { .. })),
        "{:?}",
        committed.history
    );
    let merge = committed.merge.expect("a merge ran");
    assert!(
        merge.lane_paths.is_some(),
        "the in-lane step ran: {merge:?}"
    );
    assert!(
        decided(&merge, "/governed.txt"),
        "ours is newer before the lane and the head does not rewrite the file"
    );
    assert_eq!(
        lane_text_reads(&reports),
        0,
        "the in-lane step read text it should not need: {reports:?}"
    );
    workspace.close().unwrap();
    fixture.cleanup();
}

/// The same two head moves, but the second rewrites `/.lww` to negate the
/// rule and rewrites the governed file. The in-lane step loads the rules
/// again: the negated rule no longer decides, and the file conflicts.
#[test]
fn a_rule_file_changed_at_the_head_is_reloaded() {
    tmp();
    let fixture = support::Fixture::new("lane-rules-changed", rules_base(None));
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 63, "lane");
    live::change(
        &workspace,
        &[
            Change::Write("/governed.txt", b"ours\n"),
            Change::Mtime("/governed.txt", 300),
        ],
    );
    fixture.workspace_commit(
        "lane",
        &[
            Change::Write("/governed.txt", b"theirs\n"),
            Change::Mtime("/governed.txt", 200),
        ],
        64,
        || {},
    );
    let fixture_ptr = &fixture as *const support::Fixture as usize;
    let (committed, reports) = commit_in_the_lane(&workspace, move || {
        // SAFETY: as above.
        let fixture = unsafe { &*(fixture_ptr as *const support::Fixture) };
        fixture.apply(
            "lane",
            vec![
                write_change("/.lww", b"governed.txt\n!governed.txt\n"),
                write_change("/governed.txt", b"theirs two\n"),
            ],
        );
    });
    let committed = committed.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(
        committed.history.is_none(),
        "a conflicted merge publishes nothing: {:?}",
        committed.history
    );
    let merge = committed.merge.expect("a merge ran");
    let conflicts: Vec<&str> = merge
        .conflicts
        .iter()
        .map(|conflict| conflict.path.as_str())
        .collect();
    assert_eq!(conflicts, ["/governed.txt"], "{merge:?}");
    assert!(
        lane_text_reads(&reports) > 0,
        "no text read under merge.lane: {reports:?}"
    );
    workspace.close().unwrap();
    fixture.cleanup();
}

/// No `/.lww` exists before the lane; the head move in the lane adds one
/// governing the file and rewrites it. The in-lane step must load it: the
/// rule decides for the head's newer write instead of a conflict, and with
/// every change of ours lost the Commit holds the head's files, at the times
/// this merge gave them (#1409).
#[test]
fn a_rule_file_added_at_the_head_is_reloaded() {
    tmp();
    let fixture = support::Fixture::new("lane-rules-added", |source| {
        std::fs::write(source.join("governed.txt"), b"base\n").unwrap();
        1
    });
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 65, "lane");
    live::change(
        &workspace,
        &[
            Change::Write("/governed.txt", b"ours\n"),
            Change::Mtime("/governed.txt", 300),
        ],
    );
    fixture.workspace_commit(
        "lane",
        &[Change::Create("/other.txt", b"other\n")],
        66,
        || {},
    );
    let fixture_ptr = &fixture as *const support::Fixture as usize;
    let (committed, reports) = commit_in_the_lane(&workspace, move || {
        // SAFETY: as above.
        let fixture = unsafe { &*(fixture_ptr as *const support::Fixture) };
        fixture.apply(
            "lane",
            vec![
                write_change("/.lww", b"governed.txt\n"),
                write_change("/governed.txt", b"theirs two\n"),
            ],
        );
    });
    let committed = committed.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(
        matches!(committed.history, Some(CommitOutcome::Committed { .. })),
        "the merge's times are a Commit: {:?}",
        committed.history
    );
    assert_eq!(
        live::committed(&fixture, "lane", "/governed.txt").as_deref(),
        Some("theirs two\n"),
        "nothing of ours survived the merge"
    );
    let merge = committed.merge.expect("a merge ran");
    assert!(
        merge.lane_paths.is_some(),
        "the in-lane step ran: {merge:?}"
    );
    assert!(
        !decided(&merge, "/governed.txt"),
        "the added rule decides for the head's newer write"
    );
    assert!(
        lane_text_reads(&reports) > 0,
        "no text read under merge.lane: {reports:?}"
    );
    workspace.close().unwrap();
    fixture.cleanup();
}

/// The rule lives in an included file; the head move in the lane rewrites
/// only the include to negate it and rewrites the governed file. The
/// include's identity changed, so the step loads again and the file
/// conflicts.
#[test]
fn an_included_rule_file_changed_at_the_head_is_reloaded() {
    tmp();
    let fixture = support::Fixture::new("lane-rules-include", rules_base(Some("# none\n")));
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 67, "lane");
    live::change(
        &workspace,
        &[
            Change::Write("/governed.txt", b"ours\n"),
            Change::Mtime("/governed.txt", 300),
        ],
    );
    fixture.workspace_commit(
        "lane",
        &[
            Change::Write("/governed.txt", b"theirs\n"),
            Change::Mtime("/governed.txt", 200),
        ],
        68,
        || {},
    );
    let fixture_ptr = &fixture as *const support::Fixture as usize;
    let (committed, reports) = commit_in_the_lane(&workspace, move || {
        // SAFETY: as above.
        let fixture = unsafe { &*(fixture_ptr as *const support::Fixture) };
        fixture.apply(
            "lane",
            vec![
                write_change("/rules/extra", b"!governed.txt\n"),
                write_change("/governed.txt", b"theirs two\n"),
            ],
        );
    });
    let committed = committed.unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(
        committed.history.is_none(),
        "a conflicted merge publishes nothing: {:?}",
        committed.history
    );
    let merge = committed.merge.expect("a merge ran");
    let conflicts: Vec<&str> = merge
        .conflicts
        .iter()
        .map(|conflict| conflict.path.as_str())
        .collect();
    assert_eq!(conflicts, ["/governed.txt"], "{merge:?}");
    assert!(
        lane_text_reads(&reports) > 0,
        "no text read under merge.lane: {reports:?}"
    );
    workspace.close().unwrap();
    fixture.cleanup();
}

fn keeper_base(label: &str, old_files: usize) -> support::Fixture {
    let f = support::Fixture::new(label, |dir| {
        std::fs::create_dir(dir.join("d")).unwrap();
        std::fs::write(dir.join("proof"), b"base\n").unwrap();
        std::fs::create_dir(dir.join("bulk")).unwrap();
        for i in 0..old_files {
            std::fs::write(dir.join(format!("bulk/f{i}")), b"old\n").unwrap();
        }
        3 + old_files
    });
    f.fork("lane");
    f
}

fn keeper_remove(path: &str) -> SdkValue {
    SdkValue::map([
        ("op", SdkValue::text("rm")),
        ("path", SdkValue::text(path)),
        ("recursive", SdkValue::Bool(true)),
    ])
}

fn keeper_stopped(failure: &CommitFailure) {
    assert!(
        matches!(
            failure.error,
            layerfs_store_service::store::CommitError::LocalFileLoss { .. }
        ),
        "{failure:?}"
    );
    assert!(
        failure.published.is_none() && failure.locally_settled,
        "{failure:?}"
    );
}

fn keeper_check_absent(fixture: &support::Fixture, path: &str) {
    let missing = fixture
        .try_call(
            "file.read",
            vec![
                ("branch", SdkValue::text("lane")),
                ("path", SdkValue::text(path)),
            ],
        )
        .expect_err("removed file");
    assert_eq!(missing.code, "NoSuchPath", "{path}: {missing:?}");
}

#[test]
fn keeper_other_side_only_can_remove_its_own_intermediate_addition() {
    tmp();
    let fixture = Rc::new(keeper_base("keeper-lane-peer", 0));
    let workspace = live::bind(&fixture, 24, "lane");
    live::change(&workspace, &[Change::Create("/keep", b"local\n")]);
    fixture.apply("lane", vec![write_change("/other", b"peer\n")]);
    assert_eq!(
        live::committed(&fixture, "lane", "/other").as_deref(),
        Some("peer\n")
    );
    let other = Rc::clone(&fixture);
    let (answer, _) = commit_in_the_lane(&workspace, move || {
        other.apply(
            "lane",
            vec![
                keeper_remove("/other"),
                write_change("/separate", b"later\n"),
            ],
        );
    });
    let done = answer.unwrap();
    assert!(matches!(
        done.history,
        Some(CommitOutcome::Committed { .. })
    ));
    assert!(done.merge.unwrap().lane_paths.is_some());
    assert_eq!(
        live::committed(&fixture, "lane", "/keep").as_deref(),
        Some("local\n")
    );
    assert_eq!(live::live(&workspace, "/keep").unwrap(), b"local\n");
    assert_eq!(
        live::committed(&fixture, "lane", "/separate").as_deref(),
        Some("later\n")
    );
    keeper_check_absent(&fixture, "/other");
    workspace.close().unwrap();
    Rc::try_unwrap(fixture).ok().unwrap().cleanup();
}

#[test]
fn keeper_second_head_move_cannot_drop_the_original_capture() {
    tmp();
    let fixture = Rc::new(keeper_base("keeper-lane", 0));
    let workspace = live::bind(&fixture, 21, "lane");
    live::change(&workspace, &[Change::Create("/d/keep", b"local\n")]);
    fixture.apply("lane", vec![write_change("/other", b"first\n")]);
    let other = Rc::clone(&fixture);
    let (answer, _) = commit_in_the_lane(&workspace, move || {
        other.apply(
            "lane",
            vec![keeper_remove("/d"), write_change("/d", b"file\n")],
        );
    });
    keeper_stopped(&answer.unwrap_err());
    assert_eq!(live::live(&workspace, "/d/keep").unwrap(), b"local\n");
    assert_eq!(
        live::committed(&fixture, "lane", "/d").as_deref(),
        Some("file\n")
    );
    assert_eq!(
        live::committed(&fixture, "lane", "/other").as_deref(),
        Some("first\n")
    );
    assert!(!workspace.has_pending_merge().unwrap());
    workspace.close().unwrap();
    Rc::try_unwrap(fixture).ok().unwrap().cleanup();
}

#[test]
fn keeper_preexisting_pending_local_base_is_not_the_published_base() {
    tmp();
    let fixture = keeper_base("keeper-pending", 0);
    let workspace = live::bind(&fixture, 22, "lane");
    live::change(
        &workspace,
        &[
            Change::Create("/d/keep", b"local\n"),
            Change::Write("/proof", b"ours\n"),
        ],
    );
    fixture.apply("lane", vec![write_change("/proof", b"peer\n")]);
    let pending = workspace.commit_captured(&options()).unwrap();
    assert!(pending.history.is_none());
    let paths = workspace.pending_conflicts().unwrap().unwrap();
    assert_eq!(paths, ["/proof"]);
    assert_eq!(live::live(&workspace, "/d/keep").unwrap(), b"local\n");
    live::change(&workspace, &[Change::SaveOver("/proof", b"resolved\n")]);
    fixture.apply(
        "lane",
        vec![keeper_remove("/d"), write_change("/d", b"file\n")],
    );
    let refused = workspace.commit_captured(&options()).unwrap_err();
    keeper_stopped(&refused);
    assert_eq!(workspace.pending_conflicts().unwrap(), Some(paths));
    assert_eq!(live::live(&workspace, "/d/keep").unwrap(), b"local\n");
    assert_eq!(live::live(&workspace, "/proof").unwrap(), b"resolved\n");
    assert_eq!(
        live::committed(&fixture, "lane", "/d").as_deref(),
        Some("file\n")
    );
    assert_eq!(
        live::committed(&fixture, "lane", "/proof").as_deref(),
        Some("peer\n")
    );
    workspace.close().unwrap();
    fixture.cleanup();
}

#[test]
fn keeper_more_than_one_window_of_real_deletions_still_works() {
    tmp();
    for endangered in [false, true] {
        let fixture = keeper_base(
            if endangered {
                "keeper-wide-risk"
            } else {
                "keeper-wide-ok"
            },
            530,
        );
        let workspace = live::bind(&fixture, 23, "lane");
        let path = if endangered { "/d/keep" } else { "/keep" };
        live::change(&workspace, &[Change::Create(path, b"local\n")]);
        fixture.apply(
            "lane",
            vec![
                keeper_remove("/bulk"),
                keeper_remove("/d"),
                write_change("/d", b"file\n"),
            ],
        );
        let result = workspace.commit_captured(&options());
        if endangered {
            keeper_stopped(&result.unwrap_err());
            assert_eq!(live::live(&workspace, "/bulk/f3").unwrap(), b"old\n");
        } else {
            assert!(matches!(
                result.unwrap().history,
                Some(CommitOutcome::Committed { .. })
            ));
            assert!(live::live(&workspace, "/bulk/f3").is_err());
            assert_eq!(
                live::committed(&fixture, "lane", path).as_deref(),
                Some("local\n")
            );
        }
        assert_eq!(live::live(&workspace, path).unwrap(), b"local\n");
        assert_eq!(live::committed(&fixture, "lane", "/bulk/f3"), None);
        for i in 0..530 {
            keeper_check_absent(&fixture, &format!("/bulk/f{i}"));
        }
        assert_eq!(
            live::committed(&fixture, "lane", "/d").as_deref(),
            Some("file\n")
        );
        workspace.close().unwrap();
        fixture.cleanup();
    }
}

// Each side can remove a different name. Check the bytes in the live
// Workspace even when the competing change also causes a text conflict.
#[test]
fn missing_last_name_never_installs_even_a_conflicted_merge() {
    tmp();
    for (label, links, mixed) in [
        ("child", false, false),
        ("child-mixed", false, true),
        ("links", true, false),
        ("links-mixed", true, true),
    ] {
        let f = support::Fixture::new(&format!("protect-{label}"), |root| {
            std::fs::create_dir(root.join("d")).unwrap();
            std::fs::write(root.join("proof"), b"base\n").unwrap();
            if links {
                std::fs::write(root.join("d/f"), b"base\n").unwrap();
                std::fs::hard_link(root.join("d/f"), root.join("h")).unwrap();
                4
            } else {
                2
            }
        });
        f.fork("lane");
        let ws = live::bind(&f, 41, "lane");
        let (path, mut peer) = if links {
            live::change(
                &ws,
                &[Change::Unlink("/d/f"), Change::Write("/h", b"mine\n")],
            );
            ("/h", vec![keeper_remove("/h")])
        } else {
            live::change(&ws, &[Change::Create("/d/f", b"mine\n")]);
            (
                "/d/f",
                vec![keeper_remove("/d"), write_change("/d", b"file\n")],
            )
        };
        if mixed {
            live::change(&ws, &[Change::Write("/proof", b"mine\n")]);
            peer.push(write_change("/proof", b"peer\n"));
        }
        f.apply("lane", peer);
        let failure = ws.commit_captured(&options()).unwrap_err();
        keeper_stopped(&failure);
        assert!(!ws.has_pending_merge().unwrap());
        assert_eq!(live::live(&ws, path).unwrap(), b"mine\n");
        if mixed {
            assert_eq!(live::live(&ws, "/proof").unwrap(), b"mine\n");
        }
        ws.close().unwrap();
        f.cleanup();
    }
}

#[test]
fn identical_independent_creates_keep_their_bytes() {
    tmp();
    let f = keeper_base("agree-add", 0);
    let ws = live::bind(&f, 42, "lane");
    live::change(&ws, &[Change::Create("/d/same", b"identical\n")]);
    f.apply("lane", vec![write_change("/d/same", b"identical\n")]);
    let success = ws.commit_captured(&options()).unwrap();
    assert!(success.history.is_some());
    assert_eq!(live::live(&ws, "/d/same").unwrap(), b"identical\n");
    ws.close().unwrap();
    f.cleanup();
}

#[test]
fn another_head_cannot_drop_an_equal_addition() {
    use layerfs_history::HistoryError;
    use layerfs_store_service::store::CommitError;
    tmp();
    let fixture = Rc::new(keeper_base("agree-then-drop", 0));
    let ws = live::bind(&fixture, 43, "lane");
    live::change(
        &ws,
        &[
            Change::Create("/d/same", b"identical\n"),
            Change::Create("/keep", b"local\n"),
        ],
    );
    fixture.apply("lane", vec![write_change("/d/same", b"identical\n")]);
    let peer = Rc::clone(&fixture);
    let (result, _) = commit_in_the_lane(&ws, move || {
        peer.apply(
            "lane",
            vec![keeper_remove("/d"), write_change("/d", b"file\n")],
        );
    });
    let failure = result.unwrap_err();
    assert!(
        matches!(
            failure.error,
            CommitError::History(HistoryError::HeadMoved(_)) | CommitError::LocalFileLoss { .. }
        ),
        "{failure:?}"
    );
    assert!(failure.locally_settled && failure.published.is_none());
    assert!(!ws.has_pending_merge().unwrap());
    assert_eq!(live::live(&ws, "/d/same").unwrap(), b"identical\n");
    assert_eq!(live::live(&ws, "/keep").unwrap(), b"local\n");
    keeper_check_absent(&fixture, "/keep");
    assert_eq!(
        live::committed(&fixture, "lane", "/d").as_deref(),
        Some("file\n")
    );
    ws.close().unwrap();
    Rc::try_unwrap(fixture).ok().unwrap().cleanup();
}

#[test]
fn last_writer_rules_cannot_discard_an_unpublished_inode() {
    tmp();
    let path = "/governed.txt";
    for save_over in [false, true] {
        let f = support::Fixture::new("guard-rule", rules_base(None));
        f.fork("lane");
        let ws = live::bind(&f, 44, "lane");
        let (edit, peer) = if save_over {
            (
                Change::SaveOver(path, b"local edit\n"),
                write_change(path, b"peer edit\n"),
            )
        } else {
            (Change::Write(path, b"local edit\n"), keeper_remove(path))
        };
        live::change(&ws, &[edit, Change::Mtime(path, 125)]);
        f.apply("lane", vec![peer]);
        let failure = ws.commit_captured(&options()).unwrap_err();
        keeper_stopped(&failure);
        assert_eq!(live::live(&ws, path).unwrap(), b"local edit\n");
        assert!(!ws.has_pending_merge().unwrap());
        if save_over {
            assert_eq!(
                live::committed(&f, "lane", path).as_deref(),
                Some("peer edit\n")
            );
        } else {
            keeper_check_absent(&f, path);
        }
        ws.close().unwrap();
        f.cleanup();
    }
}
