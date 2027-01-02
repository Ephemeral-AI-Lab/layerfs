//! Real read-only connections: pool lifetime, stale clients, failed bind and stop races.
use crate::installed as support;
#[allow(dead_code)]
#[path = "../support/gate/store.rs"]
mod store_gate;

use layerfs_content::{AuthenticatedObjects, ObjectId};
use layerfs_history::*;
use layerfs_persistence::{SqliteHandles, StorageProvider};
use layerfs_storage::{ReservationBlocks, Storage, StorageError};
use layerfs_store_service::{
    store::{
        open::open_store_observed, BindError, BindIntent, BindRequest, PortError,
        ReadAdmissionError, ReaderFactory, Store, StoreReader, POOL_CAP, POOL_MIN,
    },
    Owner, OwnerConfig,
};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};
fn request(f: &support::Fixture, tag: u8) -> BindRequest {
    BindRequest {
        branch: f.branch,
        workspace: WorkspaceId::from_authority([tag; 32]).unwrap(),
    }
}
fn owner(f: &support::Fixture) -> Owner {
    Owner::start(
        &f.directory.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig { namespaces: 16 },
    )
    .unwrap()
}
fn eventually(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "bounded wait expired: {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn fresh_mounts_share_pooled_readers_and_old_clients_never_borrow_a_replacement() {
    let f = support::Fixture::new(2, "reader-remount");
    let opened = open_store_observed(
        f.config.clone(),
        support::BINDING,
        support::CURSOR,
        2,
        0,
        ReservationBlocks::default(),
    )
    .unwrap();
    let owner = owner(&f);
    assert_eq!(opened.store.read_handles(), 1);
    let mut old = Vec::new();
    for cycle in 0..4 {
        let bound = opened
            .store
            .bind(owner.client(), request(&f, 81 + cycle))
            .unwrap()
            .workspace;
        let snapshot = bound.snapshot().unwrap();
        let operation = bound.operation().unwrap();
        let ports = operation.ports().fresh();
        ports
            .read_canonical_batch(&[snapshot.effective_root])
            .unwrap();
        let during = opened.store.read_work();
        assert_eq!(during.lent, 0, "no demand in flight here: {during:?}");
        assert!(during.readers <= 1 + POOL_CAP, "{during:?}");
        bound.close().unwrap();
        let after = opened.store.read_work();
        assert_eq!(after.lent, 0, "{after:?}");
        assert_eq!(after.quarantined, 0, "{after:?}");
        assert!(opened.store.read_handles() <= 1 + POOL_MIN, "{after:?}");
        assert_eq!(opened.store.reuse_work().readers_opened, 1);
        old.push((operation, ports, snapshot.effective_root));
        for (operation, ports, root) in &old {
            assert!(ports.fresh().read_canonical_batch(&[*root]).is_err());
            assert!(operation
                .ports()
                .fresh()
                .read_canonical_batch(&[*root])
                .is_err());
        }
    }
    // One Owner never reuses an incarnation. A replacement Owner over the
    // still-open Store may bind the same public ID; old ports must stay closed.
    owner.stop().unwrap();
    let directory = f.directory.join("replacement-owner");
    std::fs::create_dir(&directory).unwrap();
    let replacement = Owner::start(
        &directory.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let bound = opened
        .store
        .bind(replacement.client(), request(&f, 81))
        .unwrap()
        .workspace;
    let before = opened.store.read_work().requests;
    for (_, ports, root) in &old {
        assert!(ports.fresh().read_canonical_batch(&[*root]).is_err());
    }
    assert_eq!(opened.store.read_work().requests, before);
    bound.close().unwrap();
    opened.store.stop_reads();
    opened.store.stop_reads();
    assert_eq!(opened.store.read_handles(), 0);
    assert!(opened.store.read_work().stopping);
    drop((old, bound, opened));
    replacement.stop().unwrap();
    f.cleanup();
}
#[test]
fn a_failed_bind_returns_its_pooled_reader_and_returns_the_original_request() {
    let f = support::Fixture::new(1, "reader-failed-bind");
    let opened = open_store_observed(
        f.config.clone(),
        support::BINDING,
        support::CURSOR,
        1,
        0,
        ReservationBlocks::default(),
    )
    .unwrap();
    let owner = owner(&f);
    let mut input = request(&f, 82);
    input.branch = BranchId::from_authority([99; 16]);
    let failure = opened
        .store
        .bind(owner.client(), input.clone())
        .err()
        .unwrap();
    let BindIntent::Id(returned) = &failure.request else {
        panic!("a bind by identity returns that request: {failure:?}");
    };
    assert_eq!(returned.branch, input.branch);
    assert_eq!(returned.workspace, input.workspace);
    assert!(matches!(failure.error, BindError::MissingBranch(branch) if branch == input.branch));
    // The pooled reader that served the lookup stays idle in the pool.
    let work = opened.store.read_work();
    assert_eq!((work.lent, work.quarantined), (0, 0), "{work:?}");
    assert!(opened.store.read_handles() <= 1 + POOL_MIN);
    let bound = opened
        .store
        .bind(owner.client(), request(&f, 82))
        .unwrap()
        .workspace;
    assert_eq!(opened.store.reuse_work().readers_opened, 1);
    bound.close().unwrap();
    drop((failure, bound, opened));
    owner.stop().unwrap();
    f.cleanup();
}
#[derive(Clone, Copy)]
enum Fault {
    Unknown,
    Panic,
}
struct FaultHistory {
    handles: Arc<SqliteHandles>,
    fault: Option<Fault>,
    calls: Arc<AtomicUsize>,
}
macro_rules! forward {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $out:ty;)*) => {$(
        fn $name(&self, $($arg: $ty),*) -> $out { self.handles.history.$name($($arg),*) }
    )*};
}
impl HistoryCatalog for FaultHistory {
    forward! {
        catalog_id() -> CatalogId;
        incarnation() -> u64;
        layer_stack(id: LayerStackId) -> HistoryResult<Option<LayerStackRecord>>;
        layer_stacks(page: &Page) -> HistoryResult<PageResult<LayerStackRecord>>;
        branch(id: BranchId) -> HistoryResult<Option<BranchRecord>>;
        branch_named(stack: LayerStackId, name: &HistoryName) -> HistoryResult<Option<BranchRecord>>;
        branches(stack: LayerStackId, page: &Page) -> HistoryResult<PageResult<BranchRecord>>;
        commit(id: CommitId) -> HistoryResult<Option<CommitRecord>>;
        layer(id: LayerId) -> HistoryResult<Option<LayerRecord>>;
        commit_history(request: &CommitHistoryRequest) -> HistoryResult<PageResult<CommitRecord>>;
        initialize_layerstack(request: &StackInitialization) -> HistoryResult<LayerStackRecord>;
        fork(request: &ForkRequest) -> HistoryResult<BranchSnapshot>;
        merge_base(left: NodeId, right: NodeId) -> HistoryResult<Option<NodeId>>;
        is_ancestor(ancestor: NodeId, descendant: NodeId) -> HistoryResult<bool>;
        commit_branch(request: &CommitRequest) -> HistoryResult<CommitOutcome>;
        add_layer(request: &AddLayerRequest) -> HistoryResult<AddLayerOutcome>;
        merge_branch(request: &BranchMergeRequest) -> HistoryResult<BranchSnapshot>;
        reserve_inodes(request: &ReserveRequest) -> HistoryResult<Reservation>;
    }
    fn branch_snapshot(&self, branch: BranchId) -> HistoryResult<Option<BranchSnapshot>> {
        let Some(fault) = self.fault else {
            return self.handles.history.branch_snapshot(branch);
        };
        self.calls.fetch_add(1, Ordering::Relaxed);
        match fault {
            Fault::Unknown => Err(HistoryError::UnknownOutcome),
            Fault::Panic => panic!("original reader provider panic"),
        }
    }
}
type Connections = Arc<Mutex<Vec<Weak<StorageProvider>>>>;
fn fault_store_impl(
    f: &support::Fixture,
    fault: Fault,
    every_pooled: bool,
) -> (Arc<Store>, Arc<AtomicUsize>, Connections) {
    let writer =
        SqliteHandles::open_writable(f.config.clone(), support::BINDING, support::CURSOR).unwrap();
    let config = f.config.clone();
    let calls = Arc::new(AtomicUsize::new(0));
    let weak = Arc::new(Mutex::new(Vec::new()));
    let seen = weak.clone();
    let demands = calls.clone();
    let factory: ReaderFactory = Arc::new(move |index| {
        let read = Arc::new(SqliteHandles::open_read_only(
            config.clone(),
            support::BINDING,
            support::CURSOR,
        )?);
        seen.lock().unwrap().push(Arc::downgrade(&read.storage));
        let history = Arc::new(FaultHistory {
            handles: read.clone(),
            fault: (if every_pooled { index != 0 } else { index == 1 }).then_some(fault),
            calls: demands.clone(),
        });
        Ok(StoreReader::new(
            Storage::new(read.storage.clone())?,
            history,
        ))
    });
    let control = factory(0).unwrap();
    let store = Store::new(
        writer.storage,
        Arc::new(writer.history),
        control,
        factory,
        0,
        ReservationBlocks::default(),
        2,
    )
    .unwrap();
    (Arc::new(store), calls, weak)
}
fn fault_store(f: &support::Fixture, fault: Fault) -> (Arc<Store>, Arc<AtomicUsize>, Connections) {
    fault_store_impl(f, fault, false)
}
fn fault_every_pooled_store(
    f: &support::Fixture,
    fault: Fault,
) -> (Arc<Store>, Arc<AtomicUsize>, Connections) {
    fault_store_impl(f, fault, true)
}
#[test]
fn unknown_snapshot_retains_the_exact_reader_cause_and_never_replays_it() {
    let f = support::Fixture::new(1, "reader-unknown");
    let (store, calls, weak) = fault_store(&f, Fault::Unknown);
    let owner = owner(&f);
    let input = request(&f, 83);
    let failure = store.bind(owner.client(), input.clone()).err().unwrap();
    let cause = match failure.error {
        BindError::Read(ref cause) if Arc::ptr_eq(&store.reader_failures()[0].1, cause) => {
            cause.clone()
        }
        other => panic!("{other:?}"),
    };
    assert!(matches!(
        cause.as_ref(),
        PortError::History(HistoryError::UnknownOutcome)
    ));
    assert_eq!(store.reader_failures().len(), 1);
    assert_eq!(store.reader_failures()[0].0, 1);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    // A later mount borrows a fresh healthy pool reader: quarantined reader #1
    // is never borrowed again and its provider is never asked to replay.
    let bound = store.bind(owner.client(), input).unwrap().workspace;
    assert!(Arc::ptr_eq(&store.reader_failures()[0].1, &cause));
    bound.close().unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert!(Arc::ptr_eq(&store.reader_failures()[0].1, &cause));
    store.stop_reads();
    assert_eq!(store.read_handles(), 0);
    assert!(Arc::ptr_eq(&store.reader_failures()[0].1, &cause));
    assert!(weak.lock().unwrap()[0].upgrade().is_none());
    assert!(weak.lock().unwrap()[1].upgrade().is_none());
    for extra in weak.lock().unwrap().iter().skip(2) {
        assert!(extra.upgrade().is_none());
    }
    drop((cause, store));
    owner.stop().unwrap();
    f.cleanup();
}
/// A failed pooled reader returns its slot; the causes kept for reporting are
/// bounded to the pool's slot count instead of growing with every failed
/// demand (#394 review).
#[test]
fn failed_pool_reader_causes_are_bounded_while_their_slots_return() {
    let f = support::Fixture::new(1, "reader-quarantine-cap");
    let (store, calls, weak) = fault_every_pooled_store(&f, Fault::Unknown);
    let owner = owner(&f);
    let input = request(&f, 85);
    let rounds = POOL_CAP + 4;
    for _ in 0..rounds {
        assert!(store.bind(owner.client(), input.clone()).is_err());
    }
    assert_eq!(calls.load(Ordering::Relaxed), rounds);
    let work = store.read_work();
    assert_eq!(work.lent, 0, "{work:?}");
    assert_eq!(work.quarantined, POOL_CAP, "{work:?}");
    assert_eq!(store.reader_failures().len(), POOL_CAP);
    store.stop_reads();
    assert_eq!(store.read_handles(), 0);
    for extra in weak.lock().unwrap().iter() {
        assert!(extra.upgrade().is_none());
    }
    drop(store);
    owner.stop().unwrap();
    f.cleanup();
}
#[test]
fn a_poisoned_reader_keeps_one_original_cause_at_shutdown() {
    let f = support::Fixture::new(1, "reader-poison");
    let (store, calls, weak) = fault_store(&f, Fault::Panic);
    let owner = owner(&f);
    let child_store = store.clone();
    let client = owner.client();
    let input = request(&f, 84);
    let child = std::thread::spawn(move || child_store.bind(client, input));
    assert!(child.join().is_err());
    let first = store.reader_failures()[0].1.clone();
    assert!(matches!(first.as_ref(), PortError::Poisoned));
    store.stop_reads();
    store.stop_reads();
    assert!(Arc::ptr_eq(&store.reader_failures()[0].1, &first));
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(store.read_handles(), 0);
    assert!(weak.lock().unwrap()[1].upgrade().is_none());
    drop((first, store));
    owner.stop().unwrap();
    f.cleanup();
}
#[test]
fn shutdown_racing_a_bind_closes_the_acquired_reader_without_reopening() {
    let f = support::Fixture::new(1, "reader-stop-race");
    let writer =
        SqliteHandles::open_writable(f.config.clone(), support::BINDING, support::CURSOR).unwrap();
    let config = f.config.clone();
    let (entered, started) = mpsc::channel();
    let (release, parked) = mpsc::channel();
    let parked = Mutex::new(parked);
    let weak = Arc::new(Mutex::new(Vec::new()));
    let seen = weak.clone();
    let factory: ReaderFactory = Arc::new(move |index| {
        let read =
            SqliteHandles::open_read_only(config.clone(), support::BINDING, support::CURSOR)?;
        seen.lock().unwrap().push(Arc::downgrade(&read.storage));
        let reader = StoreReader::new(Storage::new(read.storage)?, Arc::new(read.history));
        if index > 0 {
            entered.send(()).unwrap();
            parked
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(2))
                .map_err(|_| StorageError::Integrity("bounded reader-opening wait expired"))?;
        }
        Ok(reader)
    });
    let control = factory(0).unwrap();
    let store = Arc::new(
        Store::new(
            writer.storage,
            Arc::new(writer.history),
            control,
            factory,
            0,
            ReservationBlocks::default(),
            1,
        )
        .unwrap(),
    );
    let owner = owner(&f);
    let child_store = store.clone();
    let client = owner.client();
    let input = request(&f, 85);
    let child = std::thread::spawn(move || child_store.bind(client, input));
    started.recv_timeout(Duration::from_secs(2)).unwrap();
    store.stop_reads();
    release.send(()).unwrap();
    let failure = child.join().unwrap().err().unwrap();
    assert!(
        matches!(failure.error, BindError::Read(ref error) if matches!(error.as_ref(), PortError::ReadAdmission(ReadAdmissionError::Stopped)))
    );
    assert_eq!(store.read_handles(), 0);
    assert_eq!(weak.lock().unwrap().len(), 2);
    assert!(weak
        .lock()
        .unwrap()
        .iter()
        .all(|connection| connection.upgrade().is_none()));
    drop((failure, store));
    owner.stop().unwrap();
    f.cleanup();
}

struct UncertainPlan;
impl layerfs_storage::port::PackReadPlan for UncertainPlan {
    fn select(
        &mut self,
        _: layerfs_storage::location::PackInfo,
        _: &[u8],
    ) -> Result<layerfs_storage::port::PackReadChoice, layerfs_storage::port::PersistenceError>
    {
        Err(layerfs_storage::port::PersistenceError::Uncertain)
    }
}
/// A quarantined pooled reader keeps its cause on the daemon's pool
/// (`Store::reader_failures`) and closes its connection; the Workspace's close
/// still releases its mount admission intent (#776 G5, #394).
#[test]
fn a_quarantined_pool_reader_keeps_its_cause_while_mount_intent_is_released() {
    use layerfs_storage::port::PackPersistence;
    let f = support::Fixture::new(1, "reader-close-intent");
    let writer =
        SqliteHandles::open_writable(f.config.clone(), support::BINDING, support::CURSOR).unwrap();
    let config = f.config.clone();
    let providers: Arc<Mutex<Vec<Arc<StorageProvider>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen = providers.clone();
    let factory: ReaderFactory = Arc::new(move |_| {
        let read =
            SqliteHandles::open_read_only(config.clone(), support::BINDING, support::CURSOR)?;
        seen.lock().unwrap().push(read.storage.clone());
        Ok(StoreReader::new(
            Storage::new(read.storage)?,
            Arc::new(read.history),
        ))
    });
    let control = factory(0).unwrap();
    let store = Arc::new(
        Store::new(
            writer.storage,
            Arc::new(writer.history),
            control,
            factory,
            0,
            ReservationBlocks::default(),
            1,
        )
        .unwrap(),
    );
    let owner = owner(&f);
    let bound = store
        .bind(owner.client(), request(&f, 86))
        .unwrap()
        .workspace;
    let held = || {
        SqliteHandles::open_read_only(f.config.clone(), support::BINDING, support::CURSOR)
            .unwrap()
            .history
            .gc_intents(
                layerfs_history::records::GcScopeKind::Branch,
                f.branch.as_slice(),
            )
            .unwrap()
            .len()
    };
    assert_eq!(held(), 1, "the mount holds its Branch");

    // Pool reader #1 is `providers[1]` (control was opened first at index 0).
    let root = bound.snapshot().unwrap().effective_root;
    let pool_provider = providers.lock().unwrap()[1].clone();
    let mut rows = Vec::new();
    pool_provider.locate(&[root], &mut rows).unwrap();
    assert!(pool_provider
        .read_scoped_pack(rows[0].location.pack_id, &mut UncertainPlan)
        .is_err());
    // An id the session never read, so no cache answers it.
    let absent = ObjectId::for_bytes(b"an object this Store never saved");
    let operation = bound.operation().unwrap();
    assert!(operation
        .ports()
        .fresh()
        .read_canonical_batch(&[absent])
        .is_err());

    // Unmount succeeds cleanly and still releases the mount intent; the pool
    // keeps the quarantined reader's exact cause after closing its connection.
    bound.close().unwrap();
    assert_eq!(held(), 0, "the closed mount no longer holds its Branch");
    let work = store.read_work();
    assert_eq!((work.lent, work.quarantined), (0, 1), "{work:?}");
    assert_eq!(store.reader_failures().len(), 1);
    assert_eq!(store.reader_failures()[0].0, 1);
    let failures_before = store.reader_failures()[0].1.clone();
    assert!(matches!(
        failures_before.as_ref(),
        PortError::Storage(error) if error.is_unknown_outcome()
    ));
    drop((operation, bound, pool_provider, store));
    owner.stop().unwrap();
    f.cleanup();
}

/// #394: 64 mounted SQLite Workspaces share one pool of at most `POOL_CAP`
/// readers, independent of Workspace count.
#[test]
fn sqlite_64_mounted_workspaces_share_at_most_pool_cap_readers() {
    use layerfs_store_service::filesystem::change::mutation::Mutation;
    const WORKSPACES: usize = 64;
    const THREADS: usize = 16;
    let f = support::Fixture::built("sqlite-64-ws", |source| {
        for n in 0..WORKSPACES {
            std::fs::write(
                source.join(format!("f{n:02}.bin")),
                format!("payload-{n:02}\n"),
            )
            .unwrap();
        }
        WORKSPACES
    });
    let opened = open_store_observed(
        f.config.clone(),
        support::BINDING,
        support::CURSOR,
        WORKSPACES,
        0,
        ReservationBlocks::default(),
    )
    .unwrap();
    let overlay_dir = f.directory.join("overlay-64");
    std::fs::create_dir_all(&overlay_dir).unwrap();
    let owner = Owner::start(
        &overlay_dir.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig {
            namespaces: WORKSPACES,
        },
    )
    .unwrap();
    let mut bounds = Vec::with_capacity(WORKSPACES);
    for n in 0..WORKSPACES {
        let mut bytes = [0u8; 32];
        bytes[0] = n as u8 + 1;
        bytes[1] = 0x39;
        bounds.push(
            opened
                .store
                .bind(
                    owner.client(),
                    BindRequest {
                        branch: f.branch,
                        workspace: WorkspaceId::from_authority(bytes).unwrap(),
                    },
                )
                .unwrap()
                .workspace,
        );
    }
    let peak_handles = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|scope| {
        let mut workers = Vec::with_capacity(THREADS);
        for t in 0..THREADS {
            let bounds = &bounds;
            let peak = peak_handles.clone();
            let store = &opened.store;
            workers.push(scope.spawn(move || {
                for n in (t..WORKSPACES).step_by(THREADS) {
                    let view = Mutation::new(&bounds[n]).unwrap();
                    let path = format!("/f{n:02}.bin");
                    let stat = view.optional(&path).unwrap().unwrap();
                    let bytes = view.read(stat.serial, 0, 64).unwrap();
                    assert_eq!(bytes, format!("payload-{n:02}\n").into_bytes());
                    view.finish().unwrap();
                    peak.fetch_max(store.read_handles(), Ordering::Relaxed);
                }
            }));
        }
        for worker in workers {
            worker.join().unwrap();
        }
    });
    let peak = peak_handles.load(Ordering::Relaxed);
    assert!(
        peak <= 1 + POOL_CAP,
        "peak read handles {peak} exceeds 1 + POOL_CAP"
    );
    assert!(opened.store.read_handles() <= 1 + POOL_CAP);
    assert!(opened.store.reuse_work().readers_opened <= POOL_CAP as u64);
    for bound in bounds {
        bound.close().unwrap();
    }
    let after = opened.store.read_work();
    assert_eq!((after.lent, after.quarantined), (0, 0), "{after:?}");
    assert!(opened.store.read_handles() <= 1 + POOL_MIN, "{after:?}");
    drop(opened);
    owner.stop().unwrap();
    f.cleanup();
}

fn pooled_demand(
    store: &Arc<Store>,
    workspace: WorkspaceId,
    tag: u64,
) -> Result<(), Arc<PortError>> {
    let scope = ObjectId::for_bytes(b"pool-backpressure-scope");
    store
        .ports_for(scope, workspace)
        .canonical_lengths(&[ObjectId::for_bytes(&tag.to_le_bytes())])?;
    Ok(())
}

/// #394: holding all `POOL_CAP` pool readers blocks further borrowers on the
/// condition variable without opening more connections; a returned reader
/// unblocks them with pool wait recorded, and `stop_reads()` wakes blocked
/// borrowers with `ReadAdmission(Stopped)` without waiting on lent readers.
#[test]
fn pool_backpressure_bounds_connections_and_stop_reads_wakes_waiters() {
    use layerfs_storage::port::PackPersistence;
    let f = support::Fixture::new(1, "pool-backpressure");
    let writer =
        SqliteHandles::open_writable(f.config.clone(), support::BINDING, support::CURSOR).unwrap();
    let config = f.config.clone();
    let gate = store_gate::Gate::new();
    let live = Arc::new(AtomicUsize::new(0));
    let peak_live = Arc::new(AtomicUsize::new(0));
    let pool_opens = Arc::new(AtomicUsize::new(0));
    let factory: ReaderFactory = {
        let live = live.clone();
        let peak_live = peak_live.clone();
        let pool_opens = pool_opens.clone();
        let gate_factory = gate.clone();
        Arc::new(move |index| {
            let read =
                SqliteHandles::open_read_only(config.clone(), support::BINDING, support::CURSOR)?;
            if index == 0 {
                return Ok(StoreReader::new(
                    Storage::new(read.storage)?,
                    Arc::new(read.history),
                ));
            }
            pool_opens.fetch_add(1, Ordering::SeqCst);
            let now = live.fetch_add(1, Ordering::SeqCst) + 1;
            peak_live.fetch_max(now, Ordering::SeqCst);
            let live_on_close = live.clone();
            let provider: Arc<dyn PackPersistence> = Arc::new(store_gate::Gated {
                inner: read.storage,
                gate: gate_factory.clone(),
            });
            Ok(
                StoreReader::new(Storage::new(provider)?, Arc::new(read.history)).on_close(
                    move || {
                        live_on_close.fetch_sub(1, Ordering::SeqCst);
                    },
                ),
            )
        })
    };
    let control = factory(0).unwrap();
    let store = Arc::new(
        Store::new(
            writer.storage,
            Arc::new(writer.history),
            control,
            factory,
            0,
            ReservationBlocks::default(),
            POOL_CAP + 4,
        )
        .unwrap(),
    );
    let workspace = WorkspaceId::from_authority([40; 32]).unwrap();
    store.mount_reader(workspace).unwrap();

    // Phase 1: all POOL_CAP readers held; a 9th demand waits and completes on return.
    gate.arm();
    let (done_tx, done_rx) = mpsc::channel();
    let mut workers = Vec::new();
    for worker in 0..POOL_CAP {
        let store = store.clone();
        let tx = done_tx.clone();
        workers.push(std::thread::spawn(move || {
            let answer = pooled_demand(&store, workspace, 10_000 + worker as u64);
            let _ = tx.send(answer);
        }));
    }
    drop(done_tx);
    eventually("all pool readers held in gate", || {
        gate.observe().holding == POOL_CAP as u64
    });
    assert_eq!(store.read_work().lent, POOL_CAP);
    assert_eq!(pool_opens.load(Ordering::SeqCst), POOL_CAP);
    let lock_before = store.read_work().lock_wait_ns;
    let (ninth_tx, ninth_rx) = mpsc::channel();
    let ninth_store = store.clone();
    let ninth_worker = std::thread::spawn(move || {
        let answer = pooled_demand(&ninth_store, workspace, 99_999);
        let _ = ninth_tx.send(answer);
    });
    assert!(matches!(
        ninth_rx.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    assert_eq!(pool_opens.load(Ordering::SeqCst), POOL_CAP, "no 9th open");
    assert!(peak_live.load(Ordering::SeqCst) <= POOL_CAP);
    gate.release();
    for _ in 0..POOL_CAP {
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("held worker completed")
            .expect("held worker read succeeded");
    }
    ninth_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("9th borrower woken by a returned reader")
        .expect("9th borrower succeeded");
    for worker in workers {
        worker.join().unwrap();
    }
    ninth_worker.join().unwrap();
    assert!(
        store.read_work().lock_wait_ns > lock_before,
        "pool wait recorded"
    );
    assert_eq!(store.read_work().lent, 0);
    assert_eq!(pool_opens.load(Ordering::SeqCst), POOL_CAP);

    // Phase 2: a blocked borrower wakes with Stopped while `stop_reads()`
    // waits for the held readers.
    gate.arm();
    let (held_tx, held_rx) = mpsc::channel();
    let mut held_workers = Vec::new();
    for worker in 0..POOL_CAP {
        let store = store.clone();
        let tx = held_tx.clone();
        held_workers.push(std::thread::spawn(move || {
            let answer = pooled_demand(&store, workspace, 20_000 + worker as u64);
            let _ = tx.send(answer);
        }));
    }
    drop(held_tx);
    eventually("all pool readers held in gate again", || {
        gate.observe().holding == POOL_CAP as u64
    });
    let (waiter_tx, waiter_rx) = mpsc::channel();
    let waiter_store = store.clone();
    let waiter = std::thread::spawn(move || {
        let answer = pooled_demand(&waiter_store, workspace, 88_888);
        let _ = waiter_tx.send(answer);
    });
    assert!(matches!(
        waiter_rx.recv_timeout(Duration::from_millis(100)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    let stop_store = store.clone();
    let (stop_tx, stop_rx) = mpsc::channel();
    let stopping = std::thread::spawn(move || {
        stop_store.stop_reads();
        let _ = stop_tx.send(());
    });
    let wake_started = Instant::now();
    let stopped = waiter_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("blocked waiter woken by stop_reads");
    let wake_took = wake_started.elapsed();
    assert!(
        matches!(stopped, Err(ref error) if matches!(error.as_ref(), PortError::ReadAdmission(ReadAdmissionError::Stopped))),
        "{stopped:?}"
    );
    assert!(wake_took < Duration::from_secs(1), "{wake_took:?}");
    assert!(
        matches!(
            stop_rx.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        "stop_reads returned while its readers were held"
    );
    waiter.join().unwrap();
    gate.release();
    stop_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("stop_reads returns after the held readers");
    stopping.join().unwrap();
    for _ in 0..POOL_CAP {
        let _ = held_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("held worker finished after stop");
    }
    for worker in held_workers {
        worker.join().unwrap();
    }
    assert_eq!(store.read_handles(), 0);
    assert!(store.read_work().stopping);
    drop(store);
    f.cleanup();
}

/// #394: a `prefill` that opened a reader concurrently with `stop_reads()`
/// closes it outside the lock instead of keeping it idle.
#[test]
fn prefill_racing_stop_closes_the_reader_without_keeping_it() {
    let f = support::Fixture::new(1, "prefill-stop-race");
    let writer =
        SqliteHandles::open_writable(f.config.clone(), support::BINDING, support::CURSOR).unwrap();
    let config = f.config.clone();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let seen: Arc<Mutex<Vec<Weak<StorageProvider>>>> = Arc::new(Mutex::new(Vec::new()));
    let factory: ReaderFactory = {
        let seen = seen.clone();
        Arc::new(move |_index| {
            let read =
                SqliteHandles::open_read_only(config.clone(), support::BINDING, support::CURSOR)?;
            seen.lock().unwrap().push(Arc::downgrade(&read.storage));
            let reader = StoreReader::new(Storage::new(read.storage)?, Arc::new(read.history));
            entered_tx.send(()).unwrap();
            release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(2))
                .map_err(|_| StorageError::Integrity("bounded prefill wait expired"))?;
            Ok(reader)
        })
    };
    let store = Arc::new(
        Store::with_shared_readers(
            writer.storage,
            Arc::new(writer.history),
            factory,
            0,
            ReservationBlocks::default(),
            4,
        )
        .unwrap(),
    );
    let child_store = store.clone();
    let child = std::thread::spawn(move || child_store.prefill_reader());
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    store.stop_reads();
    release_tx.send(()).unwrap();
    let result = child.join().unwrap();
    assert!(matches!(result, Some(Ok(()))), "{result:?}");
    assert_eq!(store.reuse_work().readers_prefilled, 0);
    assert_eq!(store.read_handles(), 0);
    let work = store.read_work();
    assert_eq!((work.lent, work.quarantined), (0, 0));
    assert!(work.stopping);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].upgrade().is_none(),
        "prefilled reader connection closed"
    );
    drop(store);
    f.cleanup();
}

/// A first demand arriving while `prefill()` is still opening reader #1 joins
/// that in-flight prefill instead of opening a duplicate pooled reader.
#[test]
fn first_demand_joins_in_flight_prefill_without_duplicate_open() {
    let f = support::Fixture::new(1, "prefill-join");
    let writer =
        SqliteHandles::open_writable(f.config.clone(), support::BINDING, support::CURSOR).unwrap();
    let config = f.config.clone();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let opened = Arc::new(AtomicUsize::new(0));
    let factory: ReaderFactory = {
        let opened = opened.clone();
        Arc::new(move |_index| {
            let n = opened.fetch_add(1, Ordering::SeqCst);
            let read =
                SqliteHandles::open_read_only(config.clone(), support::BINDING, support::CURSOR)?;
            let reader = StoreReader::new(Storage::new(read.storage)?, Arc::new(read.history));
            if n == 0 {
                entered_tx.send(()).unwrap();
                release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| StorageError::Integrity("bounded prefill wait expired"))?;
            }
            Ok(reader)
        })
    };
    let store = Arc::new(
        Store::with_shared_readers(
            writer.storage,
            Arc::new(writer.history),
            factory,
            0,
            ReservationBlocks::default(),
            4,
        )
        .unwrap(),
    );
    let workspace = WorkspaceId::from_authority([91; 32]).unwrap();
    store.mount_reader(workspace).unwrap();
    let prefill_store = store.clone();
    let prefill = std::thread::spawn(move || prefill_store.prefill_reader());
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let b_store = store.clone();
    let b = std::thread::spawn(move || pooled_demand(&b_store, workspace, 1));
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(opened.load(Ordering::SeqCst), 1);
    release_tx.send(()).unwrap();
    assert!(matches!(prefill.join().unwrap(), Some(Ok(()))));
    b.join().unwrap().unwrap();
    let reuse = store.reuse_work();
    assert_eq!(opened.load(Ordering::SeqCst), 1);
    assert_eq!(reuse.readers_prefilled, 1);
    assert_eq!(reuse.readers_reused, 1);
    assert_eq!(reuse.readers_opened, 0);
    store.close_reader(workspace).unwrap();
    store.stop_reads();
    drop(store);
    f.cleanup();
}

/// Closing an unrelated workspace at 550 ms wakes the waiting borrower on the
/// shared condvar; the borrower must keep its original 1 s deadline rather than
/// restarting a fresh timeout to ~1.55 s.
#[test]
fn prefill_wait_uses_single_deadline_across_unrelated_wakeups() {
    let f = support::Fixture::new(1, "prefill-single-deadline");
    let writer =
        SqliteHandles::open_writable(f.config.clone(), support::BINDING, support::CURSOR).unwrap();
    let config = f.config.clone();
    let (entered1_tx, entered1_rx) = mpsc::channel();
    let (release1_tx, release1_rx) = mpsc::channel();
    let release1_rx = Mutex::new(release1_rx);
    let (entered2_tx, entered2_rx) = mpsc::channel();
    let opened = Arc::new(AtomicUsize::new(0));
    let factory: ReaderFactory = {
        let opened = opened.clone();
        Arc::new(move |_index| {
            let n = opened.fetch_add(1, Ordering::SeqCst);
            if n != 0 {
                entered2_tx.send(()).unwrap();
            }
            let read =
                SqliteHandles::open_read_only(config.clone(), support::BINDING, support::CURSOR)?;
            let reader = StoreReader::new(Storage::new(read.storage)?, Arc::new(read.history));
            if n == 0 {
                entered1_tx.send(()).unwrap();
                release1_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .map_err(|_| StorageError::Integrity("bounded prefill wait expired"))?;
            }
            Ok(reader)
        })
    };
    let store = Arc::new(
        Store::with_shared_readers(
            writer.storage,
            Arc::new(writer.history),
            factory,
            0,
            ReservationBlocks::default(),
            4,
        )
        .unwrap(),
    );
    let ws_borrower = WorkspaceId::from_authority([94; 32]).unwrap();
    let ws_other = WorkspaceId::from_authority([95; 32]).unwrap();
    store.mount_reader(ws_borrower).unwrap();
    store.mount_reader(ws_other).unwrap();
    let prefill_store = store.clone();
    let prefill = std::thread::spawn(move || prefill_store.prefill_reader());
    entered1_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let started = Instant::now();
    let b_store = store.clone();
    let b = std::thread::spawn(move || pooled_demand(&b_store, ws_borrower, 1));
    std::thread::sleep(Duration::from_millis(550));
    store.close_reader(ws_other).unwrap();
    entered2_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("borrower opens reader #2 once original 1 s deadline expires");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(900) && elapsed < Duration::from_millis(1400),
        "expected reader #2 around 1.0 s under one deadline, got {elapsed:?}"
    );
    b.join().unwrap().unwrap();
    release1_tx.send(()).unwrap();
    assert!(matches!(prefill.join().unwrap(), Some(Ok(()))));
    assert_eq!(opened.load(Ordering::SeqCst), 2);
    store.close_reader(ws_borrower).unwrap();
    store.stop_reads();
    drop(store);
    f.cleanup();
}

/// While `prefill()` is blocked opening reader #1 and borrower #1 joins it, a
/// concurrent borrower #2 opens reader #2 immediately without waiting.
#[test]
fn second_concurrent_demand_opens_second_reader_without_waiting_on_prefill() {
    let f = support::Fixture::new(1, "prefill-second-borrow");
    let writer =
        SqliteHandles::open_writable(f.config.clone(), support::BINDING, support::CURSOR).unwrap();
    let config = f.config.clone();
    let (entered1_tx, entered1_rx) = mpsc::channel();
    let (release1_tx, release1_rx) = mpsc::channel();
    let release1_rx = Mutex::new(release1_rx);
    let (entered2_tx, entered2_rx) = mpsc::channel();
    let opened = Arc::new(AtomicUsize::new(0));
    let factory: ReaderFactory = {
        let opened = opened.clone();
        Arc::new(move |_index| {
            let n = opened.fetch_add(1, Ordering::SeqCst);
            if n != 0 {
                entered2_tx.send(()).unwrap();
            }
            let read =
                SqliteHandles::open_read_only(config.clone(), support::BINDING, support::CURSOR)?;
            let reader = StoreReader::new(Storage::new(read.storage)?, Arc::new(read.history));
            if n == 0 {
                entered1_tx.send(()).unwrap();
                release1_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| StorageError::Integrity("bounded prefill wait expired"))?;
            }
            Ok(reader)
        })
    };
    let store = Arc::new(
        Store::with_shared_readers(
            writer.storage,
            Arc::new(writer.history),
            factory,
            0,
            ReservationBlocks::default(),
            4,
        )
        .unwrap(),
    );
    let workspace = WorkspaceId::from_authority([92; 32]).unwrap();
    store.mount_reader(workspace).unwrap();
    let prefill_store = store.clone();
    let prefill = std::thread::spawn(move || prefill_store.prefill_reader());
    entered1_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let b1_store = store.clone();
    let b1 = std::thread::spawn(move || pooled_demand(&b1_store, workspace, 1));
    std::thread::sleep(Duration::from_millis(30));
    let b2_started = Instant::now();
    let b2_store = store.clone();
    let b2 = std::thread::spawn(move || pooled_demand(&b2_store, workspace, 2));
    entered2_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    b2.join().unwrap().unwrap();
    let b2_elapsed = b2_started.elapsed();
    assert!(
        b2_elapsed < Duration::from_millis(500),
        "expected concurrent demand #2 to open reader #2 immediately, got {b2_elapsed:?}"
    );
    release1_tx.send(()).unwrap();
    assert!(matches!(prefill.join().unwrap(), Some(Ok(()))));
    b1.join().unwrap().unwrap();
    assert!(opened.load(Ordering::SeqCst) >= 2);
    store.close_reader(workspace).unwrap();
    store.stop_reads();
    drop(store);
    f.cleanup();
}

/// A failed `prefill()` wakes a joining borrower immediately so it opens a
/// fresh healthy reader without waiting out the 1 s deadline.
#[test]
fn failed_prefill_wakes_waiter_immediately_to_open_fresh_reader() {
    let f = support::Fixture::new(1, "prefill-fail-wake");
    let writer =
        SqliteHandles::open_writable(f.config.clone(), support::BINDING, support::CURSOR).unwrap();
    let config = f.config.clone();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Mutex::new(release_rx);
    let (entered2_tx, entered2_rx) = mpsc::channel();
    let opened = Arc::new(AtomicUsize::new(0));
    let factory: ReaderFactory = {
        let opened = opened.clone();
        Arc::new(move |_index| {
            let n = opened.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                entered_tx.send(()).unwrap();
                let _ = release_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(2));
                return Err(StorageError::Integrity("injected prefill failure"));
            }
            entered2_tx.send(()).unwrap();
            let read =
                SqliteHandles::open_read_only(config.clone(), support::BINDING, support::CURSOR)?;
            Ok(StoreReader::new(
                Storage::new(read.storage)?,
                Arc::new(read.history),
            ))
        })
    };
    let store = Arc::new(
        Store::with_shared_readers(
            writer.storage,
            Arc::new(writer.history),
            factory,
            0,
            ReservationBlocks::default(),
            4,
        )
        .unwrap(),
    );
    let workspace = WorkspaceId::from_authority([93; 32]).unwrap();
    store.mount_reader(workspace).unwrap();
    let prefill_store = store.clone();
    let prefill = std::thread::spawn(move || prefill_store.prefill_reader());
    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let b_store = store.clone();
    let b = std::thread::spawn(move || pooled_demand(&b_store, workspace, 1));
    std::thread::sleep(Duration::from_millis(30));
    let failed_at = Instant::now();
    release_tx.send(()).unwrap();
    assert!(matches!(prefill.join().unwrap(), Some(Err(_))));
    entered2_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    b.join().unwrap().unwrap();
    let wake = failed_at.elapsed();
    assert!(
        wake < Duration::from_millis(500),
        "expected immediate wake after prefill failure, got {wake:?}"
    );
    let reuse = store.reuse_work();
    assert_eq!(reuse.prefill_failures, 1);
    assert_eq!(reuse.readers_prefilled, 0);
    assert_eq!(reuse.readers_opened, 1);
    store.close_reader(workspace).unwrap();
    store.stop_reads();
    drop(store);
    f.cleanup();
}
