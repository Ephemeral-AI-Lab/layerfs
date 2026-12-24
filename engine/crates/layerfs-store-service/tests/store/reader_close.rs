//! Pooled readers and Workspace close (layerfs-project#394, with #413's
//! read-ahead behind reads). A Workspace close clears its mount's closing
//! token and returns without waiting for a demand already running on a
//! borrowed reader; another Workspace keeps reading. A read-ahead unknown
//! outcome closes its pooled connection and keeps the cause. A daemon end
//! closes every Workspace and releases its mount intents.
//!
//! Each test waits on read-ahead threads it wakes. The target's test threads
//! share the machine's CPUs, so the tests take turns, and a fetch is started
//! from a fresh stream by two reads and waited for before anything reads on:
//! no read runs into the fetch its gate holds.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use crate::installed;
use layerfs_content::filesystem::PathName;
use layerfs_content::{ContentResult, ObjectId};
use layerfs_history::{BranchSnapshot, HistoryCatalog, WorkspaceId};
use layerfs_persistence::SqliteHandles;
use layerfs_storage::location::{InodeValueRow, LocatedObject, SignatureRow};
use layerfs_storage::port::{
    AcquiredPackRead, PackPersistence, PackReadPlan, PersistedPack, PersistedPackRead,
    PersistenceError, Publication, Published, Reserve, Reserved,
};
use layerfs_storage::{ReservationBlocks, Storage, StoragePolicy};
use layerfs_store_service::store::{
    checked_base, BindRequest, BoundWorkspace, PortError, ReaderFactory, Store, StoreReader,
};
use layerfs_store_service::{Owner, OwnerConfig};
use layerfs_vfs::BaseView;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const MIB: usize = 1024 * 1024;
const FILE: usize = 16 * MIB;
/// One kernel read request.
const READ: usize = 128 * 1024;
/// Workspaces the Store mounts at once.
const CAPACITY: usize = 3;
/// Far above what anything here takes, below the gate's own bound.
const WAIT: Duration = Duration::from_secs(10);
/// What a read-ahead call waits at the gate before it gives up.
const HOLD: Duration = Duration::from_secs(30);

#[derive(Default)]
struct GateState {
    closed: bool,
    holding: usize,
    unknown: bool,
    /// The reader whose fetch is held first; fetches on other readers pass.
    only: Option<usize>,
}
/// Holds each read-ahead call while it is closed.
#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}
impl Gate {
    fn set_closed(&self, closed: bool) {
        self.state.lock().unwrap().closed = closed;
        self.changed.notify_all();
    }
    fn pass(&self, reader: usize) -> Result<(), PersistenceError> {
        let mut state = self.state.lock().unwrap();
        if !state.closed || std::thread::current().name() != Some("layerfs-read-ahead") {
            return Ok(());
        }
        match state.only {
            Some(only) if only != reader => return Ok(()),
            Some(_) => {}
            None => state.only = Some(reader),
        }
        state.holding += 1;
        self.changed.notify_all();
        let deadline = Instant::now() + HOLD;
        while state.closed {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(PersistenceError::Refused {
                    status: "test gate held past its bound".into(),
                });
            }
            state = self.changed.wait_timeout(state, left).unwrap().0;
        }
        state.holding -= 1;
        match state.unknown {
            true => Err(PersistenceError::Uncertain),
            false => Ok(()),
        }
    }
    fn await_holding(&self) {
        let deadline = Instant::now() + WAIT;
        let mut state = self.state.lock().unwrap();
        while state.holding == 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "nothing reached the gate");
            state = self.changed.wait_timeout(state, left).unwrap().0;
        }
    }
    fn holding(&self) -> usize {
        self.state.lock().unwrap().holding
    }
}
struct Gated {
    inner: Arc<dyn PackPersistence>,
    gate: Arc<Gate>,
    reader: usize,
}
type Answer<T> = Result<T, PersistenceError>;
impl PackPersistence for Gated {
    fn policy(&self) -> Answer<StoragePolicy> {
        self.inner.policy()
    }
    fn locate(&self, ids: &[ObjectId], out: &mut Vec<LocatedObject>) -> Answer<()> {
        self.gate.pass(self.reader)?;
        self.inner.locate(ids, out)
    }
    fn read_packs(&self, ids: &[i64], out: &mut Vec<PersistedPack>) -> Answer<()> {
        self.gate.pass(self.reader)?;
        self.inner.read_packs(ids, out)
    }
    fn read_pack_selection(
        &self,
        id: i64,
        plan: &mut dyn PackReadPlan,
    ) -> Answer<PersistedPackRead> {
        self.gate.pass(self.reader)?;
        self.inner.read_pack_selection(id, plan)
    }
    fn read_scoped_pack(&self, id: i64, plan: &mut dyn PackReadPlan) -> Answer<AcquiredPackRead> {
        self.gate.pass(self.reader)?;
        self.inner.read_scoped_pack(id, plan)
    }
    fn inode_values(&self, ordinals: &[u32], out: &mut Vec<InodeValueRow>) -> Answer<()> {
        self.gate.pass(self.reader)?;
        self.inner.inode_values(ordinals, out)
    }
    fn signatures(&self, out: &mut Vec<SignatureRow>) -> Answer<()> {
        self.inner.signatures(out)
    }
    fn reserve(&self, request: Reserve) -> Answer<Reserved> {
        self.inner.reserve(request)
    }
    fn publish(&self, batch: &Publication) -> Answer<Published> {
        self.inner.publish(batch)
    }
}

/// The bytes of `f<file>`, which repeat in no other file.
fn noise(file: u64) -> Vec<u8> {
    let mut state = (file + 2).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (0..FILE)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}
fn ws(tag: u8) -> WorkspaceId {
    WorkspaceId::from_authority([tag; 32]).unwrap()
}

struct Rig {
    fixture: installed::Fixture,
    store: Arc<Store>,
    gate: Arc<Gate>,
    /// Readers whose connection was closed.
    closed: Arc<AtomicUsize>,
    snapshot: BranchSnapshot,
}
fn rig(label: &str) -> Rig {
    let fixture = installed::Fixture::built(label, |source| {
        for n in 0..3 {
            std::fs::write(source.join(format!("f{n}")), noise(n)).unwrap();
        }
        3
    });
    let gate = Arc::new(Gate::default());
    let closed = Arc::new(AtomicUsize::new(0));
    let config = fixture.config.clone();
    let at = gate.clone();
    let count = closed.clone();
    let factory: ReaderFactory = Arc::new(move |index| {
        let read =
            SqliteHandles::open_read_only(config.clone(), installed::BINDING, installed::CURSOR)?;
        let gated = Gated {
            inner: read.storage,
            gate: at.clone(),
            reader: index,
        };
        let reader = StoreReader::new(Storage::new(Arc::new(gated))?, Arc::new(read.history));
        let count = count.clone();
        Ok(reader.on_close(move || {
            count.fetch_add(1, Ordering::SeqCst);
        }))
    });
    let writer = SqliteHandles::open_writable(
        fixture.config.clone(),
        installed::BINDING,
        installed::CURSOR,
    )
    .unwrap();
    let snapshot = writer
        .history
        .branch_snapshot(fixture.branch)
        .unwrap()
        .unwrap();
    let control = factory(0).unwrap();
    let store = Store::new(
        writer.storage,
        Arc::new(writer.history),
        control,
        factory,
        64 * MIB,
        ReservationBlocks::default(),
        CAPACITY,
    )
    .unwrap();
    Rig {
        fixture,
        store: Arc::new(store),
        gate,
        closed,
        snapshot,
    }
}
fn view(store: &Arc<Store>, snapshot: &BranchSnapshot, tag: u8) -> BaseView {
    let ports = store.ports_for(snapshot.scope, ws(tag));
    checked_base(ports.client(), snapshot).unwrap()
}
impl Rig {
    fn view(&self, tag: u8) -> BaseView {
        view(&self.store, &self.snapshot, tag)
    }
    /// Reads a fresh stream of `file` through its first fetch behind the
    /// reads: the first read starts the stream and no fetch; the second
    /// continues it and starts the fetch, whose range begins past what that
    /// read fetched inline. The fetch is waited for in all (the `fetches`
    /// count includes it) before returning; no read goes into its range,
    /// which while the gate holds it would wait for the fetch and outlast
    /// the test. Answers the offset after the second read.
    fn trigger(&self, base: &BaseView, file: u64, fetches: u64) -> usize {
        for offset in [0, READ] {
            assert_eq!(
                window(base, file, offset).unwrap(),
                noise_at(file, offset),
                "file {file} at {offset}"
            );
        }
        let deadline = Instant::now() + WAIT;
        while self.store.cache_work().unwrap().background_read_aheads < fetches {
            assert!(Instant::now() < deadline, "no fetch started");
            std::thread::sleep(Duration::from_millis(1));
        }
        2 * READ
    }
    /// Waits until no fetch holds the Store any more: `others` hold it.
    fn await_fetches(&self, others: usize) {
        let deadline = Instant::now() + WAIT;
        while Arc::strong_count(&self.store) > others {
            assert!(Instant::now() < deadline, "a fetch stayed");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    fn end(self) {
        self.store.stop_reads();
        drop(self.store);
        self.fixture.cleanup();
    }
}
fn noise_at(file: u64, offset: usize) -> Vec<u8> {
    static FILES: std::sync::OnceLock<Vec<Vec<u8>>> = std::sync::OnceLock::new();
    FILES.get_or_init(|| (0..3).map(noise).collect())[file as usize][offset..offset + READ].to_vec()
}
fn window(base: &BaseView, file: u64, offset: usize) -> ContentResult<Vec<u8>> {
    let name = PathName::new(&format!("f{file}")).unwrap();
    let serial = base.child(base.root().root_inode().serial(), &name)?.serial;
    let mut out = Vec::new();
    base.plan_read(serial, offset as u64, READ as u32)?
        .emit(&mut out)?;
    Ok(out)
}
/// Reads `file` from `offset` to its end.
fn whole(base: &BaseView, file: u64, offset: usize) {
    for offset in (offset..FILE).step_by(READ) {
        assert_eq!(
            window(base, file, offset).unwrap(),
            noise_at(file, offset),
            "file {file} at {offset}"
        );
    }
}
fn apart<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
    let (sent, received) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sent.send(run());
    });
    received
}
/// The mounts this Store has admitted and not given back.
fn intents(rig: &Rig) -> i64 {
    let store = rusqlite::Connection::open(&rig.fixture.config.path).unwrap();
    store.busy_timeout(WAIT).unwrap();
    store
        .query_row("SELECT count(*) FROM gc_intent", [], |row| row.get(0))
        .unwrap()
}

/// The tests' turn, one at a time: each waits on read-ahead threads, and
/// the target's test threads share the machine's CPUs.
static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// A close waits for the demand its mount borrowed before it closes its
/// reader, and it does not hold another Workspace's reads or close. A
/// PostgreSQL reader's close grace and connection-ending stop are covered by
/// `reader_silent` (layerfs-project#413).
#[test]
fn a_close_waits_for_its_held_read_ahead_fetch_and_another_workspace_reads() {
    let _turn = serial();
    let rig = rig("reader-close-nostall");
    rig.store.mount_reader(ws(1)).unwrap();
    rig.store.mount_reader(ws(2)).unwrap();
    let base = rig.view(1);
    let other = rig.view(2);
    let holders = Arc::strong_count(&rig.store);
    rig.gate.set_closed(true);
    rig.trigger(&base, 0, 1);
    rig.gate.await_holding();
    let store = rig.store.clone();
    let closing = apart(move || store.close_reader(ws(1)));
    assert!(
        matches!(
            closing.recv_timeout(Duration::from_millis(200)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        "a close returned while its fetch was held"
    );
    assert_eq!(window(&other, 2, 0).unwrap(), noise_at(2, 0));
    rig.gate.set_closed(false);
    closing
        .recv_timeout(WAIT)
        .expect("a close returns after its held fetch")
        .unwrap();
    rig.await_fetches(holders);
    assert_eq!(rig.store.cache_work().unwrap().read_ahead_failures, 0);
    rig.store.close_reader(ws(2)).unwrap();
    drop((base, other));
    rig.end();
}

#[test]
fn an_unknown_outcome_behind_the_reads_closes_its_connection_and_keeps_its_cause() {
    let _turn = serial();
    let rig = rig("reader-close-unknown");
    rig.store.mount_reader(ws(2)).unwrap();
    rig.store.mount_reader(ws(1)).unwrap();
    let base = rig.view(1);
    let other = rig.view(2);
    let holders = Arc::strong_count(&rig.store);
    rig.gate.state.lock().unwrap().unknown = true;
    rig.gate.set_closed(true);
    rig.trigger(&base, 0, 1);
    rig.gate.await_holding();
    rig.gate.set_closed(false);
    rig.await_fetches(holders);
    assert_eq!(rig.store.cache_work().unwrap().read_ahead_failures, 1);
    let failures = rig.store.reader_failures();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        matches!(*failures[0].1, PortError::Storage(ref error) if error.is_unknown_outcome()),
        "{failures:?}"
    );
    let work = rig.store.read_work();
    assert_eq!((work.lent, work.quarantined), (0, 1), "{work:?}");
    assert_eq!(
        rig.closed.load(Ordering::SeqCst),
        1,
        "the quarantined connection was closed"
    );
    // A healthy sibling still reads, and the failed Workspace's mount token
    // gets a fresh reader for its next demand.
    assert_eq!(window(&other, 2, 0).unwrap(), noise_at(2, 0));
    assert_eq!(window(&base, 2, 0).unwrap(), noise_at(2, 0));
    rig.store.close_reader(ws(1)).unwrap();
    rig.store.close_reader(ws(2)).unwrap();
    drop((base, other));
    rig.end();
}

#[test]
fn a_workspace_reads_what_another_is_fetching_without_waiting_for_it() {
    let _turn = serial();
    let rig = rig("reader-same-file");
    rig.store.mount_reader(ws(1)).unwrap();
    rig.store.mount_reader(ws(2)).unwrap();
    rig.gate.set_closed(true);
    let base = rig.view(1);
    let holders = Arc::strong_count(&rig.store);
    let stopped = rig.trigger(&base, 0, 1);
    rig.gate.await_holding();
    let (store, snapshot) = (rig.store.clone(), rig.snapshot.clone());
    apart(move || whole(&view(&store, &snapshot, 2), 0, 0))
        .recv_timeout(WAIT)
        .expect("a Workspace waits for another's fetch");
    assert!(rig.gate.holding() >= 1);
    rig.gate.set_closed(false);
    whole(&base, 0, stopped);
    rig.await_fetches(holders);
    assert_eq!(rig.store.cache_work().unwrap().read_ahead_failures, 0);
    drop(base);
    rig.end();
}

#[test]
fn two_workspaces_read_one_file_at_once_and_one_closes_midway() {
    let _turn = serial();
    let rig = rig("reader-both-read");
    rig.store.mount_reader(ws(2)).unwrap();
    for file in 0..3 {
        rig.store.mount_reader(ws(1)).unwrap();
        let start = Arc::new(std::sync::Barrier::new(2));
        let (store, snapshot, at) = (rig.store.clone(), rig.snapshot.clone(), start.clone());
        let half = apart(move || {
            let base = view(&store, &snapshot, 1);
            at.wait();
            for offset in (0..FILE / 2).step_by(READ) {
                assert_eq!(window(&base, file, offset).unwrap(), noise_at(file, offset));
            }
            store.close_reader(ws(1))
        });
        let (store, snapshot) = (rig.store.clone(), rig.snapshot.clone());
        let all = apart(move || {
            let base = view(&store, &snapshot, 2);
            start.wait();
            whole(&base, file, 0);
        });
        half.recv_timeout(WAIT).unwrap().unwrap();
        all.recv_timeout(WAIT).unwrap();
    }
    rig.await_fetches(1);
    let work = rig.store.cache_work().unwrap();
    assert!(work.background_read_aheads > 3, "{work:?}");
    assert_eq!(work.read_ahead_failures, 0);
    assert!(rig.store.reader_failures().is_empty());
    rig.end();
}

/// Three mounts end at once; the one with a held fetch waits for it, while
/// the other two release their mount intents without waiting for it.
#[test]
fn an_end_closes_workspaces_and_waits_for_a_held_fetch() {
    let _turn = serial();
    let rig = rig("reader-close-all");
    let overlay = rig.fixture.directory.join("overlay");
    std::fs::create_dir(&overlay).unwrap();
    let owner = Owner::start(
        &overlay.join("overlay.sqlite"),
        layerfs_overlay::ProfileConfig::default(),
        OwnerConfig::default(),
    )
    .unwrap();
    let bound: Vec<Arc<BoundWorkspace>> = (1..=3)
        .map(|tag| {
            let request = BindRequest {
                branch: rig.fixture.branch,
                workspace: ws(tag),
            };
            let bound = rig.store.bind(owner.client(), request).unwrap();
            Arc::new(bound.workspace)
        })
        .collect();
    assert_eq!(intents(&rig), 3);
    rig.gate.set_closed(true);
    let base = rig.view(2);
    rig.trigger(&base, 0, 1);
    rig.gate.await_holding();
    let store = rig.store.clone();
    let ending = apart(move || store.close_workspaces(bound));
    let deadline = Instant::now() + WAIT;
    while intents(&rig) > 1 {
        assert!(Instant::now() < deadline, "the other closes were held");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        matches!(
            ending.recv_timeout(Duration::from_millis(200)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ),
        "an end returned while its held fetch was waiting"
    );
    rig.gate.set_closed(false);
    ending
        .recv_timeout(WAIT)
        .expect("an end waits for a held fetch");
    assert_eq!(intents(&rig), 0);
    drop(base);
    let deadline = Instant::now() + WAIT;
    while rig.store.read_work().lent > 0 {
        assert!(Instant::now() < deadline, "a held fetch stayed");
        std::thread::sleep(Duration::from_millis(2));
    }
    rig.end();
    owner.stop().unwrap();
}
