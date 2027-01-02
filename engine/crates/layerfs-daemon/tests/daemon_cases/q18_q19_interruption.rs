//! Q18/Q19 empirical proof at the daemon Workspace layer: interrupted
//! publication around authorization, terminal unmount, replacement mount on
//! the same Branch, concurrent replacement Commit and Store compaction,
//! lost reply / dropped client socket, and daemon restart with stale holder
//! eviction.
//!
//! Everything runs through the public daemon `Service` control calls and the
//! public persistence ports. SQLite and PostgreSQL (when
//! `LAYERFS_TEST_POSTGRES_URL` is set) are both exercised. No product code is
//! changed; pauses use the existing telemetry phase markers and the real
//! history-provider gate only.
#[allow(dead_code)]
#[path = "../../../layerfs-store-service/tests/support/verify/adversary.rs"]
mod adversary;

use adversary::{history, TestStore, CURSOR};
use layerfs_content::filesystem::PathName;
use layerfs_daemon::store::{ReaderFactory, Store, StoreReader};
use layerfs_daemon::workspace::{Failure, Service, Success};
use layerfs_history::*;
use layerfs_overlay::ProfileConfig;
use layerfs_persistence::{
    CompactPath, CompactRequest, Handles, PostgresHandles, SqliteHandles, StoreSelection,
};
use layerfs_protocol::daemon::{CommitControl, ControlCode, Reply, Request, WorkspaceToken};
use layerfs_protocol::sdk::SdkValue;
use layerfs_storage::{ReservationBlocks, Storage};
use layerfs_store_service::store::open::open_store_observed;
use layerfs_store_service::telemetry::{mark_phases, PhaseMark, Recording};
use layerfs_store_service::{Owner, OwnerConfig};
use layerfs_vfs::{Operation, Outcome, Position, Time};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(20);
const CACHE: usize = 4 * 1024 * 1024;
const NAMESPACES: usize = 8;
static NEXT: AtomicU64 = AtomicU64::new(1);

fn seed() -> &'static [(&'static str, &'static [u8])] {
    &[("/seed", b"seed\n"), ("/dir/inner", b"inner\n")]
}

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

/// One daemon `Service` over a TestStore's Store, with its own overlay owner.
struct Daemon {
    service: Option<Service>,
    owner: Option<Owner>,
    owner_dir: PathBuf,
}
impl Daemon {
    fn new(test: &TestStore, label: &str) -> Self {
        let opened = open_store_observed(
            test.selection.clone(),
            &test.binding,
            CURSOR,
            NAMESPACES,
            CACHE,
            ReservationBlocks::default(),
        )
        .unwrap_or_else(|e| panic!("open service: {e:?}"));
        let store = opened.store.clone();
        drop(opened);
        Self::with_store(test, store, label)
    }
    fn with_store(test: &TestStore, store: Arc<Store>, label: &str) -> Self {
        let owner_dir = test.dir.join(format!(
            "owner-{label}-{}",
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&owner_dir).unwrap();
        let owner = Owner::start(
            &owner_dir.join("overlay.sqlite"),
            ProfileConfig::default(),
            OwnerConfig::default(),
        )
        .unwrap();
        let service = Service::new(store, &owner);
        Self {
            service: Some(service),
            owner: Some(owner),
            owner_dir,
        }
    }
    fn gated(test: &TestStore, label: &str) -> (Self, PhaseGate) {
        let (store, hold) = open_gated_store(test, false);
        (Self::with_store(test, store, label), hold)
    }
    fn lost_ack(test: &TestStore, label: &str) -> Self {
        let (store, _hold) = open_gated_store(test, true);
        Self::with_store(test, store, label)
    }
    fn service(&self) -> &Service {
        self.service.as_ref().unwrap()
    }
    fn overlay(&self, token: WorkspaceToken) -> PathBuf {
        self.owner_dir.join(format!("{}.sqlite", token.namespace))
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.service.take();
        if let Some(owner) = self.owner.take() {
            let _ = owner.stop();
        }
    }
}

trait RealHistory {
    fn real(&self) -> &dyn HistoryCatalog;
}
impl RealHistory for SqliteHandles {
    fn real(&self) -> &dyn HistoryCatalog {
        &self.history
    }
}
impl RealHistory for PostgresHandles {
    fn real(&self) -> &dyn HistoryCatalog {
        &self.history
    }
}

/// The real catalog with one publication held before its write, plus every
/// catalog method the Store uses (admission, publication lane, bindings and
/// digests). Only the first `commit_branch` is held; later ones pass through.
struct GatedCatalog<H: RealHistory + Send + Sync + 'static> {
    inner: Arc<H>,
    gate: PhaseGate,
    armed: Arc<std::sync::atomic::AtomicBool>,
    lost_ack: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// The label a Commit through this handle reads ([`HistoryCatalog::held`]).
    holder: Option<layerfs_history::WriterLabel>,
}
macro_rules! forward_real {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $out:ty;)*) => {$(
        fn $name(&self, $($arg: $ty),*) -> $out { self.inner.real().$name($($arg),*) }
    )*};
}
impl<H: RealHistory + Send + Sync + 'static> HistoryCatalog for GatedCatalog<H> {
    forward_real! {
        catalog_id() -> CatalogId;
        incarnation() -> u64;
        layer_stack(id: LayerStackId) -> HistoryResult<Option<LayerStackRecord>>;
        layer_stacks(page: &Page) -> HistoryResult<PageResult<LayerStackRecord>>;
        branch(id: BranchId) -> HistoryResult<Option<BranchRecord>>;
        branch_named(stack: LayerStackId, name: &HistoryName) -> HistoryResult<Option<BranchRecord>>;
        branch_snapshot(id: BranchId) -> HistoryResult<Option<BranchSnapshot>>;
        branches(stack: LayerStackId, page: &Page) -> HistoryResult<PageResult<BranchRecord>>;
        commit(id: CommitId) -> HistoryResult<Option<CommitRecord>>;
        layer(id: LayerId) -> HistoryResult<Option<LayerRecord>>;
        commit_history(request: &CommitHistoryRequest) -> HistoryResult<PageResult<CommitRecord>>;
        initialize_layerstack(request: &StackInitialization) -> HistoryResult<LayerStackRecord>;
        fork(request: &ForkRequest) -> HistoryResult<BranchSnapshot>;
        merge_base(left: NodeId, right: NodeId) -> HistoryResult<Option<NodeId>>;
        is_ancestor(ancestor: NodeId, descendant: NodeId) -> HistoryResult<bool>;
        add_layer(request: &AddLayerRequest) -> HistoryResult<AddLayerOutcome>;
        merge_branch(request: &BranchMergeRequest) -> HistoryResult<BranchSnapshot>;
        reserve_inodes(request: &ReserveRequest) -> HistoryResult<Reservation>;
        publish_lane() -> HistoryResult<PublishLane>;
        publish_lane_unmoved(branch: BranchId, head: Option<CommitId>, base: LayerId) -> HistoryResult<(PublishLane, bool)>;
        pass_publication_lane() -> HistoryResult<()>;
        branch_snapshot_with_stack_name(id: BranchId) -> HistoryResult<Option<(BranchSnapshot, HistoryName)>>;
        gc_register(intent: &GcIntent) -> HistoryResult<()>;
        gc_register_writer(intent: GcIntent, markers: Option<(LayerStackId, NodeId)>) -> HistoryResult<(layerfs_history::WriterLabel, MountMarkers)>;
        gc_release(op_id: &[u8; 16]) -> HistoryResult<()>;
        gc_release_lost(op_id: &[u8; 16]) -> HistoryResult<()>;
        gc_liveness(intents: &[GcIntent]) -> HistoryResult<Vec<Liveness>>;
        gc_remove_branch(branch: BranchId, removed_ms: i64, intent: &GcIntent) -> HistoryResult<()>;
        gc_delete_stack(stack: LayerStackId, deleted_ms: i64, intent: &GcIntent) -> HistoryResult<GcDeletion>;
        gc_remove_path(request: &PathRemovalRequest, checked: &[NodeId], intent: &GcIntent) -> HistoryResult<PathRemovalOutcome>;
        gc_intents(scope_kind: GcScopeKind, scope_id: &[u8]) -> HistoryResult<Vec<GcIntent>>;
        gc_done_intents(page: u32, limit: u32) -> HistoryResult<GcAuditPage>;
        gc_done_intents_branch(project: &str, branch: &str, after: Option<GcAuditAfter>, limit: u32) -> HistoryResult<GcBranchAuditPage>;
        gc_reconcile_machine(machine: &str, incarnation: &str) -> HistoryResult<GcReconcile>;
        record_bindings(rows: &[BindingHint]) -> HistoryResult<()>;
        record_overflow_bindings(rows: &[BindingHint]) -> HistoryResult<()>;
        record_file_digests(rows: &[FileDigest]) -> HistoryResult<()>;
        node_path_removals(stack: LayerStackId, node: NodeId) -> HistoryResult<Option<(u64, Vec<PathRemovalRecord>)>>;
        node_history_serial(node: NodeId) -> HistoryResult<Option<u64>>;
        path_removals(stack: LayerStackId) -> HistoryResult<Vec<PathRemovalRecord>>;
    }
    fn held(&self, holder: layerfs_history::WriterLabel) -> HistoryResult<Box<dyn HistoryCatalog>> {
        Ok(Box::new(Self {
            inner: self.inner.clone(),
            gate: self.gate.clone(),
            armed: self.armed.clone(),
            lost_ack: self.lost_ack.clone(),
            holder: Some(holder),
        }))
    }
    fn commit_branch(&self, request: &CommitRequest) -> HistoryResult<CommitOutcome> {
        if self.armed.swap(false, std::sync::atomic::Ordering::AcqRel) {
            self.gate.block();
        }
        let real = self.inner.real();
        let held = self.holder.map(|op| real.held(op)).transpose()?;
        let outcome = held.as_deref().unwrap_or(real).commit_branch(request)?;
        if let Some(lost) = &self.lost_ack {
            if lost.swap(false, std::sync::atomic::Ordering::AcqRel) {
                return Err(HistoryError::UnknownOutcome);
            }
        }
        Ok(outcome)
    }
}

fn open_gated_store(test: &TestStore, lost_ack: bool) -> (Arc<Store>, PhaseGate) {
    match &test.selection {
        StoreSelection::Sqlite(config) => {
            let handles = Arc::new(
                SqliteHandles::open_writable(config.clone(), &test.binding, CURSOR).unwrap(),
            );
            let committer = handles.history.committer();
            let hold = PhaseGate::new();
            let catalog = GatedCatalog {
                inner: handles.clone(),
                gate: hold.clone(),
                armed: Arc::new(std::sync::atomic::AtomicBool::new(!lost_ack)),
                lost_ack: lost_ack.then(|| Arc::new(std::sync::atomic::AtomicBool::new(true))),
                holder: None,
            };
            let writer = handles.storage.clone();
            let config_read = config.clone();
            let binding = test.binding.clone();
            let factory: ReaderFactory = Arc::new(move |_| {
                let read = SqliteHandles::open_read_only(config_read.clone(), &binding, CURSOR)?;
                Ok(StoreReader::new(
                    Storage::new(read.storage)?,
                    Arc::new(read.history),
                ))
            });
            let control = factory(0).map_err(|e| panic!("control: {e:?}")).unwrap();
            let store = Arc::new(
                Store::new(
                    writer,
                    Arc::new(catalog),
                    control,
                    factory,
                    CACHE,
                    ReservationBlocks::default(),
                    NAMESPACES,
                )
                .unwrap()
                .with_committer(committer),
            );
            (store, hold)
        }
        StoreSelection::Postgres(selection) => {
            let handles =
                Arc::new(PostgresHandles::open_writable(selection, &test.binding, CURSOR).unwrap());
            handles.storage.enable_reopen();
            let committer = handles.history.committer();
            let hold = PhaseGate::new();
            let catalog = GatedCatalog {
                inner: handles.clone(),
                gate: hold.clone(),
                armed: Arc::new(std::sync::atomic::AtomicBool::new(!lost_ack)),
                lost_ack: lost_ack.then(|| Arc::new(std::sync::atomic::AtomicBool::new(true))),
                holder: None,
            };
            let writer = handles.storage.clone();
            let selection_read = selection.clone();
            let binding = test.binding.clone();
            let factory: ReaderFactory = Arc::new(move |_| {
                let read = PostgresHandles::open_read_only(&selection_read, &binding, CURSOR)?;
                read.storage.enable_reopen();
                Ok(StoreReader::new(
                    Storage::new(read.storage)?,
                    Arc::new(read.history),
                ))
            });
            let store = Arc::new(
                Store::with_shared_readers(
                    writer,
                    Arc::new(catalog),
                    factory,
                    CACHE,
                    ReservationBlocks::default(),
                    NAMESPACES,
                )
                .unwrap()
                .with_committer(committer)
                .with_mount_on_writer(),
            );
            (store, hold)
        }
    }
}

fn mount(service: &Service, id: u8, branch: BranchId) -> Result<WorkspaceToken, Failure> {
    let done = service.execute_control(&Request::Mount {
        workspace: WorkspaceId::from_authority([id; 32]).unwrap(),
        target: layerfs_protocol::daemon::BindTarget::Id(branch),
        place: layerfs_protocol::daemon::MountPlace::default(),
        options: layerfs_protocol::daemon::MountOptions::default(),
    })?;
    match done.reply {
        Reply::Mounted { token, .. } => Ok(token),
        other => panic!("unexpected mount reply: {other:?}"),
    }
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

fn spawn_commit(
    service: Service,
    token: WorkspaceToken,
    force: bool,
    gate: Option<(PhaseGate, &'static [&'static str])>,
) -> JoinHandle<Result<Success, Failure>> {
    thread::spawn(move || {
        let recording = gate.is_some().then(Recording::start);
        if let Some((gate, phases)) = gate {
            mark_phases(Some(gate.mark(phases)));
        }
        let result = service.execute_control(&commit_request(token, force));
        if recording.is_some() {
            mark_phases(None);
        }
        result
    })
}

fn compact(test: &TestStore, op: u8) -> Result<CompactPath, HistoryError> {
    let request = CompactRequest {
        op_id: [op; 16],
        ..CompactRequest::default()
    };
    match Handles::open_writable(&test.selection, &test.binding, CURSOR).unwrap() {
        Handles::Sqlite(h) => h.compact(&request).map(|r| r.path),
        Handles::Postgres(h) => {
            let result = h.compact(&request);
            h.close();
            result.map(|r| r.path)
        }
    }
}

fn live_holders(test: &TestStore, branch: BranchId) -> Vec<GcIntent> {
    let handles = Handles::open_read_only(&test.selection, &test.binding, CURSOR).unwrap();
    let rows = history(&handles)
        .gc_intents(GcScopeKind::Branch, branch.as_slice())
        .unwrap();
    handles.close();
    rows
}

fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "bounded wait expired: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn assert_attempts_unique(test: &TestStore, branch: BranchId) {
    let chain = test.chain(branch);
    let handles = Handles::open_read_only(&test.selection, &test.binding, CURSOR).unwrap();
    let hist = history(&handles);
    let mut seen = HashSet::new();
    for record in &chain {
        if let Some(attempt) = record.meta.attempt {
            assert!(
                seen.insert(attempt.as_slice().to_vec()),
                "duplicate attempt on {branch:?}: {record:?}"
            );
            let found = hist.commit_by_attempt(attempt).unwrap().unwrap();
            assert_eq!(found.id, record.id, "attempt lookup mismatch");
        }
    }
    handles.close();
}

fn dead_tokens() -> (String, String) {
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let pid = child.id();
    let _ = child.wait();
    let mut runtime = format!("pid:{pid}@0");
    if let Some(namespace) = layerfs_os::process::pid_namespace() {
        runtime.push_str(&format!("@ns:{namespace}"));
    }
    let boot = layerfs_os::process::boot().unwrap();
    (runtime, format!("boot:{boot:032x}:q18-dead"))
}

fn seed_trash(test: &TestStore, name: &str) {
    let svc = adversary::Service::open(test, test.selection.clone());
    let branch = test.fork(name);
    let workspace = svc.bind(branch);
    adversary::write(&workspace, "/dead", &vec![b'q'; 512 * 1024]);
    assert!(matches!(
        adversary::verdict(&adversary::commit(&workspace)),
        adversary::Verdict::Committed(_)
    ));
    svc.unmount(workspace);
    svc.call("branch.remove", vec![("branch", SdkValue::text(name))])
        .expect("trash branch removed");
    svc.stop();
}

enum OldPause {
    Phase(PhaseGate),
    History(PhaseGate),
    FusedLane { lane: PublishLane, handles: Handles },
}
impl OldPause {
    fn release(self) {
        match self {
            Self::Phase(gate) => gate.release(),
            Self::History(hold) => hold.release(),
            Self::FusedLane { lane, handles } => {
                drop(lane);
                drop(handles);
            }
        }
    }
}

fn published_id(result: &Result<Success, Failure>) -> Option<layerfs_history::CommitId> {
    match result {
        Ok(success) => match &success.reply {
            // A plain or merged publication; a folded one is not counted.
            Reply::Committed {
                outcome: CommitOutcome::Committed { record, .. },
                folded: false,
                ..
            } => Some(record.id),
            _ => None,
        },
        Err(Failure::Commit(failed)) => match &failed.published {
            Some(CommitOutcome::Committed { record, .. }) => Some(record.id),
            _ => None,
        },
        Err(_) => None,
    }
}

fn result_text(result: &Result<Success, Failure>) -> String {
    match result {
        Ok(success) => format!("ok:{:?}", success.reply),
        Err(Failure::Commit(failed)) => format!(
            "commit(published={}, error={:?})",
            failed.published.is_some(),
            failed.error
        ),
        Err(other) => format!("refused:{other:?}"),
    }
}

fn spawn_compact(
    test: &TestStore,
    op: u8,
) -> (
    JoinHandle<()>,
    mpsc::Receiver<Result<CompactPath, HistoryError>>,
) {
    let (tx, rx) = mpsc::channel();
    let selection = test.selection.clone();
    let binding = test.binding.clone();
    let handle = thread::spawn(move || {
        let request = CompactRequest {
            op_id: [op; 16],
            ..CompactRequest::default()
        };
        let result = match Handles::open_writable(&selection, &binding, CURSOR).unwrap() {
            Handles::Sqlite(h) => h.compact(&request).map(|r| r.path),
            Handles::Postgres(h) => {
                let result = h.compact(&request);
                h.close();
                result.map(|r| r.path)
            }
        };
        let _ = tx.send(result);
    });
    (handle, rx)
}

fn assert_clean_tree(test: &TestStore, branch: BranchId, expected: &[(&str, &[u8])], label: &str) {
    let tree = test.tree(branch);
    for (path, bytes) in expected {
        match tree.get(*path) {
            Some(adversary::Node::File(found)) => {
                assert_eq!(found, bytes, "{label}: bytes at {path}");
            }
            other => panic!("{label}: expected file at {path}, got {other:?}"),
        }
    }
    assert!(
        test.integrity_failures().is_empty(),
        "{label}: Store audit failed"
    );
}

/// Q18 matrix: SQLite / PostgreSQL x separate / fused dispatch x pause
/// before / after publication authorization. While the old worker is held:
/// terminal unmount runs, the same Workspace id is refused as retained, a
/// replacement Workspace on the same Branch mounts, writes and commits beside
/// a concurrent compaction request; then the old worker resumes. The final
/// tree, unique attempts, holder/overlay cleanup and post-release compaction
/// are checked.
#[test]
fn q18_interruption_matrix_before_after_authorization() {
    for test in TestStore::both("q18-matrix", seed()) {
        let kind = format!("{:?}", test.kind);
        seed_trash(&test, "trash-matrix");
        let mut scenario = 0u8;
        for (dispatch, fused) in [("separate", false), ("fused", true)] {
            for (when, before) in [("before", true), ("after", false)] {
                scenario += 1;
                let label = format!("{kind}-{dispatch}-{when}");
                let branch = test.fork(&format!("m-{dispatch}-{when}"));
                let (daemon, hold) = if dispatch == "separate" && !before {
                    let (daemon, hold) = Daemon::gated(&test, &label);
                    (daemon, Some(hold))
                } else {
                    (Daemon::new(&test, &label), None)
                };
                let service = daemon.service().clone();
                let old_id = 0x10;
                let old_token = mount(&service, old_id, branch).unwrap();
                let old_bytes = format!("old {label}\n").into_bytes();
                write_file(&service, old_token, "/old", &old_bytes);

                let (old_worker, pause) = if let Some(hold) = hold {
                    let worker = spawn_commit(service.clone(), old_token, true, None);
                    assert!(hold.wait_entered(WAIT), "{label}: history hold entry");
                    (worker, OldPause::History(hold))
                } else if before {
                    let gate = PhaseGate::new();
                    let worker = spawn_commit(
                        service.clone(),
                        old_token,
                        !fused,
                        Some((gate.clone(), &["validate"])),
                    );
                    assert!(gate.wait_entered(WAIT), "{label}: before-auth pause");
                    (worker, OldPause::Phase(gate))
                } else {
                    let gate = PhaseGate::new();
                    let worker = spawn_commit(
                        service.clone(),
                        old_token,
                        false,
                        Some((gate.clone(), &["publish.fused"])),
                    );
                    assert!(gate.wait_entered(WAIT), "{label}: publish.fused pause");
                    let lane_handles =
                        Handles::open_writable(&test.selection, &test.binding, CURSOR).unwrap();
                    let lane = history(&lane_handles).publish_lane().unwrap();
                    gate.release();
                    // The worker passed the phase before authorization; the
                    // held lane stops its write transaction until release.
                    thread::sleep(Duration::from_millis(120));
                    assert!(!worker.is_finished(), "{label}: old worker waits at lane");
                    (
                        worker,
                        OldPause::FusedLane {
                            lane,
                            handles: lane_handles,
                        },
                    )
                };

                let unmounted = service
                    .unmount(old_token)
                    .unwrap_or_else(|e| panic!("{label}: terminal unmount: {e:?}"));
                assert!(
                    matches!(
                        unmounted.reply,
                        Reply::UnmountPending(
                            _,
                            layerfs_protocol::daemon::CommitKnowledge::Unknown
                        )
                    ),
                    "{label}: unmount while commit paused: {:?}",
                    unmounted.reply
                );
                let same = mount(&service, old_id, branch);
                assert!(
                    matches!(same, Err(Failure::Rejected(ControlCode::Busy, _))),
                    "{label}: same id must remain retained until the old worker ends: {same:?}"
                );
                let (rep_tx, rep_rx) = mpsc::channel();
                let rep_service = service.clone();
                let new_id = 0x80;
                let new_bytes = format!("new {label}\n").into_bytes();
                let new_bytes_worker = new_bytes.clone();
                let label_worker = label.clone();
                let rep = thread::spawn(move || {
                    let token = mount(&rep_service, new_id, branch)
                        .unwrap_or_else(|e| panic!("{label_worker}: replacement mount: {e:?}"));
                    write_file(&rep_service, token, "/new", &new_bytes_worker);
                    let result = rep_service.execute_control(&commit_request(token, false));
                    let _ = rep_tx.send((token, result));
                });
                let (cmp_handle, cmp_rx) = spawn_compact(&test, 0x20 + scenario);
                pause.release();
                let old_result = old_worker.join().unwrap();
                rep.join().unwrap();
                let (replacement, replacement_result) =
                    rep_rx.recv_timeout(WAIT).expect("replacement answers");
                match &replacement_result {
                    Ok(done) => assert!(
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
                        "{label}: replacement commit: {:?}",
                        done.reply
                    ),
                    Err(error) => panic!("{label}: replacement commit failed: {error:?}"),
                }
                let compact_result = cmp_rx.recv_timeout(WAIT).expect("compaction answers");
                cmp_handle.join().unwrap();
                let old_id_published = published_id(&old_result);
                println!(
                    "Q18_MATRIX {label} old={} compact={:?}",
                    result_text(&old_result),
                    compact_result
                        .as_ref()
                        .map(|p| p.as_str())
                        .map_err(|e| format!("{e:?}"))
                );
                drop(old_result);
                drop(replacement_result);
                assert!(
                    compact_result != Ok(CompactPath::Rebuild)
                        || live_holders(&test, branch).is_empty(),
                    "{label}: rebuild ran while a holder existed"
                );
                wait_until(&format!("{label}: old holder cleanup"), || {
                    service.workspaces() == Some(1)
                });
                let rows = live_holders(&test, branch);
                assert_eq!(rows.len(), 1, "{label}: live holder rows: {rows:?}");
                assert_eq!(rows[0].kind, GcIntentKind::Mount);
                assert_eq!(
                    rows[0].workspace,
                    Some([new_id; 32]),
                    "{label}: exact holder"
                );
                assert!(
                    !daemon.overlay(old_token).exists(),
                    "{label}: old overlay still exists"
                );
                assert!(
                    daemon.overlay(replacement).exists(),
                    "{label}: replacement overlay missing"
                );
                service.unmount(replacement).unwrap();
                wait_until(&format!("{label}: replacement cleanup"), || {
                    service.workspaces() == Some(0)
                });
                assert!(!daemon.overlay(replacement).exists());
                drop(service);
                drop(daemon);
                let after_compact = compact(&test, 0x60 + scenario);
                assert!(
                    after_compact.is_ok(),
                    "{label}: post-release compaction: {after_compact:?}"
                );
                let final_compact = compact(&test, 0xa0 + scenario);
                assert!(
                    final_compact.is_ok(),
                    "{label}: second compaction: {final_compact:?}"
                );
                let mut expected: Vec<(&str, &[u8])> =
                    vec![("/new", new_bytes.as_slice()), ("/seed", b"seed\n")];
                if old_id_published.is_some() {
                    expected.push(("/old", old_bytes.as_slice()));
                }
                assert_clean_tree(&test, branch, &expected, &label);
                if let Some(id) = old_id_published {
                    assert!(
                        test.chain(branch).iter().any(|record| record.id == id),
                        "{label}: old publication missing from the chain"
                    );
                }
                assert_attempts_unique(&test, branch);
            }
        }
    }
}

/// A publication authorized before terminal unmount still commits after the
/// revocation; the old Workspace then closes with a known publication, its
/// holder and overlay are released, and a fresh mount sees the published
/// bytes. Both dispatch paths and backends are covered.
#[test]
fn q18_authorized_publication_survives_terminal_unmount() {
    for test in TestStore::both("q18-authorized", seed()) {
        let kind = format!("{:?}", test.kind);
        for (dispatch, _fused) in [("separate", false), ("fused", true)] {
            let label = format!("{kind}-{dispatch}");
            let branch = test.fork(&format!("a-{dispatch}"));
            let (daemon, hold) = if dispatch == "separate" {
                let (daemon, hold) = Daemon::gated(&test, &label);
                (daemon, Some(hold))
            } else {
                (Daemon::new(&test, &label), None)
            };
            let service = daemon.service().clone();
            let old_id = 0x31;
            let old_token = mount(&service, old_id, branch).unwrap();
            let bytes = format!("authorized {label}\n").into_bytes();
            write_file(&service, old_token, "/old", &bytes);
            let (old_worker, pause) = if let Some(hold) = hold {
                let worker = spawn_commit(service.clone(), old_token, true, None);
                assert!(hold.wait_entered(WAIT), "{label}: history hold");
                (worker, OldPause::History(hold))
            } else {
                let gate = PhaseGate::new();
                let worker = spawn_commit(
                    service.clone(),
                    old_token,
                    false,
                    Some((gate.clone(), &["publish.fused"])),
                );
                assert!(gate.wait_entered(WAIT), "{label}: fused pause");
                let lane_handles =
                    Handles::open_writable(&test.selection, &test.binding, CURSOR).unwrap();
                let lane = history(&lane_handles).publish_lane().unwrap();
                gate.release();
                thread::sleep(Duration::from_millis(120));
                assert!(!worker.is_finished());
                (
                    worker,
                    OldPause::FusedLane {
                        lane,
                        handles: lane_handles,
                    },
                )
            };
            let unmounted = service.unmount(old_token).unwrap();
            assert!(
                matches!(
                    unmounted.reply,
                    Reply::UnmountPending(_, layerfs_protocol::daemon::CommitKnowledge::Unknown)
                ),
                "{label}: unmount reply {:?}",
                unmounted.reply
            );
            pause.release();
            let old_result = old_worker.join().unwrap();
            let id = published_id(&old_result).unwrap_or_else(|| {
                panic!(
                    "{label}: authorized publication did not land: {}",
                    result_text(&old_result)
                )
            });
            assert!(
                matches!(
                    &old_result,
                    Err(Failure::Commit(failed))
                        if failed.published.is_some()
                            && format!("{:?}", failed.error).contains("mount revoked")
                ),
                "{label}: install after unmount: {}",
                result_text(&old_result)
            );
            drop(old_result);
            wait_until(&format!("{label}: cleanup"), || {
                service.workspaces() == Some(0)
            });
            assert!(
                live_holders(&test, branch).is_empty(),
                "{label}: holder residue"
            );
            assert!(
                !daemon.overlay(old_token).exists(),
                "{label}: overlay residue"
            );
            drop(service);
            drop(daemon);
            assert!(
                compact(&test, 0x71).is_ok(),
                "{label}: compaction after cleanup"
            );
            assert_eq!(test.chain(branch)[0].id, id, "{label}: head");
            assert_clean_tree(&test, branch, &[("/old", bytes.as_slice())], &label);
            assert_attempts_unique(&test, branch);
        }
    }
}

/// An authorized Commit paused before local install survives the daemon's
/// orderly stop (`close_bound`): the live holder and overlay stay until the
/// worker ends, the Commit completes, and a replacement on the same Branch
/// is undisturbed.
#[test]
fn q18_close_bound_keeps_authorized_commit_and_replacement() {
    for test in TestStore::both("q18-close-bound", seed()) {
        let kind = format!("{:?}", test.kind);
        for (dispatch, force) in [("separate", true), ("fused", false)] {
            let label = format!("{kind}-{dispatch}");
            let branch = test.fork(&format!("c-{dispatch}"));
            let daemon = Daemon::new(&test, &label);
            let service = daemon.service().clone();
            let old_id = 0x61;
            let old_token = mount(&service, old_id, branch).unwrap();
            let old_bytes = format!("old close_bound {label}\n").into_bytes();
            write_file(&service, old_token, "/old", &old_bytes);
            let gate = PhaseGate::new();
            let worker = spawn_commit(
                service.clone(),
                old_token,
                force,
                Some((gate.clone(), &["install"])),
            );
            assert!(gate.wait_entered(WAIT), "{label}: install pause");
            let before = live_holders(&test, branch);
            assert!(
                before.iter().any(|row| row.workspace == Some([old_id; 32])),
                "{label}: old holder before stop: {before:?}"
            );
            assert!(
                daemon.overlay(old_token).exists(),
                "{label}: old overlay before stop"
            );
            service.close_bound();
            assert!(
                !worker.is_finished(),
                "{label}: worker ended during orderly stop"
            );
            assert_eq!(
                service.workspaces(),
                Some(1),
                "{label}: orderly stop dropped the active Commit"
            );
            let rows = live_holders(&test, branch);
            assert!(
                rows.iter().any(|row| row.workspace == Some([old_id; 32])),
                "{label}: old holder lost by stop: {rows:?}"
            );
            assert!(
                daemon.overlay(old_token).exists(),
                "{label}: old overlay lost by stop"
            );
            let replacement_id = 0x62;
            let new_token = mount(&service, replacement_id, branch)
                .unwrap_or_else(|e| panic!("{label}: replacement mount after stop: {e:?}"));
            let new_bytes = format!("new close_bound {label}\n").into_bytes();
            write_file(&service, new_token, "/new", &new_bytes);
            let replacement = service.execute_control(&commit_request(new_token, false));
            assert!(
                matches!(&replacement, Ok(done) if matches!(done.reply, Reply::Committed { merged: None, folded: false, .. } | Reply::Committed { merged: Some(_), folded: false, .. })),
                "{label}: replacement commit after close_bound: {:?}",
                replacement.as_ref().map(|d| &d.reply)
            );
            drop(replacement);
            gate.release();
            let old_result = worker.join().unwrap();
            let old_record = published_id(&old_result).unwrap_or_else(|| {
                panic!(
                    "{label}: authorized Commit did not complete: {}",
                    result_text(&old_result)
                )
            });
            assert!(
                matches!(&old_result, Ok(done) if matches!(done.reply, Reply::Committed { merged: None, folded: false, .. } | Reply::Committed { merged: Some(_), folded: false, .. })),
                "{label}: authorized Commit outcome: {}",
                result_text(&old_result)
            );
            assert!(
                daemon.overlay(old_token).exists(),
                "{label}: old overlay gone before its terminal unmount"
            );
            service.unmount(old_token).unwrap();
            wait_until(&format!("{label}: old cleanup"), || {
                service.workspaces() == Some(1)
            });
            assert!(
                !daemon.overlay(old_token).exists(),
                "{label}: old overlay after unmount"
            );
            service.unmount(new_token).unwrap();
            wait_until(&format!("{label}: replacement cleanup"), || {
                service.workspaces() == Some(0)
            });
            assert!(!daemon.overlay(new_token).exists());
            drop(service);
            drop(daemon);
            assert!(
                test.chain(branch)
                    .iter()
                    .any(|record| record.id == old_record),
                "{label}: old publication missing from chain"
            );
            assert_clean_tree(
                &test,
                branch,
                &[
                    ("/old", old_bytes.as_slice()),
                    ("/new", new_bytes.as_slice()),
                ],
                &label,
            );
            assert_attempts_unique(&test, branch);
        }
    }
}

/// Lost reply and dropped client socket: the original publication is already
/// committed but its worker is still paused before install while the client
/// stops waiting. Another connection unmounts the old generation, mounts a
/// replacement on the same Branch, commits beside it and the original worker
/// then settles without a resend. A daemon restart on the same Store with a
/// dead-owner holder row evicts that stale holder on admission, then commits
/// and reads every byte back.
#[test]
fn q18_lost_reply_socket_drop_and_restart_eviction() {
    for test in TestStore::both("q18-restart", seed()) {
        let kind = format!("{:?}", test.kind);
        for (dispatch, fused) in [("separate", false), ("fused", true)] {
            let label = format!("{kind}-{dispatch}");
            seed_trash(&test, &format!("trash-{dispatch}"));
            let branch = test.fork(&format!("r-{dispatch}"));
            let daemon = Daemon::new(&test, &label);
            let service = daemon.service().clone();
            let old_id = 0x41;
            let old_token = mount(&service, old_id, branch).unwrap();
            let socket_bytes = format!("socket {label}\n").into_bytes();
            write_file(&service, old_token, "/socket", &socket_bytes);

            let gate = PhaseGate::new();
            let (done_tx, done_rx) = mpsc::channel();
            let worker_service = service.clone();
            let worker = {
                let gate = gate.clone();
                thread::spawn(move || {
                    let _recording = Recording::start();
                    mark_phases(Some(gate.mark(&["install"])));
                    let result = worker_service.execute_control(&commit_request(old_token, !fused));
                    mark_phases(None);
                    // The client socket is gone: sending the answer fails and
                    // is ignored, as a lost reply.
                    let _ = done_tx.send(result);
                })
            };
            assert!(gate.wait_entered(WAIT), "{label}: install pause");
            drop(done_rx);
            let unmounted = service.unmount(old_token).unwrap();
            assert!(
                matches!(
                    unmounted.reply,
                    Reply::UnmountPending(_, layerfs_protocol::daemon::CommitKnowledge::Unknown)
                ),
                "{label}: unmount before old answer: {:?}",
                unmounted.reply
            );
            let new_id = 0x42;
            let new_token = mount(&service, new_id, branch).unwrap();
            let new_bytes = format!("new {label}\n").into_bytes();
            write_file(&service, new_token, "/new", &new_bytes);
            let replacement = service.execute_control(&commit_request(new_token, false));
            assert!(
                matches!(&replacement, Ok(done) if matches!(done.reply, Reply::Committed { merged: None, folded: false, .. } | Reply::Committed { merged: Some(_), folded: false, .. })),
                "{label}: replacement commit: {:?}",
                replacement.as_ref().map(|d| &d.reply)
            );
            drop(replacement);
            gate.release();
            worker.join().unwrap();
            wait_until(&format!("{label}: old cleanup"), || {
                service.workspaces() == Some(1)
            });
            let rows = live_holders(&test, branch);
            assert_eq!(
                rows.len(),
                1,
                "{label}: holders after old cleanup: {rows:?}"
            );
            assert_eq!(rows[0].workspace, Some([new_id; 32]));
            assert!(!daemon.overlay(old_token).exists());
            service.unmount(new_token).unwrap();
            wait_until(&format!("{label}: all unmounted"), || {
                service.workspaces() == Some(0)
            });
            drop(service);
            drop(daemon);
            assert_clean_tree(
                &test,
                branch,
                &[
                    ("/socket", socket_bytes.as_slice()),
                    ("/new", new_bytes.as_slice()),
                ],
                &label,
            );

            // Restart: a dead owner's leftover holder row exists in the Store
            // before the fresh daemon mounts the same Branch.
            let (runtime, boot) = dead_tokens();
            let dead_op = if fused { 0xda } else { 0xd9 };
            let dead = GcIntent::shared(
                [dead_op; 16],
                GcIntentKind::Mount,
                GcScopeKind::Branch,
                branch.as_slice().to_vec(),
            )
            .in_project(test.stack.as_slice())
            .named(Some("adv"), Some("restart"))
            .owned(Some(&runtime), Some(&boot));
            let handles = Handles::open_writable(&test.selection, &test.binding, CURSOR).unwrap();
            history(&handles).gc_register(&dead).unwrap();
            handles.close();
            drop(handles);
            let restarted = Daemon::new(&test, &format!("{label}-restart"));
            let service = restarted.service().clone();
            let after_id = 0x43;
            let after_token = mount(&service, after_id, branch)
                .unwrap_or_else(|e| panic!("{label}: fresh daemon mount after restart: {e:?}"));
            let rows = live_holders(&test, branch);
            assert!(
                rows.iter().any(|row| row.workspace == Some([after_id; 32])),
                "{label}: fresh mount missing its holder: {rows:?}"
            );
            assert!(
                rows.iter().any(|row| row.op_id == [dead_op; 16]),
                "{label}: stale mount row is not a mount conflict: {rows:?}"
            );
            let after_bytes = format!("after restart {label}\n").into_bytes();
            write_file(&service, after_token, "/after", &after_bytes);
            let result = service
                .execute_control(&commit_request(after_token, false))
                .unwrap_or_else(|e| panic!("{label}: post-restart commit: {e:?}"));
            assert!(matches!(
                result.reply,
                Reply::Committed {
                    merged: None,
                    folded: false,
                    ..
                } | Reply::Committed {
                    merged: Some(_),
                    folded: false,
                    ..
                }
            ));
            service.unmount(after_token).unwrap();
            wait_until(&format!("{label}: post-restart unmount"), || {
                service.workspaces() == Some(0)
            });
            assert!(!restarted.overlay(after_token).exists());
            drop(service);
            drop(restarted);
            assert_clean_tree(
                &test,
                branch,
                &[
                    ("/socket", socket_bytes.as_slice()),
                    ("/new", new_bytes.as_slice()),
                    ("/after", after_bytes.as_slice()),
                ],
                &label,
            );
            assert_attempts_unique(&test, branch);
        }
    }
}

/// A lost publication reply: the Store transaction commits, then the history
/// boundary reports `UnknownOutcome` to the Commit. The old Workspace keeps
/// uncertainty, terminal unmount settles its exact holder and overlay within
/// the bounded cleanup, a fresh mount reads the published bytes, and the
/// stored attempt remains unique and lookupable.
#[test]
fn q18_lost_publication_reply_stays_unknown_and_cleans_bounded() {
    for test in TestStore::both("q18-lost-ack", seed()) {
        let kind = format!("{:?}", test.kind);
        let branch = test.fork("lost");
        let daemon = Daemon::lost_ack(&test, &kind);
        let service = daemon.service().clone();
        let old_id = 0x51;
        let old_token = mount(&service, old_id, branch).unwrap();
        let bytes = format!("lost ack {kind}\n").into_bytes();
        write_file(&service, old_token, "/lost", &bytes);
        let failed = service
            .execute_control(&commit_request(old_token, true))
            .expect_err("the lost reply must report failure");
        let Failure::Commit(failed) = failed else {
            panic!("{kind}: expected Commit failure, got {failed:?}");
        };
        assert!(
            failed.published.is_none() && failed.uncertain(),
            "{kind}: lost reply must stay uncertain"
        );
        assert!(
            format!("{:?}", failed.error).contains("UnknownOutcome"),
            "{kind}: lost reply error {:?}",
            failed.error
        );
        drop(failed);
        let unmounted = service.unmount(old_token).unwrap();
        assert!(
            matches!(
                unmounted.reply,
                Reply::UnmountPending(_, layerfs_protocol::daemon::CommitKnowledge::Unknown)
            ),
            "{kind}: unmount after lost reply: {:?}",
            unmounted.reply
        );
        wait_until(&format!("{kind}: lost-reply cleanup"), || {
            service.workspaces() == Some(0)
        });
        // The Workspace leaves the registry before its last holder lets go of
        // the file, which deletes it.
        wait_until(&format!("{kind}: overlay after lost reply"), || {
            !daemon.overlay(old_token).exists()
        });
        assert!(
            live_holders(&test, branch).is_empty(),
            "{kind}: holder after lost reply"
        );
        drop(service);
        drop(daemon);
        assert_eq!(read_file_exact(&test, branch, "/lost"), bytes);
        let chain = test.chain(branch);
        assert_eq!(chain.len(), 1, "{kind}: one publication landed");
        assert_attempts_unique(&test, branch);
        assert!(compact(&test, 0x91).is_ok(), "{kind}: compaction");
        assert_eq!(read_file_exact(&test, branch, "/lost"), bytes);
        assert!(test.integrity_failures().is_empty(), "{kind}: audit");
    }
}

fn read_file_exact(test: &TestStore, branch: BranchId, path: &str) -> Vec<u8> {
    match test.tree(branch).get(path) {
        Some(adversary::Node::File(bytes)) => bytes.clone(),
        other => panic!("expected file at {path}: {other:?}"),
    }
}
