//! Injected-panic recovery tests for `layerfs-daemon` and `layerfs-store-service`
//! reclaim (#214), and for a kernel route that panicked or still serves a
//! request (#215), compiled only when the `daemon-fault` feature is enabled:
//! `cargo test -p layerfs-daemon --features daemon-fault --test daemon_fault`
#![cfg(feature = "daemon-fault")]
#[path = "../../layerfs-nfs/tests/support/client.rs"]
#[allow(dead_code)]
mod client;
#[path = "../../layerfs-store-service/tests/support/installed_store.rs"]
#[allow(dead_code)]
mod installed;
#[path = "support/request_retained.rs"]
#[allow(dead_code)]
mod request_retained;
#[path = "../../layerfs-store-service/tests/support/sdk.rs"]
#[allow(dead_code)]
mod support;

use client::{Client, NFS};
use layerfs_content::filesystem::PathName;
use layerfs_daemon::workspace::fault::{
    arm, arm_pause, arm_reclaim, FaultPoint, PauseSite, ReclaimFaultPoint,
};
use layerfs_daemon::workspace::{
    ExportServing, ExportServingConfig, Failure, Helper, Mounter, Service, Success,
};
use layerfs_history::{BranchId, CommitOutcome, HistoryName, LayerStackId, WorkspaceId};
use layerfs_nfs::protocol::{
    rpc::{write_record, Records},
    xdr::Writer,
};
use layerfs_protocol::daemon::{
    Activity, CommitControl, ControlCode, DetachDisposition, MountPhase, MountStatus, ReadyMount,
    Reply, Request, TeardownStage, UnmountControl, WorkspaceStatus, WorkspaceToken,
};
use layerfs_vfs::{Operation, Outcome, Position, Time};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static TEST_SERIAL: Mutex<()> = Mutex::new(());

const LANE: &str = "lane";
const WRITE: usize = 128 * 1024;
const SIZE: usize = 8 * WRITE;
/// `NFS3ERR_IO`: the reply a fenced export gives every call.
const IO: u32 = 5;
const UID: u32 = 501;
const GID: u32 = 20;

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

fn mount_and_write(fixture: &Fixture, id: u8, writes: usize) -> WorkspaceToken {
    let bound = fixture
        .service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
            branch: BranchId::named(
                LayerStackId::from_authority([23; 16]),
                &HistoryName::new(LANE).unwrap(),
            ),
        })
        .unwrap();
    let Reply::Bound { token, .. } = bound.reply else {
        panic!("unexpected mount reply: {:?}", bound.reply);
    };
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
        .execute_control(&Request::Commit(CommitControl {
            author: None,
            token,
            force: false,
            message: None,
            expected: None,
        }))
        .unwrap_or_else(|failure| panic!("Commit failed: {failure:?}"));
    assert!(
        matches!(done.reply, Reply::Committed(_) | Reply::MergeCommitted(_)),
        "unexpected commit reply: {:?}",
        done.reply
    );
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
            fixture
                .service
                .execute_control(&Request::Commit(CommitControl {
                    author: None,
                    token,
                    force: false,
                    message: None,
                    expected: None,
                }))
        }))
    };
    assert!(outcome.is_err(), "expected injected panic in CommitPublish");
    assert_eq!(
        status_activity(&fixture, token),
        Activity::Uncertain,
        "registry entry must not remain Committing after Commit panic"
    );

    // An unattached entry with Uncertain custody refuses ForceUnmount as Unknown
    // (never Busy "Workspace control operation active", #538 item 4).
    let forced = fixture
        .service
        .execute_control(&Request::ForceUnmount {
            token,
            relinquish_unknown: true,
        })
        .expect_err("unattached Uncertain entry refuses ForceUnmount with Unknown, not Busy");
    assert!(
        matches!(&forced, Failure::Kernel(k) if k.code == ControlCode::Unknown),
        "expected Unknown refusal, got: {forced:?}"
    );
    assert!(overlay.exists());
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
            fixture
                .service
                .execute_control(&Request::Commit(CommitControl {
                    author: None,
                    token,
                    force: false,
                    message: None,
                    expected: None,
                }))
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
        .execute_control(&Request::Commit(CommitControl {
            author: None,
            token,
            force: false,
            message: None,
            expected: None,
        }))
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

    let forced = fixture
        .service
        .execute_control(&Request::ForceUnmount {
            token,
            relinquish_unknown: false,
        })
        .expect_err("unattached LocalFailure entry refuses ForceUnmount with Unknown, not Busy");
    assert!(
        matches!(&forced, Failure::Kernel(k) if k.code == ControlCode::Unknown),
        "expected Unknown refusal, got: {forced:?}"
    );
    let _ = overlay;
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
            fixture
                .service
                .execute_control(&Request::Unmount(UnmountControl {
                    token,
                    discard: true,
                }))
        }))
    };
    assert!(outcome.is_err(), "expected injected panic in TeardownClose");
    assert_eq!(
        status_activity(&fixture, token),
        Activity::Uncertain,
        "registry entry must not remain Closing after Unmount panic"
    );

    let forced = fixture
        .service
        .execute_control(&Request::ForceUnmount {
            token,
            relinquish_unknown: true,
        })
        .expect_err("unattached Uncertain entry refuses ForceUnmount with Unknown, not Busy");
    assert!(
        matches!(&forced, Failure::Kernel(k) if k.code == ControlCode::Unknown),
        "expected Unknown refusal, got: {forced:?}"
    );
    let _ = overlay;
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
            fixture
                .sdk
                .owner
                .client()
                .maintenance_failure()
                .unwrap()
                .is_some()
        });
    }

    // Unmount Workspace A: `shared.state` is not poisoned and `queue.running`
    // is clear, so `Unmount` closes `db` cleanly and deletes A's overlay file.
    let unmounted_a = fixture
        .service
        .execute_control(&Request::Unmount(UnmountControl {
            token: token_a,
            discard: false,
        }))
        .expect("unmount after reclaim step panic must succeed");
    assert_eq!(unmounted_a.reply, Reply::Unmounted(token_a));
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
            fixture
                .sdk
                .owner
                .client()
                .maintenance_failure()
                .unwrap()
                .is_some()
        });
    }
    let unmounted_b = fixture
        .service
        .execute_control(&Request::Unmount(UnmountControl {
            token: token_b,
            discard: false,
        }))
        .expect("Workspace B unmount succeeds after TurnLoop panic");
    assert_eq!(unmounted_b.reply, Reply::Unmounted(token_b));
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
    let unmounted_c = fixture
        .service
        .execute_control(&Request::Unmount(UnmountControl {
            token: token_c,
            discard: false,
        }))
        .expect("Workspace C unmount succeeds");
    assert_eq!(unmounted_c.reply, Reply::Unmounted(token_c));
    drop(unmounted_c);
    assert!(!overlay_c.exists());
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
    operation
        .overlay()
        .release_base_source(route, source)
        .unwrap();
    drop(operation);
    assert!(
        matches!(outcome, Ok(Outcome::Applied { .. })),
        "mutation must complete after make_room caught panic: {outcome:?}"
    );
    assert!(
        fixture
            .sdk
            .owner
            .client()
            .maintenance_failure()
            .unwrap()
            .is_some(),
        "make_room panic must record maintenance failure cleanly"
    );
    let unmounted = fixture
        .service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: true,
        }))
        .expect("unmount after make_room panic succeeds cleanly");
    assert_eq!(unmounted.reply, Reply::Unmounted(token));
    drop(unmounted);
    assert!(!overlay.exists());
    fixture.cleanup();
}

#[test]
fn nfs_teardown_panic_retains_export_and_allows_force_unmount() {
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
        unmount: helper("unmount"),
        force: helper("force"),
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
            branch,
        })
        .unwrap();
    let Reply::Bound { token, .. } = bound.reply else {
        panic!("unexpected mount reply: {:?}", bound.reply);
    };
    let overlay = sdk
        .host
        .directory
        .join(format!("{}.sqlite", token.namespace));
    let attached = service.execute_control(&Request::Attach(token)).unwrap();
    assert!(matches!(attached.reply, Reply::Ready(_)));

    // Panic in TeardownClose before detach_helper runs: ExportGuard must retain the
    // serving Exported inside ExportKept at TeardownStage::Detach (`detached == false`).
    let outcome = {
        let _guard = arm(FaultPoint::TeardownClose);
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            service.execute_control(&Request::Unmount(UnmountControl {
                token,
                discard: true,
            }))
        }))
    };
    assert!(outcome.is_err(), "expected injected panic in TeardownClose");

    let status = service.execute_control(&Request::Status(token)).unwrap();
    let Reply::Status(state) = status.reply else {
        panic!("unexpected status reply: {:?}", status.reply);
    };
    assert_eq!(state.activity, Activity::Uncertain);
    let kernel = state.kernel.expect("retained NFS export status");
    assert!(
        !kernel.detached,
        "unmount panic before detach must keep detached=false"
    );
    assert!(
        service.retained_export(token).unwrap().is_some(),
        "export must stay retained instead of silently dropping"
    );

    let repeated = service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: true,
        }))
        .expect_err("second Unmount reports retained Detach custody");
    assert!(
        matches!(
            &repeated,
            Failure::Retained(custody) if custody.stage == TeardownStage::Detach && !custody.detached
        ),
        "expected Detach retained custody with detached=false, got: {repeated:?}"
    );

    let forced = service
        .execute_control(&Request::ForceUnmount {
            token,
            relinquish_unknown: true,
        })
        .expect("ForceUnmount must run force helper and tear down retained export");
    let Reply::ForceUnmounted(done) = forced.reply else {
        panic!("unexpected force reply: {:?}", forced.reply);
    };
    assert_eq!(done.outcome.facts.detach, DetachDisposition::Detached);
    drop(done);
    assert!(!overlay.exists(), "ForceUnmount must delete overlay file");
    let logged = std::fs::read_to_string(&log).unwrap();
    assert!(
        logged.contains("force "),
        "expected force helper call in {logged}"
    );
    drop(service);
    sdk.cleanup();
}

/// One Workspace attached over the NFS route: the export serves on loopback
/// and a recording helper stands in for the host's client mount.
struct Exported {
    sdk: support::Fixture,
    service: Arc<Service>,
    token: WorkspaceToken,
    ready: ReadyMount,
    overlay: PathBuf,
    /// One line per helper the daemon ran.
    log: PathBuf,
}

/// Mounts and attaches Workspace `[id; 32]` of the forked lane over the NFS
/// route. A stop of its export waits `drain_wait` for a call still served.
fn exported(label: &str, id: u8, drain_wait: Duration) -> Exported {
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let sdk = support::Fixture::new(label, |source| {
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
        unmount: helper("unmount"),
        force: helper("force"),
        flush: Some(helper("flush")),
    };
    let mut config = ExportServingConfig::new(mounts, UID, GID, mounter);
    config.drain_wait = drain_wait;
    let export = Arc::new(ExportServing::start(config));
    let service = Arc::new(Service::with_export(
        sdk.service.store.clone(),
        &sdk.owner,
        export,
    ));
    let bound = service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
            branch: BranchId::named(
                LayerStackId::from_authority([23; 16]),
                &HistoryName::new(LANE).unwrap(),
            ),
        })
        .unwrap();
    let Reply::Bound { token, .. } = bound.reply else {
        panic!("unexpected mount reply: {:?}", bound.reply);
    };
    let attached = service.execute_control(&Request::Attach(token)).unwrap();
    let Reply::Ready(ready) = attached.reply else {
        panic!("unexpected attach reply: {:?}", attached.reply);
    };
    let overlay = sdk
        .host
        .directory
        .join(format!("{}.sqlite", token.namespace));
    Exported {
        sdk,
        service,
        token,
        ready: *ready,
        overlay,
        log,
    }
}

impl Exported {
    fn address(&self) -> SocketAddr {
        SocketAddr::from((
            Ipv4Addr::LOCALHOST,
            u16::try_from(self.ready.receipt.mount_id).unwrap(),
        ))
    }
    fn commit(&self) -> Result<Success, Failure> {
        self.service
            .execute_control(&Request::Commit(CommitControl {
                author: None,
                token: self.token,
                force: false,
                message: None,
                expected: None,
            }))
    }
    fn unmount(&self, discard: bool) -> Result<Success, Failure> {
        self.service
            .execute_control(&Request::Unmount(UnmountControl {
                token: self.token,
                discard,
            }))
    }
    fn status(&self) -> WorkspaceStatus {
        let status = self
            .service
            .execute_control(&Request::Status(self.token))
            .unwrap();
        let Reply::Status(state) = status.reply else {
            panic!("unexpected status reply: {:?}", status.reply);
        };
        *state
    }
}

/// One CALL record with AUTH_UNIX credentials, as a kernel client sends it.
fn call_record(program: u32, procedure: u32, arguments: &[u8]) -> Writer {
    let mut credential = Writer::new();
    credential.u32(0).opaque(b"test").u32(UID).u32(GID).u32(0);
    let mut call = Writer::new();
    call.u32(0x215)
        .u32(0)
        .u32(2)
        .u32(program)
        .u32(3)
        .u32(procedure);
    call.u32(1).opaque(credential.as_bytes());
    call.u32(0).u32(0);
    call.fixed(arguments);
    call
}

/// The custody of an export kept unjoined: its client mount is gone and its
/// stop ended at `Join`.
fn kept_join(what: &str, answer: Result<Success, Failure>) {
    match answer {
        Err(Failure::Retained(custody)) => assert!(
            custody.stage == TeardownStage::Join && custody.detached,
            "{what}: expected Retained custody at Join, detached, got: {custody:?}"
        ),
        other => panic!("{what}: expected Retained custody at Join, got: {other:?}"),
    }
}

#[test]
fn nfs_request_panic_fences_export_and_refuses_commit_at_commit_kernel() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let exported = exported("daemon-fault-nfs-panic", 9, layerfs_nfs::DEFAULT_DRAIN_WAIT);
    let mut client = Client::connect(exported.address(), UID, GID);
    let root = client.mnt("/");
    let _guard = arm(FaultPoint::NfsRequestPanic);
    assert_eq!(client.getattr(&root), Err(IO));
    // Fenced: a later call is answered without the kernel.
    assert_eq!(client.getattr(&root), Err(IO));

    let refused = |what: &str| {
        assert_eq!(
            request_retained::commit_kernel(exported.commit()),
            "NFS export panicked a call or retains a request that owes its reply",
            "{what}: Commit must refuse at commit:kernel"
        );
        let state = exported.status();
        assert_eq!(
            state.activity,
            Activity::Idle,
            "{what}: a refused Commit keeps no custody"
        );
        assert!(state.published.is_none(), "{what}: nothing was published");
    };
    refused("a clean Workspace's Commit");
    request_retained::create_local(&exported.service, exported.token, "local.txt");
    refused("a dirty Workspace's Commit");
    refused("the second Commit");

    let unmounted = exported
        .unmount(true)
        .expect("a fenced export still stops and its Workspace closes");
    assert_eq!(unmounted.reply, Reply::Unmounted(exported.token));
    assert!(!exported.overlay.exists());
    drop(client);
    let Exported { sdk, service, .. } = exported;
    drop(service);
    sdk.cleanup();
}

#[test]
fn nfs_unjoined_teardown_retains_immutable_join_custody_and_releases_on_drop() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let exported = exported("daemon-fault-nfs-unjoined", 10, Duration::from_millis(100));
    let route = exported
        .service
        .operation(exported.token)
        .unwrap()
        .workspace()
        .route();
    let ws_client = exported.sdk.owner.client().workspace_client(route).unwrap();
    let baseline_entries = ws_client.resources().unwrap().open.kernel_entries;
    let mut client = Client::connect(exported.address(), UID, GID);
    let root = client.mnt("/");
    let (seed, _) = client.lookup(&root, b"seed.txt").unwrap();
    assert_eq!(client.read(&seed, 0, 4096), Ok((b"seed\n".to_vec(), true)));
    let held = |when: &str| {
        let open = ws_client.resources().unwrap().open;
        assert!(
            open.kernel_entries > baseline_entries && open.file_handles > 0,
            "{when}: the export holds kernel entries {} and file handles {}, baseline {baseline_entries}",
            open.kernel_entries,
            open.file_handles
        );
    };
    held("after the read");
    request_retained::create_local(&exported.service, exported.token, "local.txt");
    let pause = arm_pause(PauseSite::NfsObserve);
    let address = exported.address();
    let paused = std::thread::spawn(move || {
        let mut stream = TcpStream::connect(address).unwrap();
        let mut arguments = Writer::new();
        arguments.opaque(&root);
        write_record(
            &mut stream,
            call_record(NFS, 1, arguments.as_bytes()).as_bytes(),
        )
        .unwrap();
        // The export is stopped while the call waits: it is never answered.
        let _ = Records::new().read(&mut stream);
    });
    pause.entered();

    let refused = exported.unmount(false).unwrap();
    assert!(
        matches!(refused.reply, Reply::Dirty(_)),
        "an uncommitted change refuses the unmount: {:?}",
        refused.reply
    );
    kept_join("the unmount", exported.unmount(true));
    assert!(exported.overlay.exists());
    held("after the unjoined unmount");

    let state = exported.status();
    assert_eq!(state.activity, Activity::Uncertain);
    let kernel = state.kernel.expect("retained NFS export status");
    assert!(
        matches!(
            &kernel,
            MountStatus {
                phase: MountPhase::Retained,
                detached: true,
                ..
            }
        ),
        "a kept export is Retained, its client mount unmounted: {kernel:?}"
    );
    let retained = exported
        .service
        .retained_export(exported.token)
        .unwrap()
        .expect("kept export");
    assert!(
        retained.contains("stage: Join") && retained.contains("detached: true"),
        "{retained}"
    );

    // Nothing later settles this custody: every terminal and Commit call
    // answers with it, and no helper runs.
    let helpers = std::fs::read_to_string(&exported.log).unwrap();
    let force = |relinquish_unknown: bool| {
        exported.service.execute_control(&Request::ForceUnmount {
            token: exported.token,
            relinquish_unknown,
        })
    };
    kept_join("the repeated non-discard unmount", exported.unmount(false));
    kept_join("the repeated unmount", exported.unmount(true));
    kept_join("ForceUnmount", force(false));
    kept_join("ForceUnmount relinquishing the unknown", force(true));
    kept_join("the Commit", exported.commit());
    assert_eq!(
        std::fs::read_to_string(&exported.log).unwrap(),
        helpers,
        "no helper ran for the kept export"
    );
    assert!(exported.overlay.exists());
    held("after the repeated calls");

    // A daemon that ends lets go of the export's thread; it does not wait.
    drop(client);
    let Exported {
        sdk,
        service,
        overlay,
        ..
    } = exported;
    let dropping = Instant::now();
    drop(service);
    assert!(
        dropping.elapsed() < Duration::from_secs(1),
        "the service must not wait for the paused call"
    );
    held("after the service dropped");
    assert!(overlay.exists());
    pause.resume();
    until("the export's last thread gives the kernel back", || {
        let open = ws_client.resources().unwrap().open;
        open.kernel_entries == baseline_entries && open.file_handles == 0
    });
    assert!(overlay.exists());
    request_retained::answered("the paused client", paused);
    sdk.cleanup();
}

#[test]
fn nfs_mutation_panic_wakes_commit_waiting_in_capture_readiness() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let exported = exported(
        "daemon-fault-nfs-capture",
        11,
        layerfs_nfs::DEFAULT_DRAIN_WAIT,
    );
    let route = exported
        .service
        .operation(exported.token)
        .unwrap()
        .workspace()
        .route();
    let ws_client = exported.sdk.owner.client().workspace_client(route).unwrap();
    request_retained::create_local(&exported.service, exported.token, "local.txt");

    // MKDIR applied its change, which owes a reply attempt until the call
    // is answered: the Capture of a Commit waits for it.
    let pause = arm_pause(PauseSite::MountMutateAfterApplied);
    let address = exported.address();
    let making = std::thread::spawn(move || {
        let mut client = Client::connect(address, UID, GID);
        let root = client.mnt("/");
        client.mkdir(&root, b"made", 0o755).map(|_| ())
    });
    pause.entered();
    let service = Arc::clone(&exported.service);
    let token = exported.token;
    let committing = std::thread::spawn(move || {
        service.execute_control(&Request::Commit(CommitControl {
            author: None,
            token,
            force: false,
            message: None,
            expected: None,
        }))
    });
    assert!(
        request_retained::capture_parked(&ws_client, &committing),
        "the Commit must wait in its Capture readiness"
    );
    // A Workspace client holds its overlay's backing, and its file.
    drop(ws_client);

    pause.panic_now();
    let woke = Instant::now();
    let commit = request_retained::answered("the parked Commit", committing);
    let detail = request_retained::commit_kernel(commit);
    assert!(
        woke.elapsed() < Duration::from_secs(5),
        "the panicked request must wake the parked Commit at once"
    );
    assert_eq!(
        detail,
        "workspace mount retained a failed or panicked kernel request"
    );
    assert_eq!(
        request_retained::answered("the panicked mutation's client", making),
        Err(IO)
    );
    let state = exported.status();
    assert_eq!(state.activity, Activity::Idle, "no Commit custody leaks");
    assert!(state.published.is_none());

    let unmounted = exported
        .unmount(true)
        .expect("a fenced export still stops and its Workspace closes");
    assert_eq!(unmounted.reply, Reply::Unmounted(exported.token));
    assert!(!exported.overlay.exists());
    let Exported { sdk, service, .. } = exported;
    drop(service);
    sdk.cleanup();
}

#[test]
fn nfs_release_panic_keeps_lane_custody_and_never_revokes_mount() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let exported = exported(
        "daemon-fault-nfs-release-panic",
        12,
        layerfs_nfs::DEFAULT_DRAIN_WAIT,
    );
    let route = exported
        .service
        .operation(exported.token)
        .unwrap()
        .workspace()
        .route();
    let ws_client = exported.sdk.owner.client().workspace_client(route).unwrap();
    let baseline = ws_client.resources().unwrap().open.kernel_entries;

    let mut client = Client::connect(exported.address(), UID, GID);
    let root = client.mnt("/");
    let (seed, _) = client.lookup(&root, b"seed.txt").unwrap();
    assert_eq!(client.read(&seed, 0, 4096), Ok((b"seed\n".to_vec(), true)));
    drop(client);

    let _guard = arm(FaultPoint::NfsClosePanic);
    let err = exported
        .unmount(true)
        .expect_err("panicked Kernel::release must fail unmount");
    let kept_lane = |what: &str, result: Result<Success, Failure>| match result {
        Err(Failure::Retained(custody)) => {
            assert_eq!(custody.stage, TeardownStage::Lane, "{what}: {custody:?}");
            assert!(custody.detached, "{what}: {custody:?}");
        }
        other => panic!("{what}: expected Retained(Lane), got {other:?}"),
    };
    kept_lane("initial unmount", Err(err));
    kept_lane("repeated non-discard unmount", exported.unmount(false));
    kept_lane("repeated discard unmount", exported.unmount(true));
    kept_lane(
        "ForceUnmount",
        exported.service.execute_control(&Request::ForceUnmount {
            token: exported.token,
            relinquish_unknown: true,
        }),
    );
    kept_lane("Commit", exported.commit());

    let open = ws_client.resources().unwrap().open;
    assert!(
        open.kernel_entries > baseline && open.file_handles > 0,
        "engine mount must keep unreleased handles: {open:?}"
    );
    assert!(exported.overlay.exists());

    let Exported { sdk, service, .. } = exported;
    drop(service);
    sdk.cleanup();
}

#[test]
fn nfs_unmount_completes_while_export_held_diagnostics_runs() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let exported = exported(
        "daemon-fault-nfs-export-held",
        13,
        layerfs_nfs::DEFAULT_DRAIN_WAIT,
    );
    let stop_polling = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let done = Arc::clone(&stop_polling);
    let diag_service = Arc::clone(&exported.service);
    let token = exported.token;
    let poller = std::thread::spawn(move || {
        while !done.load(std::sync::atomic::Ordering::Acquire) {
            let _ = diag_service.export_held(token);
            std::thread::yield_now();
        }
    });
    let outcome = exported.unmount(true);
    stop_polling.store(true, std::sync::atomic::Ordering::Release);
    poller.join().unwrap();
    let success = outcome.expect("concurrent export_held must not trap export in Retained");
    assert_eq!(success.reply, Reply::Unmounted(exported.token));
    assert!(!exported.overlay.exists());
    let Exported { sdk, service, .. } = exported;
    drop(service);
    sdk.cleanup();
}

#[test]
fn nfs_uptodate_commit_racing_unmount_never_returns_missing() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    for round in 0..8u8 {
        let sdk = support::Fixture::new(
            &format!("daemon-fault-nfs-uptodate-race-{round}"),
            |source| {
                std::fs::write(source.join("seed.txt"), b"seed\n").unwrap();
                1
            },
        );
        sdk.fork(LANE);
        let mounts = sdk.host.directory.join("nfs-mounts");
        let ctrl = sdk.host.directory.join("race-ctrl");
        std::fs::create_dir_all(&mounts).unwrap();
        std::fs::create_dir_all(&ctrl).unwrap();
        let in_flush = ctrl.join("in_flush");
        let go_flush = ctrl.join("go_flush");
        let flush_script = format!(
            ": > '{in_flush}'; while [ ! -f '{go_flush}' ]; do :; done",
            in_flush = in_flush.display(),
            go_flush = go_flush.display(),
        );
        let noop = |what: &str| {
            Helper(vec![
                "sh".into(),
                "-c".into(),
                format!("echo {what} >/dev/null"),
            ])
        };
        let mounter = Mounter {
            mount: noop("mount"),
            unmount: noop("unmount"),
            force: noop("force"),
            flush: Some(Helper(vec!["sh".into(), "-c".into(), flush_script])),
        };
        let export = Arc::new(ExportServing::start(ExportServingConfig::new(
            mounts, UID, GID, mounter,
        )));
        let service = Arc::new(Service::with_export(
            sdk.service.store.clone(),
            &sdk.owner,
            export,
        ));
        let Reply::Bound { token, .. } = service
            .execute_control(&Request::Mount {
                workspace: WorkspaceId::from_authority([20 + round; 32]).unwrap(),
                branch: BranchId::named(
                    LayerStackId::from_authority([23; 16]),
                    &HistoryName::new(LANE).unwrap(),
                ),
            })
            .unwrap()
            .reply
        else {
            panic!("unexpected mount reply");
        };
        assert!(matches!(
            service
                .execute_control(&Request::Attach(token))
                .unwrap()
                .reply,
            Reply::Ready(_)
        ));

        let commit_service = Arc::clone(&service);
        let committing = std::thread::spawn(move || {
            commit_service.execute_control(&Request::Commit(CommitControl {
                author: None,
                token,
                force: false,
                message: None,
                expected: None,
            }))
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !in_flush.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            in_flush.exists(),
            "round {round}: Commit did not enter flush"
        );

        let unmount_service = Arc::clone(&service);
        let unmounting = std::thread::spawn(move || loop {
            match unmount_service.execute_control(&Request::Unmount(UnmountControl {
                token,
                discard: true,
            })) {
                Ok(done) => return done,
                Err(Failure::Rejected(ControlCode::Busy, _)) => std::thread::yield_now(),
                Err(other) => panic!("round {round}: unexpected unmount outcome: {other:?}"),
            }
        });
        std::fs::write(&go_flush, b"go").unwrap();

        let commit = committing.join().unwrap();
        let unmounted = unmounting.join().unwrap();
        assert_eq!(unmounted.reply, Reply::Unmounted(token));
        let success = commit.unwrap_or_else(|other| {
            panic!(
                "round {round}: admitted UpToDate Commit raced with Unmount into error: {other:?}"
            )
        });
        assert!(matches!(success.reply, Reply::Committed(_)));
        drop(service);
        sdk.cleanup();
    }
}

#[test]
fn nfs_failed_attach_panic_clears_capture_fence_after_revoke() {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let sdk = support::Fixture::new("daemon-fault-nfs-failed-attach", |source| {
        std::fs::write(source.join("seed.txt"), b"seed\n").unwrap();
        1
    });
    sdk.fork(LANE);
    let mounts = sdk.host.directory.join("nfs-mounts");
    let control = sdk.host.directory.join("attach-ctrl");
    std::fs::create_dir_all(&mounts).unwrap();
    std::fs::create_dir_all(&control).unwrap();
    let fail_marker = control.join("fail_once");
    let port_file = control.join("port");
    let go_file = control.join("go");

    let mount_script = format!(
        "if [ ! -f '{fail}' ]; then : > '{fail}'; echo {{port}} > '{port}.tmp' && mv '{port}.tmp' '{port}'; while [ ! -f '{go}' ]; do sleep 0.01; done; exit 1; fi",
        fail = fail_marker.display(),
        port = port_file.display(),
        go = go_file.display(),
    );
    let helper = |what: &str| {
        Helper(vec![
            "sh".into(),
            "-c".into(),
            format!("echo {what} >/dev/null"),
        ])
    };
    let mounter = Mounter {
        mount: Helper(vec!["sh".into(), "-c".into(), mount_script]),
        unmount: helper("unmount"),
        force: helper("force"),
        flush: Some(helper("flush")),
    };
    let config = ExportServingConfig::new(mounts, UID, GID, mounter);
    let export = Arc::new(ExportServing::start(config));
    let service = Arc::new(Service::with_export(
        sdk.service.store.clone(),
        &sdk.owner,
        export,
    ));
    let bound = service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([15; 32]).unwrap(),
            branch: BranchId::named(
                LayerStackId::from_authority([23; 16]),
                &HistoryName::new(LANE).unwrap(),
            ),
        })
        .unwrap();
    let Reply::Bound { token, .. } = bound.reply else {
        panic!("unexpected mount reply: {:?}", bound.reply);
    };

    let attach_service = Arc::clone(&service);
    let attaching =
        std::thread::spawn(move || attach_service.execute_control(&Request::Attach(token)));

    let deadline = Instant::now() + Duration::from_secs(5);
    while !port_file.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let port: u16 = std::fs::read_to_string(&port_file)
        .expect("mount helper emitted NFS port")
        .trim()
        .parse()
        .unwrap();

    // Panic a kernel call while mount helper is still running before failing.
    let _panic_guard = arm(FaultPoint::NfsRequestPanic);
    let mut rogue = Client::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port)), UID, GID);
    let root = rogue.mnt("/");
    assert_eq!(rogue.getattr(&root).map(|_| 0u32), Err(IO));
    drop(rogue);

    std::fs::write(&go_file, b"go").unwrap();
    let attach_err = request_retained::answered("failing first attach", attaching)
        .expect_err("first attach must fail after helper exit 1");
    assert!(
        matches!(&attach_err, Failure::Kernel(k) if k.phase == "attach:mount"),
        "expected attach:mount failure, got {attach_err:?}"
    );

    // Re-attaching the same Workspace with a clean mount must clear the stale
    // capture fence once the revoked failed mount had no pending reply tickets.
    let second_attach = service
        .execute_control(&Request::Attach(token))
        .expect("healthy second attach must succeed");
    assert!(matches!(second_attach.reply, Reply::Ready(_)));
    request_retained::create_local(&service, token, "recovered.txt");
    let committed = service
        .execute_control(&Request::Commit(CommitControl {
            author: None,
            token,
            force: false,
            message: Some("after recovered attach".into()),
            expected: None,
        }))
        .expect("Commit on new healthy mount must not stay blocked by failed Attach panic");
    assert!(
        matches!(committed.reply, Reply::Committed(_)),
        "expected Committed, got {:?}",
        committed.reply
    );

    let unmounted = service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: false,
        }))
        .unwrap();
    assert_eq!(unmounted.reply, Reply::Unmounted(token));
    drop(service);
    sdk.cleanup();
}

/// Runs a failing first Attach whose NFS mount panics a call while an
/// independent local mutation holds a pending reply ticket, then either
/// settles that ticket before re-Attaching or tests Commit first while it is
/// still pending and then after it settles.
fn nfs_failed_attach_with_independent_local_ticket(label: &str, commit_while_pending: bool) {
    let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("TMPDIR", env!("CARGO_TARGET_TMPDIR"));
    let sdk = support::Fixture::new(label, |source| {
        std::fs::write(source.join("seed.txt"), b"seed\n").unwrap();
        1
    });
    sdk.fork(LANE);
    let mounts = sdk.host.directory.join("nfs-mounts");
    let control = sdk.host.directory.join("attach-ctrl");
    std::fs::create_dir_all(&mounts).unwrap();
    std::fs::create_dir_all(&control).unwrap();
    let fail_marker = control.join("fail_once");
    let port_file = control.join("port");
    let go_file = control.join("go");

    let mount_script = format!(
        "if [ ! -f '{fail}' ]; then : > '{fail}'; echo {{port}} > '{port}.tmp' && mv '{port}.tmp' '{port}'; while [ ! -f '{go}' ]; do sleep 0.01; done; exit 1; fi",
        fail = fail_marker.display(),
        port = port_file.display(),
        go = go_file.display(),
    );
    let helper = |what: &str| {
        Helper(vec![
            "sh".into(),
            "-c".into(),
            format!("echo {what} >/dev/null"),
        ])
    };
    let mounter = Mounter {
        mount: Helper(vec!["sh".into(), "-c".into(), mount_script]),
        unmount: helper("unmount"),
        force: helper("force"),
        flush: Some(helper("flush")),
    };
    let config = ExportServingConfig::new(mounts, UID, GID, mounter);
    let export = Arc::new(ExportServing::start(config));
    let service = Arc::new(Service::with_export(
        sdk.service.store.clone(),
        &sdk.owner,
        export,
    ));
    let bound = service
        .execute_control(&Request::Mount {
            workspace: WorkspaceId::from_authority([16; 32]).unwrap(),
            branch: BranchId::named(
                LayerStackId::from_authority([23; 16]),
                &HistoryName::new(LANE).unwrap(),
            ),
        })
        .unwrap();
    let Reply::Bound { token, .. } = bound.reply else {
        panic!("unexpected mount reply: {:?}", bound.reply);
    };

    let attach_service = Arc::clone(&service);
    let attaching =
        std::thread::spawn(move || attach_service.execute_control(&Request::Attach(token)));

    let deadline = Instant::now() + Duration::from_secs(5);
    while !port_file.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let port: u16 = std::fs::read_to_string(&port_file)
        .expect("mount helper emitted NFS port")
        .trim()
        .parse()
        .unwrap();

    // Panic a kernel call while the mount helper is still running.
    let _panic_guard = arm(FaultPoint::NfsRequestPanic);
    let mut rogue = Client::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port)), UID, GID);
    let root = rogue.mnt("/");
    assert_eq!(rogue.getattr(&root).map(|_| 0u32), Err(IO));
    drop(rogue);

    // An independent local mutation holds a pending reply ticket across the
    // failed Attach's revoke.
    let operation = service.operation(token).unwrap();
    let route = operation.workspace().route();
    let source = operation
        .overlay()
        .acquire_base_source(route, 9300)
        .unwrap();
    let view = operation.workspace().view_for_source(source).unwrap();
    let Outcome::Applied { publication, .. } = operation
        .workspace()
        .mutate(
            operation.overlay(),
            operation.ports(),
            &view,
            Operation::Create {
                parent: view.root_serial(),
                name: PathName::new("local.txt").unwrap(),
                mode: 0o644,
            },
            Time {
                seconds: 123,
                nanoseconds: 0,
            },
        )
        .unwrap()
    else {
        panic!("local mutation must apply");
    };
    assert_eq!(
        operation
            .overlay()
            .resources()
            .unwrap()
            .counts
            .reply_tickets,
        1
    );

    std::fs::write(&go_file, b"go").unwrap();
    let attach_err = request_retained::answered("failing first attach", attaching)
        .expect_err("first attach must fail after helper exit 1");
    assert!(
        matches!(&attach_err, Failure::Kernel(k) if k.phase == "attach:mount"),
        "expected attach:mount failure, got {attach_err:?}"
    );

    let mut held = Some((operation, view, publication));

    if !commit_while_pending {
        // Settle the local ticket before re-Attaching: the revoked mount's
        // retained mark must clear as soon as no reply ticket is pending.
        let (operation, view, publication) = held.take().unwrap();
        operation.overlay().reply_attempted(publication).unwrap();
        assert_eq!(
            operation
                .overlay()
                .resources()
                .unwrap()
                .counts
                .reply_tickets,
            0
        );
        drop(view);
        operation
            .overlay()
            .release_base_source(route, source)
            .unwrap();
        drop(operation);
    }

    let second_attach = service
        .execute_control(&Request::Attach(token))
        .expect("healthy second attach must succeed");
    assert!(matches!(second_attach.reply, Reply::Ready(_)));

    if commit_while_pending {
        // While the ticket is still pending, Commit refuses instead of waiting
        // forever (the owner cannot distinguish it from an orphaned ticket of
        // the revoked mount).
        let commit_service = Arc::clone(&service);
        let committing = std::thread::spawn(move || {
            commit_service.execute_control(&Request::Commit(CommitControl {
                author: None,
                token,
                force: false,
                message: Some("while ticket pending".into()),
                expected: None,
            }))
        });
        let detail = request_retained::commit_kernel(request_retained::answered(
            "Commit while ticket still pending",
            committing,
        ));
        assert!(
            detail.contains("workspace mount retained a failed or panicked kernel request"),
            "unexpected detail: {detail}"
        );

        // Once the ticket settles, the stale mark clears and Commit succeeds.
        let (operation, view, publication) = held.take().unwrap();
        operation.overlay().reply_attempted(publication).unwrap();
        assert_eq!(
            operation
                .overlay()
                .resources()
                .unwrap()
                .counts
                .reply_tickets,
            0
        );
        drop(view);
        operation
            .overlay()
            .release_base_source(route, source)
            .unwrap();
        drop(operation);
    }

    request_retained::create_local(&service, token, "recovered.txt");
    let committed = service
        .execute_control(&Request::Commit(CommitControl {
            author: None,
            token,
            force: false,
            message: Some("after unrelated local ticket settled".into()),
            expected: None,
        }))
        .expect("Commit on new healthy mount must succeed once the unrelated ticket settled");
    assert!(
        matches!(committed.reply, Reply::Committed(_)),
        "expected Committed, got {:?}",
        committed.reply
    );

    let unmounted = service
        .execute_control(&Request::Unmount(UnmountControl {
            token,
            discard: false,
        }))
        .unwrap();
    assert_eq!(unmounted.reply, Reply::Unmounted(token));
    drop(service);
    sdk.cleanup();
}

#[test]
fn nfs_failed_attach_panic_clears_after_unrelated_local_ticket_settles() {
    nfs_failed_attach_with_independent_local_ticket(
        "daemon-fault-nfs-failed-attach-settled",
        false,
    );
}

#[test]
fn nfs_failed_attach_panic_refuses_while_ticket_stays_pending_then_clears() {
    nfs_failed_attach_with_independent_local_ticket("daemon-fault-nfs-failed-attach-pending", true);
}
