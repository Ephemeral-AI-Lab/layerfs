//! layerfs-project#413 / #394: a Workspace closes while a fetch behind its
//! reads waits on a connection that went silent. A pooled close gives that
//! fetch the same two-second grace as the per-Workspace reader, then stops
//! its connection, the mount is given back, and the other Workspace keeps
//! reading. The proxy holds every later byte of the fetch's connection, as a
//! silent path does.
//!
//! Needs `LAYERFS_TEST_POSTGRES_URL`; NOT_RUN without it.
//!
//! Each test builds a 24 MiB file and waits for a fetch the product starts
//! behind its reads. The target's test threads share the machine's CPUs, so
//! the tests here take turns: a wait observes the product's fetch, not the
//! load of the other tests in the same target. The reads that pass into the
//! fetch they start wait for it, and the proxy holds it, so those reads run
//! on a thread of their own; the test waits at the proxy instead.
use crate::adversary;
use crate::fault_proxy;

use adversary::{Service, TestStore};
use fault_proxy::{Fault, FaultProxy};
use layerfs_content::filesystem::PathName;
use layerfs_store_service::store::{checked_base, BoundWorkspace};
use layerfs_vfs::BaseView;
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const FILE: usize = 24 * 1024 * 1024;
const READ: usize = 128 * 1024;
/// A close waits this long for its silent demand before it stops the reader;
/// a daemon end still closes the other Workspaces concurrently.
const SILENT: Duration = Duration::from_secs(2);
const BOUND: Duration = Duration::from_secs(8);

struct Rig {
    store: TestStore,
    proxy: FaultProxy,
    service: Service,
    bound: Vec<Arc<BoundWorkspace>>,
    bytes: Arc<Vec<u8>>,
    /// Reads that wait for the fetch the proxy holds, run off the test.
    scans: Mutex<Vec<std::thread::JoinHandle<()>>>,
}
fn view(service: &Service, workspace: &BoundWorkspace) -> BaseView {
    let snapshot = workspace.snapshot().unwrap();
    let ports = service
        .service
        .store
        .ports_for(snapshot.scope, workspace.identity());
    checked_base(ports.client(), &snapshot).unwrap()
}
/// One window; a read error (the reader closed) is answered, a wrong byte
/// is not.
fn try_read(base: &BaseView, bytes: &[u8], offset: usize) -> Result<(), ()> {
    let name = PathName::new("big").unwrap();
    let serial = base
        .child(base.root().root_inode().serial(), &name)
        .map_err(|_| ())?
        .serial;
    let mut out = Vec::new();
    let plan = base
        .plan_read(serial, offset as u64, READ as u32)
        .map_err(|_| ())?;
    plan.emit(&mut out).map_err(|_| ())?;
    assert!(out == bytes[offset..offset + READ], "at {offset}");
    Ok(())
}
fn read(base: &BaseView, bytes: &[u8], offset: usize) {
    try_read(base, bytes, offset).unwrap();
}
/// `count` Workspaces; a fetch behind the first one's reads is held.
fn rig(label: &str, count: usize) -> Option<Rig> {
    let bytes = Arc::new(adversary::random_bytes(413, FILE));
    let store = TestStore::postgres(label, &[("/big", bytes.as_slice())])?;
    let branch = store.fork("lane");
    let (proxy, proxied) = FaultProxy::start(&store.postgres.as_ref().unwrap().0);
    let service = Service::open(&store, store.selection_via(&proxied));
    let bound: Vec<_> = (0..count).map(|_| Arc::new(service.bind(branch))).collect();
    let fetches = || {
        service
            .service
            .store
            .cache_work()
            .unwrap()
            .background_read_aheads
    };
    let holders = Arc::strong_count(&service.service.store);
    let base = view(&service, &bound[0]);
    // The stream's first read starts the stream and no fetch; the next read
    // continues it and starts the first fetch. Wait for that fetch to end
    // before arming the proxy and starting the one it holds.
    read(&base, bytes.as_slice(), 0);
    read(&base, bytes.as_slice(), READ);
    assert!(adversary::wait_until(BOUND, || fetches() >= 1));
    // Once it ended, what the reads up to the next fetch need is cached, so
    // that fetch sends the next request of any connection.
    assert!(adversary::wait_until(BOUND, || {
        Arc::strong_count(&service.service.store) <= holders + 1
    }));
    proxy.arm(Some((0, Fault::Pause)));
    // The next fetch starts behind reads of what the first fetched. Those
    // reads pass into the fetch they start and wait for it, and the proxy
    // holds that fetch, so they run on a thread of their own; the test waits
    // at the proxy instead.
    let scan_base = base.clone();
    let scan_bytes = bytes.clone();
    let scan_store = service.service.store.clone();
    let scan = std::thread::spawn(move || {
        let mut offset = 2 * READ;
        while scan_store
            .cache_work()
            .map(|work| work.background_read_aheads < 2)
            .unwrap_or(false)
        {
            if offset >= FILE {
                return;
            }
            if try_read(&scan_base, scan_bytes.as_slice(), offset).is_err() {
                return;
            }
            offset += READ;
        }
    });
    assert!(
        adversary::wait_until(BOUND, || fetches() >= 2),
        "the next fetch did not start"
    );
    assert!(proxy.wait_fired(BOUND), "no fetch was held");
    drop(base);
    Some(Rig {
        store,
        proxy,
        service,
        bound,
        bytes,
        scans: Mutex::new(vec![scan]),
    })
}
impl Rig {
    fn intents(&self) -> i64 {
        let mut admin = self.store.admin();
        let row = admin
            .query_one("SELECT count(*) FROM gc_intent", &[])
            .unwrap();
        row.get(0)
    }
    fn end(self) {
        self.proxy.disarm();
        for scan in self
            .scans
            .into_inner()
            .unwrap_or_else(|poison| poison.into_inner())
        {
            let _ = scan.join();
        }
        drop(self.bound);
        self.service.stop();
    }
}
fn apart<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static) -> mpsc::Receiver<T> {
    let (sent, received) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = sent.send(run());
    });
    received
}

/// The tests' turn, one at a time.
static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[test]
fn a_workspace_closes_while_its_connection_is_silent() {
    let _turn = serial();
    let Some(mut rig) = rig("silent_close", 2) else {
        return;
    };
    let failures = rig.service.service.store.reader_failures().len();
    let silent = rig.bound.remove(0);
    let began = Instant::now();
    let closing = apart(move || silent.close().map_err(|error| format!("{error:?}")));
    // Meanwhile the other reads the whole file.
    let base = view(&rig.service, &rig.bound[0]);
    for offset in (0..FILE).step_by(READ) {
        read(&base, rig.bytes.as_slice(), offset);
    }
    drop(base);
    closing
        .recv_timeout(BOUND)
        .expect("the close returns")
        .unwrap();
    let took = began.elapsed();
    assert!(
        took >= SILENT,
        "a pooled close returned without ending the silent fetch: {took:?}"
    );
    assert_eq!(rig.intents(), 1);
    assert!(
        rig.service.service.store.reader_failures().len() >= failures,
        "the stopped fetch lost its cause"
    );
    let other = rig.bound.remove(0);
    other.close().unwrap();
    assert_eq!(rig.intents(), 0);
    drop(other);
    rig.end();
}

#[test]
fn an_end_closes_every_workspace_while_one_connection_is_silent() {
    let _turn = serial();
    let Some(mut rig) = rig("silent_end", 4) else {
        return;
    };
    let (store, bound) = (
        rig.service.service.store.clone(),
        std::mem::take(&mut rig.bound),
    );
    let began = Instant::now();
    let ending = apart(move || store.close_workspaces(bound));
    while rig.intents() > 1 {
        assert!(began.elapsed() < SILENT, "one close holds the others");
        std::thread::sleep(Duration::from_millis(5));
    }
    ending.recv_timeout(BOUND).expect("the end waits");
    assert!(
        began.elapsed() >= SILENT,
        "the end returned without stopping the silent fetch"
    );
    assert_eq!(rig.intents(), 0);
    rig.end();
}

#[test]
fn stop_reads_ends_a_silent_fetch() {
    let Some(mut rig) = rig("silent_stop", 1) else {
        return;
    };
    let began = Instant::now();
    rig.service.service.store.stop_reads();
    assert!(
        began.elapsed() >= SILENT,
        "stop_reads returned without ending the silent fetch"
    );
    assert!(adversary::wait_until(BOUND, || {
        rig.service.service.store.read_work().lent == 0
    }));
    assert!(rig.service.service.store.read_work().stopping);
    let bound = rig.bound.remove(0);
    bound.close().unwrap();
    rig.end();
}
