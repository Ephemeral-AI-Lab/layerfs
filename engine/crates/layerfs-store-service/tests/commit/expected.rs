//! A Workspace Commit made over one head only (`CommitOptions::expected`,
//! `--expected`) and a forced Commit. The expected head is checked when the
//! head is read and again inside the publication's own transaction, so a
//! head that moves after the check, even inside the lane, is refused
//! `HeadMoved` with nothing published. A forced Commit without an explicit expectation
//! may displace only the head it read before entering the lane.
use crate::live;
use crate::support;

use layerfs_history::{CommitId, CommitOutcome, HistoryError, NodeId};
use layerfs_protocol::sdk::{node_text, SdkValue};
use layerfs_store_service::store::{BoundWorkspace, CommitError, CommitOptions, CommitPhase};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use std::{cell::Cell, sync::Once};
use support::Change;

fn tmp() {
    static SET: Once = Once::new();
    SET.call_once(|| std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR")));
}

fn base(source: &std::path::Path) -> usize {
    std::fs::write(source.join("a.txt"), b"alpha\n").unwrap();
    std::fs::write(source.join("b.txt"), b"bravo\n").unwrap();
    2
}

fn head(fixture: &support::Fixture) -> Option<CommitId> {
    fixture
        .service
        .store
        .history()
        .branch_snapshot(live::branch("lane"))
        .unwrap()
        .unwrap()
        .branch
        .head_commit
}

/// Another Workspace commits `bytes` to `/b.txt` on the lane.
fn land(fixture: &support::Fixture, id: u8, bytes: &[u8]) -> CommitId {
    fixture.workspace_commit("lane", &[Change::Write("/b.txt", bytes)], id, || {});
    head(fixture).expect("landed")
}

fn options(force: bool, expected: Option<CommitId>) -> CommitOptions {
    CommitOptions {
        caller: None,
        force,
        message: Some("expected".into()),
        expected: expected.map(NodeId::Commit),
        writeback: false,
    }
}

/// Commits `workspace` while, as the lane is about to be taken, another
/// Workspace lands a Commit on the lane: the head moves inside the window
/// a read before the lane cannot see.
fn commit_racing_lane(
    fixture: &support::Fixture,
    workspace: &BoundWorkspace,
    options: &CommitOptions,
    lander: u8,
    phase: &'static str,
) -> (
    Result<
        layerfs_store_service::store::CommitSuccess,
        Box<layerfs_store_service::store::CommitFailure>,
    >,
    CommitId,
) {
    let landed = std::rc::Rc::new(Cell::new(None));
    let busy = std::rc::Rc::new(Cell::new(false));
    let set = landed.clone();
    let host = fixture as *const support::Fixture as usize;
    let recording = Recording::start();
    mark_phases(Some(Box::new(move |name, end| {
        // Once, at the first lane of this Commit; the landing Commit's own
        // phases pass through here too and are ignored.
        if name == phase && !end && set.get().is_none() && !busy.get() {
            // SAFETY: the fixture outlives this Commit, which runs on this
            // thread; the hook is removed before the fixture is used again.
            let fixture = unsafe { &*(host as *const support::Fixture) };
            busy.set(true);
            // Bytes of its own, so the landing is never UpToDate.
            let bytes = format!("landed by {lander}\n");
            set.set(Some(land(fixture, lander, bytes.as_bytes())));
            busy.set(false);
        }
    })));
    let result = workspace.commit_captured(options);
    mark_phases(None);
    drop(recording);
    (
        result,
        landed.get().expect("a Commit landed before the lane"),
    )
}

#[test]
fn the_callers_attempt_identifies_the_publication_after_the_head_moves() {
    tmp();
    let fixture = support::Fixture::new("caller-attempt", base);
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 61, "lane");
    live::change(&workspace, &[Change::Write("/a.txt", b"ours!\n")]);
    let attempt = layerfs_history::CommitAttempt::from_bytes([0xab; 16]);
    workspace
        .commit_captured_attempt(&options(false, None), Some(attempt))
        .unwrap();
    let ours = head(&fixture).unwrap();
    assert_ne!(land(&fixture, 62, b"later\n"), ours);
    let history = fixture.service.store.history();
    assert_eq!(
        history.commit_by_attempt(attempt).unwrap().unwrap().id,
        ours
    );
    let record = history.commit_by_attempt(attempt).unwrap().unwrap();
    let bound = workspace.snapshot().unwrap();
    assert_eq!(record.meta.branch, Some(bound.branch.id));
    assert_ne!(record.meta.branch, Some(live::branch("sibling")));
    assert_eq!(record.meta.attempt, Some(attempt));
    let unused = layerfs_history::CommitAttempt::from_bytes([0xcd; 16]);
    assert!(history.commit_by_attempt(unused).unwrap().is_none());
    workspace.close().unwrap();
    fixture.cleanup();
}

#[test]
fn a_moved_expected_head_is_refused_before_the_merge() {
    tmp();
    let fixture = support::Fixture::new("expected-moved", base);
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 61, "lane");
    let bound = head(&fixture);
    live::change(&workspace, &[Change::Write("/a.txt", b"ours!\n")]);
    let theirs = land(&fixture, 62, b"theirs\n");
    let refused = workspace
        .commit_captured(&CommitOptions {
            caller: None,
            expected: Some(match bound {
                Some(id) => NodeId::Commit(id),
                None => NodeId::Layer(
                    fixture
                        .service
                        .store
                        .history()
                        .branch_snapshot(live::branch("lane"))
                        .unwrap()
                        .unwrap()
                        .branch
                        .base_layer,
                ),
            }),
            ..options(false, None)
        })
        .expect_err("head moved");
    assert!(
        matches!(
            &refused.error,
            CommitError::History(HistoryError::HeadMoved(_))
        ),
        "{refused:?}"
    );
    assert!(refused.locally_settled, "{refused:?}");
    assert_eq!(head(&fixture), Some(theirs), "nothing published");
    // The change is kept; over the head it now expects, it merges.
    let merged = workspace
        .commit_captured(&options(false, Some(theirs)))
        .unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(merged.merge.is_some(), "merged");
    assert_eq!(
        live::committed(&fixture, "lane", "/a.txt").as_deref(),
        Some("ours!\n")
    );
    workspace.close().unwrap();
    fixture.cleanup();
}

/// The head moves after the expected head was checked and merged with:
/// the in-lane step does not merge with it and the publication refuses it.
#[test]
fn an_expected_head_that_moves_in_the_lane_is_refused() {
    tmp();
    let fixture = support::Fixture::new("expected-lane", base);
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 63, "lane");
    live::change(&workspace, &[Change::Write("/a.txt", b"ours!\n")]);
    land(&fixture, 64, b"theirs\n");
    for force in [false, true] {
        // Expected: the head as it is now, which the head read sees.
        let expected = head(&fixture);
        let (result, landed) = commit_racing_lane(
            &fixture,
            &workspace,
            &options(force, expected),
            70 + u8::from(force),
            "lane",
        );
        let refused = result.expect_err("head moved in the lane");
        assert!(
            matches!(
                &refused.error,
                CommitError::History(HistoryError::HeadMoved(_))
            ),
            "force {force}: {refused:?}"
        );
        assert_eq!(refused.phase, CommitPhase::Publish, "{refused:?}");
        assert!(refused.locally_settled, "{refused:?}");
        assert_eq!(head(&fixture), Some(landed), "nothing published");
    }
    assert_eq!(live::live(&workspace, "/a.txt").unwrap(), b"ours!\n");
    workspace.close().unwrap();
    fixture.cleanup();
}

#[test]
fn revocation_prevents_a_new_dispatch_only_on_the_old_mount() {
    tmp();
    for (force, phase) in [(false, "publish.fused"), (true, "publish")] {
        let fixture = support::Fixture::new("revoke", base);
        fixture.fork("lane");
        let old = std::sync::Arc::new(live::bind(&fixture, 81, "lane"));
        live::change(&old, &[Change::Write("/a.txt", b"old\n")]);
        let revoke = old.clone();
        let recording = Recording::start();
        mark_phases(Some(Box::new(move |name, end| {
            if name == phase && !end {
                revoke.revoke_publication();
                // The finalizer cannot steal custody before this Commit exits.
                assert!(matches!(
                    revoke.close(),
                    Err(layerfs_store_service::store::CloseError::Owner(
                        layerfs_store_service::OwnerError::InvalidAdmission
                    ))
                ));
            }
        })));
        let result = old.commit_captured(&options(force, None));
        mark_phases(None);
        drop(recording);
        let refused = result.expect_err(phase);
        assert!(matches!(
            refused.error,
            CommitError::Context("mount revoked")
        ));
        assert!(!refused.locally_settled, "no fold on terminal revocation");
        assert!(old.broken().is_some());
        assert_eq!(head(&fixture), None);
        let landed = land(&fixture, 82, b"new\n");
        assert!(old.commit_captured(&options(force, None)).is_err());
        assert_eq!(head(&fixture), Some(landed));
        old.close().unwrap();
        fixture.cleanup();
    }
}

#[test]
fn clean_force_pins_the_head_before_capture() {
    tmp();
    let fixture = support::Fixture::new("force-first-head", base);
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 85, "lane");
    let observed = land(&fixture, 86, b"first\n");
    let (result, landed) =
        commit_racing_lane(&fixture, &workspace, &options(true, None), 87, "capture");
    let failure = result.expect_err("another Commit landed after the clean head check");
    assert!(matches!(
        &failure.error,
        CommitError::History(HistoryError::HeadMoved(state))
            if state.expected_head == Some(observed) && state.actual_head == Some(landed)
    ));
    assert_eq!(head(&fixture), Some(landed));
    workspace.close().unwrap();
    fixture.cleanup();
}

/// Without --expected, force still guards the observed head. Race both a
/// base Layer and a Commit newer than the Workspace's captured parent.
#[test]
fn force_refuses_a_head_that_moves_after_its_read() {
    tmp();
    let fixture = support::Fixture::new("force-lane", base);
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 65, "lane");
    live::change(&workspace, &[Change::Write("/a.txt", b"forced\n")]);
    for lander in [72, 76] {
        let observed = head(&fixture);
        let (result, landed) =
            commit_racing_lane(&fixture, &workspace, &options(true, None), lander, "lane");
        let refused = result.expect_err("force must not displace an unseen head");
        assert!(
            matches!(&refused.error, CommitError::History(HistoryError::HeadMoved(state))
                if state.expected_head == observed && state.actual_head == Some(landed)),
            "{refused:?}"
        );
        assert_eq!(refused.phase, CommitPhase::Publish);
        assert!(refused.locally_settled);
        assert_eq!(head(&fixture), Some(landed));
        assert_eq!(live::live(&workspace, "/a.txt").unwrap(), b"forced\n");
    }
    // A new call reads the new head and can displace exactly that Commit.
    let landed = head(&fixture).unwrap();
    let committed = workspace
        .commit_captured(&options(true, None))
        .unwrap_or_else(|failure| panic!("{failure:?}"));
    let Some(CommitOutcome::Committed { displaced, record }) = committed.history else {
        panic!("{:?}", committed.history);
    };
    assert_eq!(displaced, Some(landed));
    assert_eq!(record.parent, None);
    assert_eq!(head(&fixture), Some(record.id));
    assert_eq!(
        live::committed(&fixture, "lane", "/a.txt").as_deref(),
        Some("forced\n")
    );
    workspace.close().unwrap();
    fixture.cleanup();
}

/// `--force --expected` displaces exactly the expected head.
#[test]
fn force_with_expected_displaces_that_head() {
    tmp();
    let fixture = support::Fixture::new("force-expected", base);
    fixture.fork("lane");
    let workspace = live::bind(&fixture, 66, "lane");
    live::change(&workspace, &[Change::Write("/a.txt", b"forced\n")]);
    let theirs = land(&fixture, 67, b"theirs\n");
    let committed = workspace
        .commit_captured(&options(true, Some(theirs)))
        .unwrap_or_else(|failure| panic!("{failure:?}"));
    let Some(CommitOutcome::Committed { displaced, .. }) = committed.history else {
        panic!("{:?}", committed.history);
    };
    assert_eq!(displaced, Some(theirs));
    workspace.close().unwrap();
    fixture.cleanup();
}

#[test]
fn project_stats_commit_pin_requires_current_first_parent_history() {
    tmp();
    let fixture = support::Fixture::new("stats-after-force", base);
    fixture.fork("lane");
    let ancestor = land(&fixture, 73, b"first ancestor\n");
    let workspace = live::bind(&fixture, 74, "lane");
    live::change(&workspace, &[Change::Write("/a.txt", b"forced\n")]);
    let displaced = land(&fixture, 75, b"displaced\n");
    let committed = workspace
        .commit_captured(&options(true, Some(displaced)))
        .unwrap();
    let Some(CommitOutcome::Committed {
        displaced: Some(overwritten),
        record,
    }) = committed.history
    else {
        panic!("expected a forced publication: {:?}", committed.history);
    };
    assert_eq!(overwritten, displaced);
    assert_eq!(record.parent, Some(ancestor));
    workspace.close().unwrap();

    let args = |branch: &str, pin: &str| {
        vec![
            ("branch", SdkValue::text(branch)),
            ("commit", SdkValue::text(pin)),
        ]
    };
    let reported_pin =
        |stats: &SdkValue| stats.get("at").unwrap().get_text("id").unwrap().to_owned();
    let ancestor = node_text(NodeId::Commit(ancestor));
    let displaced = node_text(NodeId::Commit(displaced));
    let forced = node_text(NodeId::Commit(record.id));
    for (selector, fields, want) in [
        (
            "unpinned",
            vec![("branch", SdkValue::text("lane"))],
            &forced,
        ),
        ("head", args("lane", &forced), &forced),
        ("historical", args("lane", &ancestor), &ancestor),
    ] {
        let before = fixture.work();
        let counted = fixture.call("project.stats", fields);
        let work = fixture.since(before);
        assert_eq!(&reported_pin(&counted), want);
        let expected = if want == &ancestor {
            b"alpha\n".len() + b"first ancestor\n".len()
        } else {
            b"forced\n".len() + b"first ancestor\n".len()
        };
        assert_eq!(counted.get_int("logical"), Some(expected as i64));
        println!("stats statement diagnostic selector={selector} sqlite_normal={work:?}");
    }
    for pin in [displaced.as_str(), &displaced[..16]] {
        let refusal = fixture
            .try_call("project.stats", args("lane", pin))
            .unwrap_err();
        assert_eq!(refusal.code, "NoSuchCommit");
    }
    fixture.call("commit.get", vec![("commit", SdkValue::text(&displaced))]);

    fixture.call(
        "branch.fork",
        vec![
            ("name", SdkValue::text("inheritor")),
            ("from", SdkValue::text("lane")),
        ],
    );
    assert_eq!(
        reported_pin(&fixture.call("project.stats", args("lane", &ancestor[..16]))),
        ancestor
    );
    let mut inherited = args("inheritor", &ancestor);
    inherited.push(("path", SdkValue::text("/b.txt")));
    let subtree = fixture.call("project.stats", inherited);
    assert_eq!(reported_pin(&subtree), ancestor);
    let at = subtree.get("at").unwrap();
    assert_eq!(at.get_text("branch"), Some("lane"));
    assert_eq!(
        subtree.get_int("logical"),
        Some(b"first ancestor\n".len() as i64)
    );
    assert_eq!(
        reported_pin(&fixture.call("project.stats", args("inheritor", &ancestor))),
        ancestor
    );
    let layer = node_text(NodeId::Layer(record.base_layer));
    for branch in ["lane", "main"] {
        let published = fixture.call("project.stats", args(branch, &layer));
        assert_eq!(reported_pin(&published), layer);
        assert_eq!(
            published.get("at").unwrap().get_text("branch"),
            Some("main")
        );
        assert_eq!(published.get_int("logical"), Some(12));
    }

    fixture.fork("other");
    let other = fixture.apply(
        "other",
        vec![support::write("/other.txt", "from the second parent\n")],
    );
    let other = other.get_text("head").unwrap();
    let merge = fixture.call(
        "branch.merge",
        vec![
            ("branch", SdkValue::text("lane")),
            ("with", SdkValue::text("other")),
        ],
    );
    let merge = fixture.call(
        "commit.get",
        vec![("commit", SdkValue::text(merge.get_text("commit").unwrap()))],
    );
    assert_eq!(merge.get_text("secondParent"), Some(other));
    let refusal = fixture
        .try_call("project.stats", args("lane", other))
        .unwrap_err();
    assert_eq!(refusal.code, "NoSuchCommit");
    fixture.cleanup();
}

/// #776 R2: a clean Workspace whose head is where it was bound still checks
/// `expected`. Its UpToDate fast path answered success over any named head;
/// it now refuses another head with `HeadMoved`, as the publication does.
#[test]
fn a_clean_workspace_refuses_another_expected_head() {
    tmp();
    let fixture = support::Fixture::new("expected-clean", base);
    fixture.fork("lane");
    let landed = land(&fixture, 66, b"landed before the bind\n");
    let base_layer = fixture
        .service
        .store
        .history()
        .branch_snapshot(live::branch("lane"))
        .unwrap()
        .unwrap()
        .branch
        .base_layer;
    let workspace = live::bind(&fixture, 67, "lane");
    let refused = workspace
        .commit_captured(&CommitOptions {
            caller: None,
            expected: Some(NodeId::Layer(base_layer)),
            ..options(false, None)
        })
        .expect_err("another head than the Branch's");
    assert!(
        matches!(
            &refused.error,
            CommitError::History(HistoryError::HeadMoved(_))
        ),
        "{refused:?}"
    );
    assert_eq!(head(&fixture), Some(landed), "nothing published");
    let answered = workspace
        .commit_captured(&options(false, Some(landed)))
        .unwrap_or_else(|failure| panic!("{failure:?}"));
    assert!(
        matches!(answered.history, Some(CommitOutcome::UpToDate { .. })),
        "{answered:?}"
    );
    workspace.close().unwrap();
    fixture.cleanup();
}

#[test]
fn revocation_after_publication_fences_even_an_immediately_ready_install() {
    tmp();
    for force in [false, true] {
        let fixture = support::Fixture::new("revoke-install", base);
        fixture.fork("lane");
        let old = std::sync::Arc::new(live::bind(&fixture, 83, "lane"));
        live::change(&old, &[Change::Write("/a.txt", b"published\n")]);
        let before = old.snapshot().unwrap().branch.head_commit;
        let revoke = old.clone();
        let recording = Recording::start();
        mark_phases(Some(Box::new(move |name, end| {
            if name == "install" && !end {
                revoke.revoke_publication();
            }
        })));
        let result = old.commit_captured(&options(force, None));
        mark_phases(None);
        drop(recording);
        let failure = result.expect_err("revoked before the install job");
        let Some(CommitOutcome::Committed { record, .. }) = &failure.published else {
            panic!("publication must survive revocation: {failure:?}");
        };
        assert_eq!(head(&fixture), Some(record.id));
        assert_eq!(old.snapshot().unwrap().branch.head_commit, before);
        assert!(!failure.locally_settled);
        old.close().unwrap();
        fixture.cleanup();
    }
}
