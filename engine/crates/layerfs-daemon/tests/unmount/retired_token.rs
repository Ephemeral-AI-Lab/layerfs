//! Retired-token status and exhausted-ticket guarantees, without a kernel mount.
use crate::installed;
use layerfs_content::filesystem::PathName;
use layerfs_daemon::bootstrap::open_store;
use layerfs_daemon::workspace::{
    ExportServing, ExportServingConfig, Failure, Helper, Mounter, Service,
};
use layerfs_daemon::{Owner, OwnerConfig};
use layerfs_history::{BranchId, WorkspaceId};
use layerfs_overlay::ProfileConfig;
use layerfs_protocol::daemon::{CommitControl, ControlCode, Reply, Request, WorkspaceToken};
use layerfs_storage::ReservationBlocks;
use layerfs_store_service::telemetry::{mark_phases, PhaseMark, Recording};
use layerfs_vfs::{Operation, Outcome, Position, Time};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(20);
const CACHE: usize = 2 * 1024 * 1024;
static NEXT: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
struct PhaseGate {
    state: Arc<(Mutex<GateState>, Condvar)>,
}
#[derive(Default)]
struct GateState {
    entered: bool,
    released: bool,
}
impl PhaseGate {
    fn new() -> Self {
        Self {
            state: Arc::new((Mutex::new(GateState::default()), Condvar::new())),
        }
    }
    fn block(&self) {
        let (lock, cv) = &*self.state;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.released {
            return;
        }
        state.entered = true;
        cv.notify_all();
        let deadline = Instant::now() + WAIT;
        while !state.released {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            state = cv
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
    fn mark(self, phases: &'static [&'static str]) -> PhaseMark {
        Box::new(move |name, end| {
            if !end && phases.contains(&name) {
                self.block();
            }
        })
    }
    fn wait_entered(&self, limit: Duration) -> bool {
        let (lock, cv) = &*self.state;
        let deadline = Instant::now() + limit;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !state.entered {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = cv
                .wait_timeout(state, left)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        true
    }
    fn release(&self) {
        let (lock, cv) = &*self.state;
        lock.lock().unwrap_or_else(|e| e.into_inner()).released = true;
        cv.notify_all();
    }
}

fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "bounded wait expired: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn mount(service: &Service, id: u8, branch: BranchId) -> Result<WorkspaceToken, Failure> {
    let done = service.execute_control(&Request::Mount {
        workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
        target: layerfs_protocol::daemon::BindTarget::Id(branch),
        place: layerfs_protocol::daemon::MountPlace::default(),
    })?;
    match done.reply {
        Reply::Bound { token, .. } => Ok(token),
        other => panic!("unexpected mount reply: {other:?}"),
    }
}

fn commit_request(token: WorkspaceToken, force: bool) -> Request {
    Request::Commit(
        CommitControl {
            caller: None,
            token,
            force,
            message: None,
            expected: None,
        },
        None,
    )
}

fn write_file(service: &Service, token: WorkspaceToken, name: &str, bytes: &[u8]) {
    let operation = service.operation(token).unwrap();
    let route = operation.workspace().route();
    let request = NEXT.fetch_add(1, Ordering::Relaxed);
    let source = operation
        .overlay()
        .acquire_base_source(route, request)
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
        let Outcome::Applied { publication, .. } = outcome else {
            panic!("mutation refused: {outcome:?}");
        };
        operation.overlay().reply_attempted(publication).unwrap();
    };
    let name = name.trim_start_matches('/');
    apply(Operation::Create {
        parent: view.root_serial(),
        name: PathName::new(name).unwrap(),
        mode: 0o644,
    });
    let serial = view
        .lookup(
            operation.overlay(),
            view.root_serial(),
            &PathName::new(name).unwrap(),
        )
        .unwrap()
        .serial;
    for (n, piece) in bytes.chunks(32 * 1024).enumerate() {
        apply(Operation::Write {
            serial,
            position: Position::At((n * 32 * 1024) as u64),
            data: piece.to_vec().into(),
        });
    }
    drop(view);
    operation
        .overlay()
        .release_base_source(route, source)
        .unwrap();
}

fn helper_count(log: &Path, what: &str) -> usize {
    fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == what)
        .count()
}

#[test]
fn g1_status_cleanup_pending_then_missing_keeps_replacement() {
    let fixture = installed::Fixture::new(1, "retired-token-g1");
    let store = open_store(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        4,
        CACHE,
        ReservationBlocks::default(),
    )
    .unwrap();
    let owner = Owner::start(
        &fixture.directory.join("overlay.sqlite"),
        ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let service = Service::new(store.clone(), &owner);
    let branch = fixture.branch;
    let old = mount(&service, 0xa1, branch).unwrap();
    let held = service.operation(old).unwrap();
    let old_overlay = fixture.directory.join(format!("{}.sqlite", old.namespace));
    assert!(old_overlay.exists());
    let unmounted = service.unmount(old).unwrap();
    assert_eq!(
        unmounted.reply,
        Reply::Unmounted(old, layerfs_protocol::daemon::CommitKnowledge::Absent)
    );
    assert!(old_overlay.exists(), "held operation keeps cleanup pending");
    match service.execute_control(&Request::Status(old)) {
        Err(Failure::Rejected(ControlCode::Busy, detail)) => {
            assert_eq!(detail, "Workspace cleanup pending")
        }
        other => panic!("expected Busy cleanup pending, got {other:?}"),
    }
    let replacement = mount(&service, 0xa2, branch).unwrap();
    assert_ne!(replacement.workspace, old.workspace);
    assert_ne!(replacement.namespace, old.namespace);
    write_file(&service, replacement, "/replacement", b"replacement\n");
    let committed = service
        .execute_control(&commit_request(replacement, false))
        .unwrap();
    assert!(
        matches!(
            committed.reply,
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
        "replacement commit: {:?}",
        committed.reply
    );
    match service.execute_control(&Request::Status(old)) {
        Err(Failure::Rejected(ControlCode::Busy, detail)) => {
            assert_eq!(detail, "Workspace cleanup pending")
        }
        other => panic!("expected Busy cleanup pending after replacement, got {other:?}"),
    }
    drop(held);
    wait_until("old cleanup gone", || {
        matches!(
            service.execute_control(&Request::Status(old)),
            Err(Failure::Rejected(ControlCode::Missing, _))
        )
    });
    match service.execute_control(&Request::Status(old)) {
        Err(Failure::Rejected(ControlCode::Missing, detail)) => {
            assert_eq!(detail, "Workspace absent")
        }
        other => panic!("expected Missing Workspace absent, got {other:?}"),
    }
    assert!(!old_overlay.exists());
    match service.execute_control(&Request::Status(replacement)) {
        Ok(done) => match done.reply {
            Reply::Status(state) => assert_eq!(state.token, replacement),
            other => panic!("unexpected replacement status: {other:?}"),
        },
        Err(error) => panic!("replacement status after old cleanup: {error:?}"),
    }
    let operation = service.operation(replacement).unwrap();
    drop(operation);
    let closed = service.unmount(replacement).unwrap();
    assert_eq!(
        closed.reply,
        Reply::Unmounted(
            replacement,
            layerfs_protocol::daemon::CommitKnowledge::Absent
        )
    );
    wait_until("replacement cleanup", || service.workspaces() == Some(0));
    drop(service);
    owner.stop().unwrap();
    drop(store);
    fixture.cleanup();
}

#[test]
fn g3_lost_force_reply_spends_ticket_without_second_detach() {
    let fixture = installed::Fixture::new(1, "retired-token-g3");
    let store = open_store(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
        4,
        CACHE,
        ReservationBlocks::default(),
    )
    .unwrap();
    let owner = Owner::start(
        &fixture.directory.join("overlay.sqlite"),
        ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let mounts = fixture.directory.join("nfs-mounts");
    fs::create_dir_all(&mounts).unwrap();
    let log = fixture.directory.join("nfs-helpers.log");
    let helper = |what: &str| {
        Helper(vec![
            "sh".into(),
            "-c".into(),
            format!("printf '{what}\\n' >> '{}'", log.display()),
        ])
    };
    let export = Arc::new(ExportServing::start(ExportServingConfig::new(
        mounts,
        501,
        20,
        Mounter {
            mount: helper("mount"),
            force: helper("force"),
            flush: None,
        },
    )));
    let service = Service::with_export(store.clone(), &owner, export.clone());
    let token = mount(&service, 0xb1, fixture.branch).unwrap();
    let attached = service.execute_control(&Request::attach(token)).unwrap();
    assert!(
        matches!(attached.reply, Reply::Ready(_)),
        "attach: {:?}",
        attached.reply
    );
    write_file(&service, token, "/g3", b"g3\n");

    let gate = PhaseGate::new();
    let worker_service = service.clone();
    let worker_gate = gate.clone();
    let worker = thread::spawn(move || {
        let _recording = Recording::start();
        mark_phases(Some(worker_gate.mark(&["install"])));
        let result = worker_service.execute_control(&commit_request(token, true));
        mark_phases(None);
        result
    });
    assert!(gate.wait_entered(WAIT), "install pause");

    let reply = service
        .execute_control(&Request::RevokeForUnmount(token))
        .unwrap()
        .reply;
    let Reply::Revoked(revoked, ticket) = reply else {
        panic!("expected revocation, got {reply:?}");
    };
    assert_eq!(revoked, token);
    // A new revocation may replace an unused ticket. The older connection
    // must never reach the helper, even before the new ticket is consumed.
    let replaced = ticket;
    let Reply::Revoked(current, ticket) = service
        .execute_control(&Request::RevokeForUnmount(token))
        .unwrap()
        .reply
    else {
        panic!("expected a replacement ticket");
    };
    assert_eq!(current, token);
    assert_ne!(ticket, replaced);
    let stale = service
        .execute_control(&Request::DetachRevoked(token, replaced))
        .unwrap_err();
    assert!(matches!(
        stale,
        Failure::Rejected(ControlCode::Invalid, "stale detach ticket")
    ));
    assert_eq!(helper_count(&log, "force"), 0);
    let first = service
        .execute_control(&Request::DetachRevoked(token, ticket))
        .unwrap();
    match &first.reply {
        Reply::ForceUnmounted(forced) => {
            assert_eq!(forced.token, token);
        }
        other => panic!("expected ForceUnmounted, got {other:?}"),
    }
    drop(first);
    assert_eq!(helper_count(&log, "force"), 1);
    let stale = service
        .execute_control(&Request::DetachRevoked(token, ticket))
        .unwrap_err();
    assert!(
        matches!(&stale, Failure::Rejected(ControlCode::Invalid, detail) if *detail == "stale detach ticket"),
        "reused ticket: {stale:?}"
    );
    let busy = service
        .execute_control(&Request::RevokeForUnmount(token))
        .unwrap_err();
    assert!(
        matches!(&busy, Failure::Kernel(error) if error.code == ControlCode::Busy && error.detail.as_str() == "detach already admitted"),
        "revoke after detach: {busy:?}"
    );
    assert_eq!(helper_count(&log, "force"), 1);
    assert_eq!(helper_count(&log, "mount"), 1);

    gate.release();
    let _ = worker.join().unwrap();
    wait_until("retired token cleanup", || service.workspaces() == Some(0));
    let overlay = fixture
        .directory
        .join(format!("{}.sqlite", token.namespace));
    wait_until("overlay deleted", || !overlay.exists());
    assert_eq!(helper_count(&log, "force"), 1);
    drop(service);
    drop(export);
    owner.stop().unwrap();
    drop(store);
    fixture.cleanup();
}
