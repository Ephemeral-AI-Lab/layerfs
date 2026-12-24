//! A Workspace reader closed while fetches behind its reads still run
//! (layerfs-project#413). The close waits for the one demand its reader is
//! running and for nothing else, and it stalls no other Workspace: not its
//! reads, mounts or closes. Nor does a fetch of the same file, which each
//! Workspace reads for itself. The slot and the identity stay taken until the
//! reader is closed; a second close, or the Store's stop, returns only then;
//! and a failed reader keeps its cause and its slot. A reader whose demand can
//! be stopped is waited for 2 s only, and a daemon's end closes all its
//! Workspaces at once, so one that waits holds no other. A call's own readers
//! (an export's, layerfs-project#405) take no Workspace's capacity and close
//! with the call. A real SQLite Store, whose Workspace readers hold the
//! demands of the read-ahead threads, and only those, at a gate at the
//! public pack port.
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
    checked_base, BindRequest, BoundWorkspace, PortError, ReadAdmissionError, ReaderFactory, Store,
    StoreReader,
};
use layerfs_store_service::{Owner, OwnerConfig};
use layerfs_vfs::BaseView;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const MIB: usize = 1024 * 1024;
const FILE: usize = 16 * MIB;
/// One kernel read request.
const READ: usize = 128 * 1024;
/// Workspaces the Store mounts at once.
const CAPACITY: usize = 3;
/// Far above what anything here takes, below the gate's own bound.
const WAIT: Duration = Duration::from_secs(10);
const HOLD: Duration = Duration::from_secs(30);

#[derive(Default)]
struct State {
    closed: bool,
    /// Only this reader's calls are held; none: every reader's.
    only: Option<usize>,
    holding: usize,
    /// What a held call answers once the gate opens, instead of its read.
    unknown: bool,
    /// Readers whose connection was ended: their held calls fail.
    stopped: Vec<usize>,
    /// Opens of a Workspace's reader wait, and how many do.
    opens_closed: bool,
    opening: usize,
}
/// Holds each read call the read-ahead threads make while it is closed.
#[derive(Default)]
struct Gate {
    state: Mutex<State>,
    changed: Condvar,
}
impl Gate {
    fn set_closed(&self, closed: bool) {
        self.state.lock().unwrap().closed = closed;
        self.changed.notify_all();
    }
    fn pass(&self, reader: usize) -> Result<(), PersistenceError> {
        let mut state = self.state.lock().unwrap();
        if !state.closed
            || state.only.is_some_and(|only| only != reader)
            || std::thread::current().name() != Some("layerfs-read-ahead")
        {
            return Ok(());
        }
        state.holding += 1;
        self.changed.notify_all();
        let deadline = Instant::now() + HOLD;
        while state.closed && !state.stopped.contains(&reader) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(PersistenceError::Refused {
                    status: "test gate held past its bound".into(),
                });
            }
            state = self.changed.wait_timeout(state, left).unwrap().0;
        }
        state.holding -= 1;
        match state.unknown || state.stopped.contains(&reader) {
            true => Err(PersistenceError::Uncertain),
            false => Ok(()),
        }
    }
    /// A Workspace's reader opens; bounded, as a held call.
    fn open(&self) {
        let mut state = self.state.lock().unwrap();
        state.opening += 1;
        self.changed.notify_all();
        let held = |state: &mut State| state.opens_closed;
        let (mut state, late) = self.changed.wait_timeout_while(state, HOLD, held).unwrap();
        assert!(!late.timed_out());
        state.opening -= 1;
    }
    fn stop(&self, reader: usize) {
        self.state.lock().unwrap().stopped.push(reader);
        self.changed.notify_all();
    }
    fn await_holding(&self) {
        self.await_that(|state| state.holding > 0);
    }
    fn await_that(&self, there: impl Fn(&State) -> bool) {
        let deadline = Instant::now() + WAIT;
        let mut state = self.state.lock().unwrap();
        while !there(&state) {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "nothing reached the gate");
            state = self.changed.wait_timeout(state, left).unwrap().0;
        }
    }
}
struct Gated {
    /// Which of the readers opened this one is.
    reader: usize,
    inner: Arc<dyn PackPersistence>,
    gate: Arc<Gate>,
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
    /// Readers closed; each close takes a while.
    closed: Arc<AtomicUsize>,
    /// Which ones, by the order they were opened in.
    closings: Arc<Mutex<Vec<usize>>>,
    snapshot: BranchSnapshot,
}
/// Three large files, and a Store over them; `shared` keeps closed readers
/// for the next mount, as a PostgreSQL Store does.
fn rig(label: &str, shared: bool) -> Rig {
    rig_of(label, shared, false)
}
/// [`rig`], whose Workspace readers can be stopped and reopen, as a
/// PostgreSQL Store's.
fn rig_of(label: &str, shared: bool, stops: bool) -> Rig {
    let fixture = installed::Fixture::built(label, |source| {
        for n in 0..3 {
            std::fs::write(source.join(format!("f{n}")), noise(n)).unwrap();
        }
        3
    });
    let gate = Arc::new(Gate::default());
    let closed = Arc::new(AtomicUsize::new(0));
    let closings = Arc::new(Mutex::new(Vec::new()));
    let (config, at, count) = (fixture.config.clone(), gate.clone(), closed.clone());
    let which = closings.clone();
    let opened = AtomicUsize::new(0);
    let factory: ReaderFactory = Arc::new(move |index| {
        if index != 0 {
            at.open();
        }
        let read =
            SqliteHandles::open_read_only(config.clone(), installed::BINDING, installed::CURSOR)?;
        let number = opened.fetch_add(1, Ordering::SeqCst);
        let gated = Gated {
            reader: number,
            inner: read.storage,
            gate: at.clone(),
        };
        let (count, which) = (count.clone(), which.clone());
        let mut reader = StoreReader::new(Storage::new(Arc::new(gated))?, Arc::new(read.history));
        if stops {
            let gate = at.clone();
            reader = reader.with_stop(move || gate.stop(number)).reopening();
        }
        Ok(reader.on_close(move || {
            settle();
            which.lock().unwrap().push(number);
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
    let (storage, history) = (writer.storage, Arc::new(writer.history));
    let blocks = ReservationBlocks::default();
    let store = if shared {
        Store::with_shared_readers(storage, history, factory, 64 * MIB, blocks, CAPACITY)
    } else {
        let control = factory(0).unwrap();
        Store::new(
            storage,
            history,
            control,
            factory,
            64 * MIB,
            blocks,
            CAPACITY,
        )
    };
    Rig {
        fixture,
        store: Arc::new(store.unwrap()),
        gate,
        closed,
        closings,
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
    /// Reads `file` on from `offset` until `fetches` fetches behind reads
    /// have started in all; answers where it stopped.
    fn read_until(&self, base: &BaseView, file: u64, mut offset: usize, fetches: u64) -> usize {
        while self.store.cache_work().unwrap().background_read_aheads < fetches {
            assert!(offset < FILE, "no fetch started");
            assert_eq!(
                window(base, file, offset).unwrap(),
                noise_at(file, offset),
                "file {file} at {offset}"
            );
            offset += READ;
        }
        offset
    }
    /// Waits until no fetch holds the Store any more: `others` hold it.
    fn await_fetches(&self, others: usize) {
        let deadline = Instant::now() + WAIT;
        while Arc::strong_count(&self.store) > others {
            assert!(Instant::now() < deadline, "a fetch stayed");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    /// Workspace 1 with one fetch running, held at the gate, and one of
    /// another stream queued behind it on the same reader.
    fn running_and_queued(&self) {
        self.store.mount_reader(ws(1)).unwrap();
        let base = self.view(1);
        let holders = Arc::strong_count(&self.store);
        let first = self.read_until(&base, 0, 0, 1);
        let second = self.read_until(&base, 1, 0, 2);
        // Those two end: what the reads up to the next ones need is cached.
        self.await_fetches(holders);
        self.gate.set_closed(true);
        self.read_until(&base, 0, first, 3);
        self.gate.await_holding();
        self.read_until(&base, 1, second, 4);
        // It has queued before anything closes the reader.
        settle();
    }
    fn close(&self, tag: u8) -> mpsc::Receiver<Result<(), Arc<PortError>>> {
        let store = self.store.clone();
        apart(move || store.close_reader(ws(tag)))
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
/// Long enough for a thread just started to reach its wait.
fn settle() {
    std::thread::sleep(Duration::from_millis(200));
}
fn refused(result: Result<(), Arc<PortError>>, why: ReadAdmissionError) {
    let error = result.unwrap_err();
    assert!(
        matches!(*error, PortError::ReadAdmission(error) if error == why),
        "{error:?}"
    );
}

#[test]
fn a_close_waits_for_its_running_demand_only_and_stalls_no_other_workspace() {
    let rig = rig("reader-close-stall", false);
    rig.store.mount_reader(ws(2)).unwrap();
    rig.running_and_queued();
    let closing = rig.close(1);
    settle();

    // While it waits, another Workspace reads content nothing has cached,
    // and a third is mounted and closed. Workspace 1 keeps its slot and its
    // identity.
    let (store, snapshot) = (rig.store.clone(), rig.snapshot.clone());
    let others = apart(move || {
        let read = window(&view(&store, &snapshot, 2), 2, 0);
        store.mount_reader(ws(3)).unwrap();
        refused(store.mount_reader(ws(4)), ReadAdmissionError::Capacity);
        store.close_reader(ws(3)).unwrap();
        refused(store.mount_reader(ws(1)), ReadAdmissionError::Stopped);
        store.mount_reader(ws(4)).unwrap();
        read
    });
    let read = others
        .recv_timeout(WAIT)
        .expect("another Workspace waits for the one that is closing");
    assert_eq!(read.unwrap(), noise_at(2, 0));
    assert!(closing.try_recv().is_err(), "closed under a running demand");

    // Once that demand ends the close does too, and nothing more is
    // demanded: not by its fetch, nor by the one that was queued.
    let demands = rig.store.work().object_batches;
    rig.gate.set_closed(false);
    closing.recv_timeout(WAIT).unwrap().unwrap();
    rig.await_fetches(1);
    assert_eq!(rig.store.work().object_batches, demands);
    let work = rig.store.cache_work().unwrap();
    assert_eq!(work.background_read_aheads, 4);
    assert_eq!(
        work.read_ahead_failures, 0,
        "a cancelled fetch is no failure"
    );
    rig.store.mount_reader(ws(1)).unwrap();
    rig.end();
}

#[test]
fn a_second_close_waits_for_the_first_and_the_reader_is_kept_once() {
    let rig = rig("reader-close-twice", true);
    rig.running_and_queued();
    let requests = rig.store.read_work().requests;
    let closes = [rig.close(1), rig.close(1)];
    settle();
    assert!(closes.iter().all(|close| close.try_recv().is_err()));
    rig.gate.set_closed(false);
    for close in &closes {
        close.recv_timeout(WAIT).unwrap().unwrap();
    }
    rig.store.close_reader(ws(1)).unwrap();
    rig.await_fetches(1);
    let work = rig.store.read_work();
    assert_eq!((work.readers, work.requests), (0, requests));
    // The one reader is idle and serves the next mount; there is no second.
    let before = rig.store.reuse_work();
    rig.store.mount_reader(ws(1)).unwrap();
    rig.store.mount_reader(ws(2)).unwrap();
    let after = rig.store.reuse_work();
    assert_eq!(after.readers_reused, before.readers_reused + 1);
    assert_eq!(after.readers_opened, before.readers_opened + 1);
    assert_eq!(window(&rig.view(1), 2, 0).unwrap(), noise_at(2, 0));
    rig.end();
}

#[test]
fn a_stop_waits_for_a_close_under_way_and_keeps_no_reader() {
    let rig = rig("reader-close-stop", true);
    rig.running_and_queued();
    let requests = rig.store.read_work().requests;
    let closing = rig.close(1);
    settle();
    let store = rig.store.clone();
    let stopping = apart(move || store.stop_reads());
    settle();
    assert!(closing.try_recv().is_err() && stopping.try_recv().is_err());
    rig.gate.set_closed(false);
    closing.recv_timeout(WAIT).unwrap().unwrap();
    stopping.recv_timeout(WAIT).unwrap();
    rig.await_fetches(1);
    let work = rig.store.read_work();
    assert_eq!((work.readers, work.requests), (0, requests));
    refused(rig.store.mount_reader(ws(1)), ReadAdmissionError::Stopped);
    rig.end();
}

#[test]
fn a_second_close_and_a_stop_return_once_the_reader_is_closed() {
    let rig = rig("reader-close-closed", false);
    rig.running_and_queued();
    // The Store opened its control reader first, Workspace 1's next. The
    // control reader is closed before the gate opens, so a count of closed
    // readers would not tell whose close was answered early.
    let close = || {
        let (store, closings) = (rig.store.clone(), rig.closings.clone());
        apart(move || {
            let result = store.close_reader(ws(1));
            (result, closings.lock().unwrap().contains(&1))
        })
    };
    let closes = [close(), close()];
    settle();
    let (store, closed) = (rig.store.clone(), rig.closed.clone());
    let stopping = apart(move || {
        store.stop_reads();
        closed.load(Ordering::SeqCst)
    });
    settle();
    rig.gate.set_closed(false);
    for close in &closes {
        let (result, closed) = close.recv_timeout(WAIT).unwrap();
        result.unwrap();
        assert!(closed, "answered before its reader was closed");
    }
    // The control reader and Workspace 1's.
    assert_eq!(stopping.recv_timeout(WAIT).unwrap(), 2);
    rig.end();
}

/// A SQLite reader answers a disk read error as an unknown outcome and does
/// not reopen, so one a fetch behind the reads meets ends its Workspace's
/// reader, as one a read meets does; no other Workspace's.
#[test]
fn an_unknown_outcome_behind_the_reads_ends_that_workspaces_reader() {
    let rig = rig("reader-close-unknown", false);
    rig.store.mount_reader(ws(2)).unwrap();
    rig.store.mount_reader(ws(1)).unwrap();
    rig.gate.set_closed(true);
    rig.gate.state.lock().unwrap().unknown = true;
    rig.read_until(&rig.view(1), 0, 0, 1);
    rig.gate.await_holding();
    rig.gate.set_closed(false);
    rig.await_fetches(1);
    assert_eq!(rig.store.cache_work().unwrap().read_ahead_failures, 1);
    let failures = rig.store.reader_failures();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(
        matches!(*failures[0].1, PortError::Storage(ref error) if error.is_unknown_outcome()),
        "{failures:?}"
    );
    // Its next demand and its close answer that first cause; its slot stays.
    let ports = rig.store.ports_for(rig.snapshot.scope, ws(1));
    let absent = ObjectId::for_bytes(b"an object this Store never saved");
    let error = ports.file_lengths(&[absent]).unwrap_err();
    assert!(Arc::ptr_eq(&error, &failures[0].1));
    for _ in 0..2 {
        let error = rig.store.close_reader(ws(1)).unwrap_err();
        assert!(Arc::ptr_eq(&error, &failures[0].1));
    }
    assert_eq!(rig.store.read_work().quarantined, 1);
    assert_eq!(window(&rig.view(2), 2, 0).unwrap(), noise_at(2, 0));
    drop((ports, error, failures));
    rig.end();
}

/// One Workspace's fetch of a file stays on its way, as on a silent
/// connection: another reads the same file, from its start to its end.
#[test]
fn a_workspace_reads_what_another_is_fetching_without_waiting_for_it() {
    let rig = rig("reader-same-file", false);
    rig.store.mount_reader(ws(1)).unwrap();
    rig.store.mount_reader(ws(2)).unwrap();
    // The control reader opened first, then Workspace 1's.
    rig.gate.state.lock().unwrap().only = Some(1);
    rig.gate.set_closed(true);
    let base = rig.view(1);
    let stopped = rig.read_until(&base, 0, 0, 1);
    rig.gate.await_holding();
    let (store, snapshot) = (rig.store.clone(), rig.snapshot.clone());
    apart(move || whole(&view(&store, &snapshot, 2), 0, 0))
        .recv_timeout(WAIT)
        .expect("a Workspace waits for another's fetch");
    assert_eq!(rig.gate.state.lock().unwrap().holding, 1);
    assert!(rig.store.cache_work().unwrap().background_read_aheads > 1);
    rig.gate.set_closed(false);
    whole(&base, 0, stopped);
    drop(base);
    rig.await_fetches(1);
    assert_eq!(rig.store.cache_work().unwrap().read_ahead_failures, 0);
    rig.end();
}

/// Two Workspaces read one file at once and one closes midway: the other
/// reads every byte to the end, and no fetch fails.
#[test]
fn two_workspaces_read_one_file_at_once_and_one_closes_midway() {
    let rig = rig("reader-both-read", false);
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

/// A demand that does not answer, as on a silent connection, holds a close
/// for 2 s; then it ends with its reader, which no later mount is given.
#[test]
fn a_close_ends_a_demand_that_does_not_answer() {
    let rig = rig_of("reader-close-silent", true, true);
    rig.running_and_queued();
    let began = Instant::now();
    let close = rig.close(1);
    close.recv_timeout(WAIT).expect("the close waited").unwrap();
    let took = began.elapsed();
    assert!(took >= Duration::from_secs(2), "{took:?}");
    assert_eq!(rig.closed.load(Ordering::SeqCst), 1);
    rig.await_fetches(1);
    assert!(rig.gate.state.lock().unwrap().closed, "it never answered");
    assert_eq!(rig.store.cache_work().unwrap().read_ahead_failures, 0);
    assert!(rig.store.reader_failures().is_empty());
    let before = rig.store.reuse_work();
    rig.store.mount_reader(ws(1)).unwrap();
    let after = rig.store.reuse_work();
    assert_eq!(after.readers_opened, before.readers_opened + 1);
    // Another close of a reader that answers does not stop it.
    assert_eq!(window(&rig.view(1), 2, 0).unwrap(), noise_at(2, 0));
    rig.store.close_reader(ws(1)).unwrap();
    rig.store.mount_reader(ws(1)).unwrap();
    assert_eq!(
        rig.store.reuse_work().readers_reused,
        after.readers_reused + 1
    );
    rig.end();
}

/// Whichever of several closes ends the reader keeps it: none is lost.
#[test]
fn closes_at_once_never_lose_the_shared_reader() {
    const CLOSES: usize = 6;
    const ROUNDS: u64 = 3000;
    let rig = rig("reader-close-race", true);
    let turn = std::sync::Barrier::new(CLOSES + 1);
    std::thread::scope(|scope| {
        for _ in 0..CLOSES {
            scope.spawn(|| {
                for _ in 0..ROUNDS {
                    turn.wait();
                    rig.store.close_reader(ws(1)).unwrap();
                    turn.wait();
                }
            });
        }
        for _ in 0..ROUNDS {
            rig.store.mount_reader(ws(1)).unwrap();
            turn.wait();
            turn.wait();
        }
    });
    let reuse = rig.store.reuse_work();
    assert_eq!(
        (reuse.readers_opened, reuse.readers_reused),
        (1, ROUNDS - 1)
    );
    assert_eq!(rig.closed.load(Ordering::SeqCst), 0);
    rig.end();
}

#[test]
fn a_mount_that_a_stop_overtakes_closes_its_reader() {
    let rig = rig("reader-stop-mount", false);
    rig.gate.state.lock().unwrap().opens_closed = true;
    let store = rig.store.clone();
    let mounting = apart(move || store.mount_reader(ws(1)));
    rig.gate.await_that(|state| state.opening > 0);
    // It has no reader yet to wait for.
    let store = rig.store.clone();
    apart(move || store.stop_reads())
        .recv_timeout(WAIT)
        .unwrap();
    assert_eq!(rig.closed.load(Ordering::SeqCst), 1, "the control reader");
    assert!(mounting.try_recv().is_err());
    rig.gate.state.lock().unwrap().opens_closed = false;
    rig.gate.changed.notify_all();
    refused(
        mounting.recv_timeout(WAIT).unwrap(),
        ReadAdmissionError::Stopped,
    );
    assert_eq!(rig.closed.load(Ordering::SeqCst), 2);
    assert_eq!(rig.store.read_work().readers, 0);
    rig.end();
}

/// The mounts this Store has admitted and not given back.
fn intents(rig: &Rig) -> i64 {
    let store = rusqlite::Connection::open(&rig.fixture.config.path).unwrap();
    store.busy_timeout(WAIT).unwrap();
    store
        .query_row("SELECT count(*) FROM gc_intent", [], |row| row.get(0))
        .unwrap()
}

/// A daemon that ends: the Workspace closed second waits for a demand that
/// does not answer, and the others are closed and give their mounts back.
#[test]
fn an_end_closes_every_workspace_that_does_not_wait() {
    let rig = rig("reader-close-all", false);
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
    // The control reader opened first, then each Workspace's.
    rig.gate.state.lock().unwrap().only = Some(2);
    rig.gate.set_closed(true);
    rig.read_until(&rig.view(2), 0, 0, 1);
    rig.gate.await_holding();
    let store = rig.store.clone();
    let ending = apart(move || store.close_workspaces(bound));
    let deadline = Instant::now() + WAIT;
    while intents(&rig) > 1 {
        assert!(Instant::now() < deadline, "one close holds the others");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(ending.try_recv().is_err(), "closed under a running demand");
    rig.gate.set_closed(false);
    ending.recv_timeout(WAIT).unwrap();
    assert_eq!(intents(&rig), 0);
    // Only the control reader is left.
    assert_eq!(rig.store.read_work().readers, 1);
    rig.await_fetches(1);
    rig.end();
    owner.stop().unwrap();
}

/// A call that reads on several sessions at once opens readers of its own,
/// an export's (layerfs-project#405): they take no Workspace's capacity, each
/// reads through its own session, and each closes when the call lets it go,
/// kept for no mount.
#[test]
fn a_calls_readers_are_its_own_take_no_slot_and_close_with_the_call() {
    let rig = rig("call-readers", true);
    let store = &rig.store;
    let closed = rig.closed.load(Ordering::SeqCst);
    let calls: Vec<_> = (0..CAPACITY + 2)
        .map(|_| store.call_reader().unwrap())
        .collect();
    assert_eq!(store.read_work().readers, CAPACITY + 2);
    {
        let ports = store.call_ports(&calls[0], rig.snapshot.scope);
        whole(&checked_base(ports.client(), &rig.snapshot).unwrap(), 0, 0);
    }
    for tag in 1..=CAPACITY as u8 {
        store.mount_reader(ws(tag)).unwrap();
    }
    refused(store.mount_reader(ws(9)), ReadAdmissionError::Capacity);
    drop(calls);
    rig.await_fetches(1);
    assert_eq!(rig.closed.load(Ordering::SeqCst), closed + CAPACITY + 2);
    assert_eq!(store.read_work().readers, CAPACITY);
    assert_eq!(store.reuse_work().readers_reused, 0);
    let cap: Vec<_> = (0..layerfs_store_service::workspace::bind::readers::CALL_READERS)
        .map(|_| store.call_reader().unwrap())
        .collect();
    refused(
        store.call_reader().map(|_| ()),
        ReadAdmissionError::Capacity,
    );
    drop(cap);
    rig.await_fetches(1);
    rig.end();
}
