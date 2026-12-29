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
