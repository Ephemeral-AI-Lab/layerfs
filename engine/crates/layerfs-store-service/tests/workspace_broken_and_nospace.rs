//! Acceptance checks contrasting `NoSpace` maintenance failure (not `broken`,
//! keeps `ask_again` recovery semantics) with non-`NoSpace` maintenance failure
//! and job panics (marks only that Workspace `broken`, preserves first cause,
//! and still allows clean close/retire).
#[allow(dead_code)]
#[path = "support/installed_store.rs"]
mod installed;
#[allow(dead_code)]
#[path = "support/live.rs"]
mod live;
#[path = "support/reclaim_pin.rs"]
mod reclaim_pin;
#[allow(dead_code)]
#[path = "support/sdk.rs"]
mod support;

use layerfs_content::filesystem::PathName;
use layerfs_history::records::GcScopeKind;
use layerfs_history::CommitOutcome;
use layerfs_overlay::OverlayError;
use layerfs_protocol::sdk::{SdkCall, SdkValue};
use layerfs_store_service::store::{
    BoundWorkspace, CommitError, CommitFailure, CommitOptions, CommitPhase,
};
use layerfs_store_service::{methods, OwnerError, ServiceClass};
use layerfs_vfs::{Operation, Outcome, Position, Time, ViewStat};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

fn until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::yield_now();
    }
}

fn quota_fixture(label: &str) -> support::Fixture {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let fixture = support::Fixture::with_quota(label, 600, |source| {
        std::fs::write(source.join("keep.txt"), b"kept\n").unwrap();
        1
    });
    fixture.fork("lane");
    fixture
}

fn mutate(
    workspace: &BoundWorkspace,
    source_id: u64,
    run: impl FnOnce(u64, &dyn Fn(Operation) -> Option<ViewStat>),
) {
    let operation = workspace.operation().unwrap();
    let route = operation.workspace().route();
    let source = operation
        .overlay()
        .acquire_base_source(route, source_id)
        .unwrap();
    let view = operation.workspace().view_for_source(source).unwrap();
    let root = view.root_serial();
    let apply = |op: Operation| {
        let outcome = operation
            .workspace()
            .mutate(
                operation.overlay(),
                operation.ports(),
                &view,
                op,
                Time {
                    seconds: 123,
                    nanoseconds: 0,
                },
            )
            .unwrap();
        let Outcome::Applied { publication, stat } = outcome else {
            panic!("Workspace mutation failed: {outcome:?}");
        };
        operation.overlay().reply_attempted(publication).unwrap();
        stat
    };
    run(root, &apply);
    drop(view);
    operation
        .overlay()
        .release_base_source(route, source)
        .unwrap();
}

fn create_file(apply: &dyn Fn(Operation) -> Option<ViewStat>, parent: u64, name: &str) -> u64 {
    apply(Operation::Create {
        parent,
        name: PathName::new(name).unwrap(),
        mode: 0o644,
    })
    .expect("created")
    .serial
}

struct Folding {
    workspace: Arc<BoundWorkspace>,
    /// Keeps the fold from its first step on the reclaim thread.
    pin: reclaim_pin::ReclaimPin,
    /// The Workspace whose lock the pin holds.
    pinned: BoundWorkspace,
    room: Vec<u64>,
}
impl Folding {
    /// Lets the reclaim thread run the fold; the pinned Workspace closes.
    fn release(pin: reclaim_pin::ReclaimPin, pinned: BoundWorkspace) {
        pin.release();
        pinned.close().unwrap();
    }
}

fn folding_in_full_overlay(fixture: &support::Fixture, id: u8) -> Folding {
    let workspace = Arc::new(live::bind(fixture, id, "lane"));
    mutate(&workspace, 9600, |root, apply| {
        for index in 0..200 {
            let name = format!("cap-{index:03}");
            let serial = create_file(apply, root, &name);
            let data = format!("payload of {name}\n").into_bytes();
            apply(Operation::Write {
                serial,
                position: Position::At(0),
                data: data.into(),
            });
        }
    });
    let pinned = live::bind(fixture, id + 0x10, "lane");
    let pin = reclaim_pin::ReclaimPin::hold(&fixture.owner.client(), pinned.route());
    let mut room = Vec::new();
    let failure = workspace
        .commit(|_, _, _| {
            mutate(&workspace, 9601, |root, apply| {
                for index in 0..8 {
                    let serial = create_file(apply, root, &format!("room-{index}"));
                    apply(Operation::Write {
                        serial,
                        position: Position::At(0),
                        data: vec![2; 64 << 10].into(),
                    });
                    room.push(serial);
                }
            });
            let mut made = 0;
            for size in [64 << 10, 4 << 10] {
                let bytes = vec![1u8; size];
                while live::try_change(
                    &workspace,
                    support::Change::Create(&format!("/fill-{made}"), &bytes),
                )
                .is_ok()
                {
                    made += 1;
                    assert!(made < 4_000, "quota must fill overlay");
                }
            }
            while live::try_change(
                &workspace,
                support::Change::Mkdir(&format!("/filled-{made}")),
            )
            .is_ok()
            {
                made += 1;
                assert!(made < 8_000, "quota must fill overlay");
            }
            Err(CommitError::Context("injected fold trigger"))
        })
        .expect_err("constructor failed");
    assert!(failure.locally_settled, "{failure:?}");
    Folding {
        workspace,
        pin,
        pinned,
        room,
    }
}

fn commit_capture_refused(workspace: &Arc<BoundWorkspace>) -> Box<CommitFailure> {
    let (tx, rx) = mpsc::channel();
    let ws = workspace.clone();
    std::thread::spawn(move || {
        let res = ws.commit(|_, _, _| Err(CommitError::Context("constructed")));
        drop(ws);
        let _ = tx.send(res.map(drop));
    });
    rx.recv_timeout(Duration::from_secs(20))
        .expect("commit did not hang")
        .expect_err("commit refused before capture")
}

#[test]
fn no_space_maintenance_failure_does_not_break_workspace_and_recovers_via_ask_again() {
    let fixture = quota_fixture("nospace-not-broken");
    let Folding {
        workspace,
        pin,
        pinned,
        room,
    } = folding_in_full_overlay(&fixture, 0x91);
    Folding::release(pin, pinned);

    until("NoSpace maintenance failure recorded", || {
        matches!(
            fixture.owner.client().maintenance_failure(),
            Ok(Some(ref err)) if err.is_no_space()
        )
    });

    // NoSpace must NOT mark the Workspace broken.
    assert_eq!(
        workspace.broken(),
        None,
        "NoSpace maintenance failure must not mark Workspace broken"
    );

    // A Commit while still full is refused with MaintenanceStopped(NoSpace), not broken.
    let refused = commit_capture_refused(&workspace);
    assert_eq!(refused.phase, CommitPhase::Capture, "{refused:?}");
    assert!(refused.locally_settled, "{refused:?}");
    assert!(
        matches!(
            &refused.error,
            CommitError::Owner(OwnerError::Unattempted { cause, .. })
                if matches!(cause.as_ref(), OwnerError::MaintenanceStopped(err) if err.is_no_space())
        ),
        "expected MaintenanceStopped(NoSpace), got {refused:?}"
    );
    assert_eq!(workspace.broken(), None);

    // Free space: the next Commit runs ask_again, finishes the fold, and commits cleanly.
    mutate(&workspace, 9602, |_, apply| {
        for serial in &room {
            apply(Operation::SetAttributes {
                serial: *serial,
                mode: None,
                mtime: None,
                size: Some(0),
            });
        }
    });
    let committed = workspace
        .commit_captured(&CommitOptions::default())
        .expect("Commit after freeing space must recover via ask_again");
    assert!(matches!(
        committed.history,
        Some(CommitOutcome::Committed { .. })
    ));
    assert!(fixture
        .owner
        .client()
        .maintenance_failure()
        .unwrap()
        .is_none());
    assert_eq!(workspace.broken(), None);

    workspace.close().unwrap();
    fixture.cleanup();
}

#[test]
fn non_space_maintenance_failure_marks_broken_preserves_first_cause_and_allows_store_calls() {
    let fixture = quota_fixture("non-space-breaks-workspace");
    let Folding {
        workspace,
        pin,
        pinned,
        ..
    } = folding_in_full_overlay(&fixture, 0x92);
    let peer = live::bind(&fixture, 0x93, "lane");
    let route = workspace.route();
    let overlay_file = fixture
        .host
        .directory
        .join(format!("{}.sqlite", route.namespace()));
    let extra_link = overlay_file.with_extension("second-name");
    std::fs::hard_link(&overlay_file, &extra_link).unwrap();
    Folding::release(pin, pinned);

    until("Workspace breaks on non-space maintenance failure", || {
        workspace.broken().is_some()
    });
    let first_cause = workspace.broken().expect("broken cause recorded");
    assert!(!first_cause.is_empty());
    assert_eq!(peer.broken(), None, "peer Workspace must remain unaffected");

    // Removing the link does NOT clear broken; subsequent failures keep the first cause.
    std::fs::remove_file(&extra_link).unwrap();
    let _ = fixture
        .owner
        .client()
        .call(
            route,
            ServiceClass::General,
            None,
            |_| -> Result<(), OverlayError> { panic!("later-panic-must-not-replace-first-cause") },
        )
        .expect_err("broken Workspace refuses jobs");
    assert_eq!(workspace.broken().as_deref(), Some(first_cause.as_str()));

    // Peer Workspace and Store file.read call continue to succeed.
    live::change(&peer, &[support::Change::Create("/peer.txt", b"ok\n")]);
    let peer_commit = peer
        .commit_captured(&CommitOptions::default())
        .expect("peer Commit must succeed");
    assert!(matches!(
        peer_commit.history,
        Some(CommitOutcome::Committed { .. })
    ));
    let read = methods::call(
        &fixture.service,
        &SdkCall {
            method: "file.read".into(),
            args: SdkValue::map([
                ("project", SdkValue::text("installed")),
                ("branch", SdkValue::text("lane")),
                ("path", SdkValue::text("/peer.txt")),
            ]),
        },
    )
    .expect("Store file.read must succeed beside broken Workspace");
    assert_eq!(read.get_text("text"), Some("ok\n"));

    // Closing + retiring the broken Workspace succeeds, deletes its file, and clears its gc_intent.
    workspace
        .close()
        .expect("closing broken Workspace succeeds");
    drop(workspace);
    let ns = route.namespace();
    fixture.owner.client().retire_namespace(ns).unwrap();
    assert!(
        !overlay_file.exists(),
        "retired broken overlay file deleted"
    );

    peer.close().unwrap();
    drop(peer);
    assert!(fixture
        .service
        .store
        .history()
        .gc_intents(GcScopeKind::Branch, live::branch("lane").as_slice())
        .unwrap()
        .is_empty());
    fixture.cleanup();
}

#[test]
fn catching_an_uncertain_engine_error_cannot_make_the_job_succeed() {
    let fixture = quota_fixture("caught-engine-error");
    let workspace = live::bind(&fixture, 0x94, "lane");
    let route = workspace.route();
    let file = fixture
        .host
        .directory
        .join(format!("{}.sqlite", route.namespace()));
    let link = file.with_extension("extra-link");
    std::fs::hard_link(&file, &link).unwrap();
    let client = fixture.owner.client();
    let result = client.call(route, ServiceClass::General, None, |db| {
        let _ = db.allocation();
        Ok(())
    });
    std::fs::remove_file(link).unwrap();
    result.expect_err("a caught allocation failure must still break the job");
    assert!(workspace.broken().is_some());
    workspace.close().unwrap();
    drop(workspace);
    client.retire_namespace(route.namespace()).unwrap();
    assert!(!file.exists());
    drop(client);
    fixture.cleanup();
}
