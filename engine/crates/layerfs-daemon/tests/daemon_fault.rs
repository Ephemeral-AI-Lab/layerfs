//! Injected-panic recovery tests for `layerfs-daemon` and `layerfs-store-service`
//! reclaim (#214), compiled only when the `daemon-fault` feature is enabled:
//! `cargo test -p layerfs-daemon --features daemon-fault --test daemon_fault`
#![cfg(feature = "daemon-fault")]
#[path = "../../layerfs-nfs/tests/support/client.rs"]
#[allow(dead_code)]
mod client;
#[path = "../../layerfs-store-service/tests/support/installed_store.rs"]
#[allow(dead_code)]
mod installed;
#[path = "../../layerfs-store-service/tests/support/reclaim_pin.rs"]
mod reclaim_pin;
#[path = "../../layerfs-store-service/tests/support/sdk.rs"]
#[allow(dead_code)]
mod support;

use layerfs_content::filesystem::PathName;
use layerfs_daemon::workspace::fault::{arm, arm_reclaim, FaultPoint, ReclaimFaultPoint};
use layerfs_daemon::workspace::{
    ExportServing, ExportServingConfig, Failure, Helper, Mounter, Service, Success,
};
use layerfs_daemon::OwnerError;
use layerfs_history::{BranchId, CommitOutcome, HistoryName, LayerStackId, WorkspaceId};
use layerfs_protocol::daemon::{
    Activity, CommitControl, CommitKnowledge, ControlCode, ForcedCleanup, Reply, Request,
    WorkspaceToken,
};
use layerfs_vfs::{Operation, Outcome, Position, Time};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static TEST_SERIAL: Mutex<()> = Mutex::new(());

const LANE: &str = "lane";
const WRITE: usize = 128 * 1024;
const SIZE: usize = 8 * WRITE;

struct Fixture {
    sdk: support::Fixture,
    service: Service,
}

impl Fixture {
    fn new(label: &str) -> Self {
        std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
        let sdk = support::Fixture::new(label, |source| {
            std::fs::write(source.join("seed.txt"), b"seed\n").unwrap();
            1
        });
        sdk.fork(LANE);
        let service = Service::new(sdk.service.store.clone(), &sdk.owner);
        Self { sdk, service }
    }

    fn with_quota(label: &str, pages: u32) -> Self {
        std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
        let sdk = support::Fixture::with_quota(label, pages, |source| {
            std::fs::write(source.join("seed.txt"), b"seed\n").unwrap();
            1
        });
        sdk.fork(LANE);
        let service = Service::new(sdk.service.store.clone(), &sdk.owner);
        Self { sdk, service }
    }

    fn overlay_path(&self, token: WorkspaceToken) -> PathBuf {
        self.sdk
            .host
            .directory
            .join(format!("{}.sqlite", token.namespace))
    }

    fn maintenance(&self) -> (u64, u64) {
        let work = self.sdk.owner.client().diagnostics().unwrap();
        (work.maintenance_jobs, work.maintenance_rows)
    }

    fn cleanup(self) {
        drop(self.service);
        self.sdk.cleanup();
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn bind(fixture: &Fixture, id: u8) -> WorkspaceToken {
    let bound = fixture
        .service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
            target: layerfs_protocol::daemon::BindTarget::Id(BranchId::named(
                LayerStackId::from_authority([23; 16]),
                &HistoryName::new(LANE).unwrap(),
            )),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        })
        .unwrap();
    let Reply::Mounted { token, .. } = bound.reply else {
        panic!("unexpected mount reply: {:?}", bound.reply);
    };
    token
}

fn mount_and_write(fixture: &Fixture, id: u8, writes: usize) -> WorkspaceToken {
    let token = bind(fixture, id);
    let operation = fixture.service.operation(token).unwrap();
    let route = operation.workspace().route();
    let source = operation
        .overlay()
        .acquire_base_source(route, 9100 + u64::from(id))
        .unwrap();
    let view = operation.workspace().view_for_source(source).unwrap();
    let now = Time {
        seconds: 123,
        nanoseconds: 0,
    };
    let apply = |op| {
        let outcome = operation
            .workspace()
            .mutate(operation.overlay(), operation.ports(), &view, op, now)
            .unwrap();
        let Outcome::Applied { publication, stat } = outcome else {
            panic!("mutation failed: {outcome:?}");
        };
        operation.overlay().reply_attempted(publication).unwrap();
        stat
    };
    let serial = apply(Operation::Create {
        parent: view.root_serial(),
        name: PathName::new(&format!("new{id}.bin")).unwrap(),
        mode: 0o644,
    })
    .expect("created inode")
    .serial;
    for index in 0..writes {
        apply(Operation::Write {
            serial,
            position: Position::At((index * WRITE) as u64),
            data: vec![id; WRITE].into(),
        });
    }
    drop(view);
    operation
        .overlay()
        .release_base_source(route, source)
        .unwrap();
    token
}

fn commit(fixture: &Fixture, token: WorkspaceToken) {
    let done = fixture
        .service
        .execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
        .unwrap_or_else(|failure| panic!("Commit failed: {failure:?}"));
    assert!(
        matches!(
            done.reply,
            Reply::Committed {
                merged: None,
                folded: false,
                ..
            } | Reply::Committed {
                merged: Some(_),
                folded: false,
                ..
            }
        ),
        "unexpected commit reply: {:?}",
        done.reply
    );
}

/// Unmounts `token`. While the reclaim thread is on this Workspace, the answer
/// is that the close goes on. Status then answers `Busy` until the file is
/// deleted, and only after that `Missing`.
fn unmount(fixture: &Fixture, token: WorkspaceToken, what: &str) -> Success {
    let closed = fixture.service.unmount(token).expect(what);
    if closed.reply == Reply::UnmountPending(token, CommitKnowledge::Absent) {
        until("the pending close ends", || {
            matches!(
                fixture.service.execute_control(&Request::Status(token)),
                Err(Failure::Rejected(ControlCode::Missing, _))
            )
        });
    } else {
        assert_eq!(
            closed.reply,
            Reply::Unmounted(token, CommitKnowledge::Absent)
        );
    }
    closed
}

fn destroy_after_fault(
    fixture: &Fixture,
    token: WorkspaceToken,
) -> layerfs_protocol::daemon::CommitKnowledge {
    let call = |request| fixture.service.execute_control(&request).unwrap().reply;
    let Reply::Revoked(generation, ticket) = call(Request::RevokeForUnmount(token)) else {
        panic!("expected revocation");
    };
    assert_eq!(generation, token);
    let Reply::UnmountPending(closed, commit) = call(Request::DetachRevoked(token, ticket)) else {
        panic!("expected deferred close");
    };
    assert_eq!(closed, token);
    until("terminal close after unwind", || {
        fixture.service.workspaces() == Some(0)
    });
    commit
}

fn status_activity(fixture: &Fixture, token: WorkspaceToken) -> Activity {
    let status = fixture
        .service
        .execute_control(&Request::Status(token))
        .unwrap();
    let Reply::Status(state) = status.reply else {
        panic!("unexpected status reply: {:?}", status.reply);
    };
    state.activity
}

fn broken_word(fixture: &Fixture, token: WorkspaceToken) -> Option<String> {
    let operation = fixture.service.operation(token).ok()?;
    operation.overlay().broken(operation.workspace().route())
}

#[test]
fn commit_panic_clears_committing_and_allows_force_unmount() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("daemon-fault-commit");
    let token = mount_and_write(&fixture, 1, 1);
    let overlay = fixture.overlay_path(token);
    assert!(overlay.exists());

    let outcome = {
        let _guard = arm(FaultPoint::CommitPublish);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fixture.service.execute_control(&Request::Commit(
                CommitControl {
                    caller: None,
                    token,
                    force: false,
                    message: None,
                    expected: None,
                },
                None,
            ))
        }))
    };
    assert!(outcome.is_err(), "expected injected panic in CommitPublish");
    assert_eq!(
        status_activity(&fixture, token),
        Activity::Uncertain,
        "registry entry must not remain Committing after Commit panic"
    );

    // Destruction releases the overlay without guessing the Commit outcome.
    assert_eq!(
        destroy_after_fault(&fixture, token),
        layerfs_protocol::daemon::CommitKnowledge::Unknown
    );
    assert!(!overlay.exists());
    fixture.cleanup();
}

#[test]
fn post_publish_commit_panic_clears_committing_and_allows_force_unmount() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("daemon-fault-commit-after-run");
    let token = mount_and_write(&fixture, 2, 1);
    let overlay = fixture.overlay_path(token);
    let branch = BranchId::named(
        LayerStackId::from_authority([23; 16]),
        &HistoryName::new(LANE).unwrap(),
    );

    let outcome = {
        let _guard = arm(FaultPoint::CommitAfterRun);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fixture.service.execute_control(&Request::Commit(
                CommitControl {
                    caller: None,
                    token,
                    force: false,
                    message: None,
                    expected: None,
                },
                None,
            ))
        }))
    };
    assert!(
        outcome.is_err(),
        "expected injected panic in CommitAfterRun"
    );

    let branch_head = fixture
        .sdk
        .service
        .store
        .history()
        .branch(branch)
        .unwrap()
        .and_then(|record| record.head_commit)
        .expect("Commit published a new Branch head before CommitAfterRun");
    let status = fixture
        .service
        .execute_control(&Request::Status(token))
        .unwrap();
    let Reply::Status(state) = status.reply else {
        panic!("unexpected status reply: {:?}", status.reply);
    };
    assert_eq!(state.activity, Activity::LocalFailure);
    assert!(
        matches!(
            &state.published,
            Some(CommitOutcome::Committed { record, .. }) if record.id == branch_head
        ),
        "published Commit evidence must match Branch head {branch_head:?}, got {:?}",
        state.published
    );

    let retry_commit = fixture
        .service
        .execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        ))
        .expect_err("second Commit refuses LocalFailure custody with published Commit evidence");
    assert!(
        matches!(
            &retry_commit,
            Failure::Custody(refusal)
                if refusal.code == ControlCode::Unknown
                    && matches!(
                        &refusal.published,
                        Some(CommitOutcome::Committed { record, .. }) if record.id == branch_head
                    )
        ),
        "expected Custody(Unknown) carrying published Commit evidence, got: {retry_commit:?}"
    );

    assert_eq!(
        destroy_after_fault(&fixture, token),
        layerfs_protocol::daemon::CommitKnowledge::Published(Box::new(state.published.unwrap()))
    );
    assert!(!overlay.exists());
    fixture.cleanup();
}

#[test]
fn teardown_panic_clears_closing_and_allows_force_unmount() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("daemon-fault-teardown");
    let token = mount_and_write(&fixture, 3, 1);
    let overlay = fixture.overlay_path(token);

    let outcome = {
        let _guard = arm(FaultPoint::TeardownClose);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            fixture.service.unmount(token)
        }))
    };
    assert!(outcome.is_err(), "expected injected panic in TeardownClose");
    assert_eq!(
        status_activity(&fixture, token),
        Activity::Uncertain,
        "registry entry must not remain Closing after Unmount panic"
    );

    let done = fixture.service.unmount(token).unwrap();
    assert_eq!(
        done.reply,
        Reply::Unmounted(token, layerfs_protocol::daemon::CommitKnowledge::Unknown)
    );
    assert!(!overlay.exists());
    fixture.cleanup();
}

#[test]
fn reclaim_step_panic_clears_poison_and_running_deletes_overlay_and_continues() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("daemon-fault-reclaim");

    let token_a = mount_and_write(&fixture, 4, SIZE / WRITE);
    let token_b = mount_and_write(&fixture, 5, SIZE / WRITE);
    let overlay_a = fixture.overlay_path(token_a);
    let overlay_b = fixture.overlay_path(token_b);
    assert!(overlay_a.exists() && overlay_b.exists());

    // Arm StepAfterMaintain before waking reclaim for Workspace A: `step` holds
    // `shared.state` while panicking after `db.maintain`.
    commit(&fixture, token_a);
    {
        let _guard = arm_reclaim(ReclaimFaultPoint::StepAfterMaintain);
        fixture.service.reclaim_after_commit(token_a);
        until("reclaim step failure recorded for Workspace A", || {
            broken_word(&fixture, token_a).is_some_and(|why| why.contains("reclaim step panicked"))
        });
    }

    // Releasing the broken binding deletes its overlay.
    let unmounted_a = unmount(
        &fixture,
        token_a,
        "discarding unmount after reclaim step panic must succeed",
    );
    drop(unmounted_a);
    assert!(
        !overlay_a.exists(),
        "Workspace A's overlay file must be deleted by unmount after reclaim panic"
    );

    // Commit and hit TurnLoop panic on Workspace B, wait deterministically until
    // RunningGuard records the turn panic and clears `queue.running`, unmount B,
    // then reclaim Workspace C on the SAME surviving `layerfs-reclaim` thread.
    commit(&fixture, token_b);
    {
        let _loop_guard = arm_reclaim(ReclaimFaultPoint::TurnLoop);
        fixture.service.reclaim_after_commit(token_b);
        until("TurnLoop panic recorded and guard released", || {
            broken_word(&fixture, token_b).is_some_and(|why| why.contains("reclaim turn panicked"))
        });
    }
    let unmounted_b = unmount(
        &fixture,
        token_b,
        "Workspace B unmount succeeds after TurnLoop panic",
    );
    drop(unmounted_b);
    assert!(!overlay_b.exists());

    let token_c = mount_and_write(&fixture, 6, SIZE / WRITE);
    let overlay_c = fixture.overlay_path(token_c);
    let (_, rows_before) = fixture.maintenance();
    commit(&fixture, token_c);
    fixture.service.reclaim_after_commit(token_c);
    until("reclaim thread continues serving Workspace C", || {
        fixture.maintenance().1 > rows_before
    });
    let unmounted_c = unmount(&fixture, token_c, "Workspace C unmount succeeds");
    drop(unmounted_c);
    assert!(!overlay_c.exists());
    fixture.cleanup();
}

/// Only a step refused for lack of space is tried again by a later Commit: a
/// fold stopped by anything else stays stopped, with the cause it had. The
/// injected panic comes once, so a step tried again would succeed.
#[test]
fn a_fold_stopped_by_a_panic_is_not_tried_again_by_a_commit() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new("daemon-fault-fold");
    let token = mount_and_write(&fixture, 8, 1);
    let operation = fixture.service.operation(token).unwrap();
    let route = operation.workspace().route();
    let client = fixture.sdk.owner.client();
    // Another Workspace, with nothing queued, keeps the reclaim thread from
    // the fold until the fault is armed.
    let pinned = bind(&fixture, 9);
    let pinned_route = fixture
        .service
        .operation(pinned)
        .unwrap()
        .workspace()
        .route();
    let pin = reclaim_pin::ReclaimPin::hold(&client, pinned_route);
    let capture = operation.overlay().capture(route).unwrap();
    operation.overlay().resolve_failed(route, capture).unwrap();
    let overlay = fixture.overlay_path(token);
    let kept = {
        let _guard = arm_reclaim(ReclaimFaultPoint::StepBeforeMaintain);
        pin.release();
        let mut kept = None;
        until("the fold step fails", || {
            if let Err(OwnerError::Retained(cause)) = client.maintenance_failure() {
                kept = Some(cause);
                true
            } else {
                false
            }
        });
        kept.unwrap()
    };
    let steps = fixture.maintenance();
    for _ in 0..2 {
        let refused = fixture
            .service
            .execute_control(&Request::Commit(
                CommitControl {
                    caller: None,
                    token,
                    force: false,
                    message: None,
                    expected: None,
                },
                None,
            ))
            .expect_err("the fold a Commit waits for is stopped");
        assert!(
            matches!(
                &refused,
                Failure::Kernel(k)
                    if k.code == ControlCode::Failed
                        && k.phase == "workspace:broken"
                        && k.detail.contains("reclaim step panicked")
            ),
            "{refused:?}"
        );
        let now = match client.maintenance_failure() {
            Err(OwnerError::Retained(cause)) => cause,
            other => panic!("expected the retained broken cause, got: {other:?}"),
        };
        assert!(Arc::ptr_eq(&kept, &now), "{kept:?} became {now:?}");
    }
    assert_eq!(fixture.maintenance(), steps, "a step ran");
    drop(operation);
    let _unmounted = unmount(
        &fixture,
        token,
        "a stopped Workspace is unmounted with its changes discarded",
    );
    assert!(!overlay.exists());
    fixture.service.unmount(pinned).unwrap();
    fixture.cleanup();
}

#[test]
fn make_room_panic_preserves_state_lock_and_allows_unmount() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::with_quota("daemon-fault-make-room", 600);
    let token = mount_and_write(&fixture, 7, 2);
    let overlay = fixture.overlay_path(token);
    commit(&fixture, token);

    // Next mutation sees `space_below(ROOM_FLOOR)` and enters `make_room`, which
    // catches `StepAfterMaintain` inside `step_locked` without poisoning `Shared::state`.
    let operation = fixture.service.operation(token).unwrap();
    let route = operation.workspace().route();
    let source = operation
        .overlay()
        .acquire_base_source(route, 9200)
        .unwrap();
    let view = operation.workspace().view_for_source(source).unwrap();
    let now = Time {
        seconds: 124,
        nanoseconds: 0,
    };
    let outcome = {
        let _guard = arm_reclaim(ReclaimFaultPoint::StepAfterMaintain);
        operation.workspace().mutate(
            operation.overlay(),
            operation.ports(),
            &view,
            Operation::Create {
                parent: view.root_serial(),
                name: PathName::new("after-make-room.txt").unwrap(),
                mode: 0o644,
            },
            now,
        )
    };
    drop(view);
    let released = operation.overlay().release_base_source(route, source);
    drop(operation);
    assert!(
        outcome.is_err() && format!("{outcome:?}").contains("reclaim step panicked"),
        "mutation must be refused after make_room panic broke the Workspace: {outcome:?}"
    );
    assert!(
        released.is_err() && format!("{released:?}").contains("reclaim step panicked"),
        "the broken Workspace refuses base source release: {released:?}"
    );
    let broken = broken_word(&fixture, token).expect("make_room panic marks the Workspace broken");
    assert!(broken.contains("reclaim step panicked"), "{broken:?}");
    assert!(
        matches!(
            fixture.sdk.owner.client().maintenance_failure(),
            Err(OwnerError::Retained(_))
        ),
        "make_room panic must record the broken cause cleanly"
    );
    let unmounted = unmount(
        &fixture,
        token,
        "unmount after make_room panic succeeds cleanly",
    );
    drop(unmounted);
    assert!(!overlay.exists());
    fixture.cleanup();
}

#[test]
fn nfs_definite_refusal_allows_only_a_fresh_ticket_to_retry_detach() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let sdk = support::Fixture::new("daemon-fault-nfs", |source| {
        std::fs::write(source.join("seed.txt"), b"seed\n").unwrap();
        1
    });
    sdk.fork(LANE);
    let mounts = sdk.host.directory.join("nfs-mounts");
    let log = sdk.host.directory.join("nfs-helpers.log");
    std::fs::create_dir_all(&mounts).unwrap();
    let helper = |what: &str| {
        Helper(vec![
            "sh".into(),
            "-c".into(),
            format!("echo {what} {{port}} {{dir}} >> {}", log.display()),
        ])
    };
    let mounter = Mounter {
        mount: helper("mount"),
        force: Helper(vec![
                "sh".into(),
                "-c".into(),
                format!(
                    "echo force >> {0}; if test ! -f {0}.once; then touch {0}.once; echo busy >&2; exit 1; fi",
                    log.display()
                ),
        ]),
        flush: Some(helper("flush")),
    };
    let export = Arc::new(ExportServing::start(ExportServingConfig::new(
        mounts, 501, 20, mounter,
    )));
    let service = Service::with_export(sdk.service.store.clone(), &sdk.owner, export);
    let branch = BranchId::named(
        LayerStackId::from_authority([23; 16]),
        &HistoryName::new(LANE).unwrap(),
    );
    let bound = service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([8; 32]).unwrap(),
            target: layerfs_protocol::daemon::BindTarget::Id(branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        })
        .unwrap();
    let Reply::Mounted {
        token,
        ready: Some(_),
        ..
    } = bound.reply
    else {
        panic!("unexpected mount reply: {:?}", bound.reply);
    };
    let overlay = sdk
        .host
        .directory
        .join(format!("{}.sqlite", token.namespace));

    let call = |request| service.execute_control(&request).map(|done| done.reply);
    assert_eq!(
        call(Request::RevokeForUnmount(token)).unwrap(),
        Reply::Revoked(token, 1)
    );
    let refused = call(Request::DetachRevoked(token, 1)).unwrap_err().wire();
    assert_eq!(refused.phase, "unmount:still_mounted", "{refused:?}");
    assert_eq!(refused.code, ControlCode::Failed, "{refused:?}");
    let Reply::Status(state) = call(Request::Status(token)).unwrap() else {
        panic!("missing kept export");
    };
    assert_eq!(state.activity, Activity::Uncertain);
    assert_eq!(
        state.broken.as_deref(),
        Some(layerfs_protocol::daemon::DETACH_RETRYABLE)
    );
    assert_eq!(
        call(Request::RevokeForUnmount(token)).unwrap(),
        Reply::Revoked(token, 2)
    );
    assert!(call(Request::DetachRevoked(token, 1)).is_err());
    let Reply::ForceUnmounted(pending) = call(Request::DetachRevoked(token, 2)).unwrap() else {
        panic!("expected a pending detach receipt");
    };
    assert_eq!(pending.token, token);
    assert_eq!(pending.cleanup, ForcedCleanup::Held);
    let deadline = Instant::now() + Duration::from_secs(5);
    while overlay.try_exists().unwrap() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .filter(|line| *line == "force")
            .count(),
        2
    );
    drop(service);
    sdk.cleanup();
}

/// A panic in one NFS call fences that Workspace's export alone: the call
/// and every later one answer `NFS3ERR_IO`, the Workspace is broken (its
/// Commit refused), and a sibling Workspace of the same daemon keeps serving
/// and commits. Both then unmount through the one terminal path.
#[test]
fn nfs_call_panic_breaks_only_its_workspace() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let sdk = support::Fixture::new("daemon-fault-nfs-sibling", |source| {
        std::fs::write(source.join("seed.txt"), b"seed\n").unwrap();
        1
    });
    sdk.fork(LANE);
    let mounts = sdk.host.directory.join("nfs-mounts");
    let log = sdk.host.directory.join("nfs-paths.log");
    std::fs::create_dir_all(&mounts).unwrap();
    let mounter = Mounter {
        mount: Helper(vec![
            "sh".into(),
            "-c".into(),
            format!("echo {{port}} {{export}} >> {}", log.display()),
        ]),
        force: Helper(vec!["true".into()]),
        flush: Some(Helper(vec!["true".into()])),
    };
    let export = Arc::new(ExportServing::start(ExportServingConfig::new(
        mounts, 501, 20, mounter,
    )));
    let service = Service::with_export(sdk.service.store.clone(), &sdk.owner, export);
    let branch = BranchId::named(
        LayerStackId::from_authority([23; 16]),
        &HistoryName::new(LANE).unwrap(),
    );
    let call = |request| service.execute_control(&request).map(|done| done.reply);
    let serve = |id: u8| {
        let Reply::Mounted {
            token,
            ready: Some(ready),
            ..
        } = call(Request::Mount {
            workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
            target: layerfs_protocol::daemon::BindTarget::Id(branch),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        })
        .unwrap()
        else {
            panic!("mount failed");
        };
        let port = ready.receipt.mount_id;
        let logged = std::fs::read_to_string(&log).unwrap();
        let path = (logged.lines())
            .find_map(|line| line.strip_prefix(&format!("{port} ")))
            .expect("the mount helper's line")
            .to_owned();
        let address = std::net::SocketAddr::from(([127, 0, 0, 1], u16::try_from(port).unwrap()));
        let mut nfs = client::Client::connect(address, 501, 20);
        let root = nfs.mnt(&path);
        (token, nfs, root)
    };
    let (broken, mut first, first_root) = serve(11);
    let (sibling, mut second, second_root) = serve(12);
    first.lookup(&first_root, b"seed.txt").unwrap();

    let fault = arm(FaultPoint::ExportRequest);
    assert_eq!(first.lookup(&first_root, b"seed.txt").map(|_| ()), Err(5));
    drop(fault);
    assert_eq!(first.getattr(&first_root).map(|_| ()), Err(5));
    let Reply::Status(state) = call(Request::Status(broken)).unwrap() else {
        panic!("missing status");
    };
    let cause = state
        .broken
        .expect("the fenced export breaks its Workspace");
    assert!(cause.contains("daemon-fault: ExportRequest"), "{cause}");
    match call(Request::Commit(
        CommitControl {
            caller: None,
            token: broken,
            force: false,
            message: None,
            expected: None,
        },
        None,
    )) {
        Err(Failure::Kernel(refusal)) => assert_eq!(refusal.phase, "workspace:broken"),
        other => panic!("expected workspace:broken, got {other:?}"),
    }

    // The sibling serves, changes and commits.
    let (seed, _) = second.lookup(&second_root, b"seed.txt").unwrap();
    assert_eq!(second.read_all(&seed, 4096), b"seed\n");
    second.touch(&second_root, b"sibling.txt", 0o644).unwrap();
    let Reply::Status(state) = call(Request::Status(sibling)).unwrap() else {
        panic!("missing status");
    };
    assert!(state.broken.is_none(), "{:?}", state.broken);
    let committed = call(Request::Commit(
        CommitControl {
            caller: None,
            token: sibling,
            force: false,
            message: None,
            expected: None,
        },
        None,
    ))
    .unwrap();
    assert!(
        matches!(
            committed,
            Reply::Committed {
                merged: None,
                folded: false,
                ..
            }
        ),
        "{committed:?}"
    );

    drop((first, second));
    for token in [broken, sibling] {
        let Reply::ForceUnmounted(_done) = service.unmount(token).unwrap().reply else {
            panic!("expected a detached receipt");
        };
    }
    until("both Workspaces closed", || service.workspaces() == Some(0));
    drop(service);
    sdk.cleanup();
}

#[test]
fn interrupted_attach_never_becomes_a_clean_unattached_binding() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut fixture = Fixture::new("daemon-fault-attach-unknown");
    let config = ExportServingConfig::new(
        fixture.sdk.host.directory.join("mounts"),
        501,
        20,
        Mounter {
            mount: Helper(vec!["false".into()]),
            force: Helper(vec!["false".into()]),
            flush: None,
        },
    );
    fixture.service = Service::with_export(
        fixture.sdk.service.store.clone(),
        &fixture.sdk.owner,
        Arc::new(ExportServing::start(config)),
    );
    let call = |request| {
        fixture
            .service
            .execute_control(&request)
            .map(|done| done.reply)
    };
    let workspace = WorkspaceId::from_authority([13; 32]).unwrap();
    let fault = arm(FaultPoint::AttachMount);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        call(Request::Mount {
            workspace,
            target: layerfs_protocol::daemon::BindTarget::Id(BranchId::named(
                LayerStackId::from_authority([23; 16]),
                &HistoryName::new(LANE).unwrap(),
            )),
            place: layerfs_protocol::daemon::MountPlace::default(),
            options: layerfs_protocol::daemon::MountOptions::default(),
        })
    }))
    .is_err());
    drop(fault);
    let token = layerfs_protocol::daemon::WorkspaceToken {
        workspace,
        namespace: 1,
    };
    let Reply::Status(status) = call(Request::Status(token)).unwrap() else {
        panic!("missing status")
    };
    assert_eq!(status.activity, Activity::Uncertain);
    let mount = status.kernel.unwrap();
    assert!(!mount.mounted);
    assert!(!mount.detached && mount.ready.is_none());
    let refusal = call(Request::RevokeForUnmount(token)).unwrap_err().wire();
    assert_eq!(refusal.code, ControlCode::Unknown);
    assert_eq!(refusal.phase, "force:admission");
    fixture.cleanup();
}
