//! A call that panics fences its export alone: it is answered `NFS3ERR_IO`,
//! the export says why ([`Server::fenced`]) and tells its owner once, every
//! later call is answered `NFS3ERR_IO` without an engine request, and another
//! Workspace's export serves on. A shutdown with a deadline returns at it
//! while a call is still running, and a later one finishes.
use crate::client::{Client, MOUNT};
use crate::rig::Rig;
use layerfs_nfs::{ExportConfig, Server};
use layerfs_vfs::ports::mount::{Fence, MountServices, RequestServices, ServiceError};
use std::{
    fs,
    net::TcpListener,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant},
};

const UID: u32 = 501;
const GID: u32 = 20;
const IO: u32 = 5;
/// `SYSTEM_ERR`: what a fenced export answers a call that carries no status.
const SYSTEM_ERR: u32 = 5;

/// The rig's ports, with a request that panics or waits when armed.
struct Faulty {
    inner: Arc<dyn MountServices>,
    requests: AtomicU64,
    panic: AtomicBool,
    /// Told when a request starts waiting, which it does until told back.
    wait: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
}
impl MountServices for Faulty {
    fn request(&self, fence: &Fence) -> Result<Arc<dyn RequestServices>, ServiceError> {
        self.requests.fetch_add(1, Ordering::AcqRel);
        if self.panic.swap(false, Ordering::AcqRel) {
            panic!("injected NFS request panic");
        }
        if let Some((entered, proceed)) = self.wait.lock().unwrap().take() {
            entered.send(()).unwrap();
            let _ = proceed.recv_timeout(Duration::from_secs(10));
        }
        self.inner.request(fence)
    }
}

fn fixture(label: &str) -> (PathBuf, Rig) {
    let base = std::env::temp_dir().join(format!("layerfs-nfs-f{}-{label}", std::process::id()));
    drop(fs::remove_dir_all(&base));
    let tree = base.join("tree");
    fs::create_dir_all(&tree).unwrap();
    fs::write(tree.join("README.md"), b"# fixture\n").unwrap();
    let rig = Rig::new(&tree, &base.join("rig"), Duration::from_secs(30));
    (base, rig)
}
fn faulty(rig: &Rig) -> Arc<Faulty> {
    Arc::new(Faulty {
        inner: Arc::new(layerfs_daemon::Mounted(rig.bound.clone())),
        requests: AtomicU64::new(0),
        panic: AtomicBool::new(false),
        wait: Mutex::new(None),
    })
}
fn start(rig: &Rig, services: Arc<Faulty>, fences: &Arc<AtomicU64>) -> Server {
    let told = fences.clone();
    Server::start(
        TcpListener::bind("127.0.0.1:0").unwrap(),
        services,
        rig.mount,
        ExportConfig {
            on_fence: Some(Arc::new(move || {
                told.fetch_add(1, Ordering::AcqRel);
            })),
            ..ExportConfig::writable("/".into(), UID, GID)
        },
    )
    .unwrap()
}

#[test]
fn a_panicking_call_fences_its_export_and_spares_another_workspace() {
    let (base, rig) = fixture("panic");
    let services = faulty(&rig);
    let fences = Arc::new(AtomicU64::new(0));
    let server = start(&rig, services.clone(), &fences);
    let view = rig.view([93; 32]);
    let neighbour = rig.serve_view(TcpListener::bind("127.0.0.1:0").unwrap(), &view, UID, GID);

    let mut nfs = Client::connect(server.local_addr(), UID, GID);
    let root = nfs.mnt("/");
    nfs.lookup(&root, b"README.md").unwrap();
    assert!(server.fenced().is_none());

    services.panic.store(true, Ordering::Release);
    assert_eq!(nfs.lookup(&root, b"README.md").map(|_| ()), Err(IO));
    let cause = server.fenced().expect("the panic fenced the export");
    assert!(cause.contains("injected NFS request panic"), "{cause}");
    assert_eq!(fences.load(Ordering::Acquire), 1, "the owner is told once");

    // The same connection is still served, fast: no engine request is made.
    let requests = services.requests.load(Ordering::Acquire);
    assert_eq!(nfs.getattr(&root).map(|_| ()), Err(IO));
    assert_eq!(nfs.lookup(&root, b"README.md").map(|_| ()), Err(IO));
    // A new connection is fenced too; a call with no status is SYSTEM_ERR.
    let mut other = Client::connect(server.local_addr(), UID, GID);
    assert_eq!(other.getattr(&root).map(|_| ()), Err(IO));
    assert_eq!(other.call(MOUNT, 1, b"\0\0\0\x01/\0\0\0").0, SYSTEM_ERR);
    assert_eq!(services.requests.load(Ordering::Acquire), requests);
    assert_eq!(fences.load(Ordering::Acquire), 1);

    // Another Workspace's export serves on.
    let mut reader = Client::connect(neighbour.local_addr(), UID, GID);
    let view_root = reader.mnt("/");
    let (handle, _) = reader.lookup(&view_root, b"README.md").unwrap();
    assert_eq!(reader.read_all(&handle, 4096), b"# fixture\n");

    drop((nfs, other, reader));
    neighbour.stop();
    rig.close_view(view);
    let released = server
        .try_shutdown(Duration::from_secs(10))
        .expect("stopped");
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_shutdown_with_a_deadline_returns_at_it_and_a_later_one_finishes() {
    let (base, rig) = fixture("deadline");
    let services = faulty(&rig);
    let server = start(&rig, services.clone(), &Arc::new(AtomicU64::new(0)));
    let mut nfs = Client::connect(server.local_addr(), UID, GID);
    let root = nfs.mnt("/");
    let (entered, waiting) = mpsc::channel();
    let (proceed, release) = mpsc::channel();
    *services.wait.lock().unwrap() = Some((entered, release));
    // The call never gets its reply: the shutdown closes its connection.
    let call = std::thread::spawn(move || {
        drop(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || {
                drop(nfs.lookup(&root, b"README.md"));
            },
        )));
    });
    waiting.recv_timeout(Duration::from_secs(10)).unwrap();

    let started = Instant::now();
    assert!(server.try_shutdown(Duration::from_millis(200)).is_none());
    let spent = started.elapsed();
    assert!(spent < Duration::from_secs(2), "{spent:?}");
    assert!(server.exited() && !server.joined());

    proceed.send(()).unwrap();
    let released = server
        .try_shutdown(Duration::from_secs(10))
        .expect("joined");
    assert!(server.joined());
    // Released once: a later shutdown answers the same holdings.
    assert_eq!(server.try_shutdown(Duration::ZERO), Some(released));
    call.join().unwrap();
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn shutdown_deadline_includes_release_and_concurrent_waiters_share_the_result() {
    let (base, rig) = fixture("release");
    let services = faulty(&rig);
    let server = start(&rig, services.clone(), &Arc::new(AtomicU64::new(0)));
    let mut nfs = Client::connect(server.local_addr(), UID, GID);
    let root = nfs.mnt("/");
    nfs.lookup(&root, b"README.md").unwrap();
    drop(nfs);
    assert!(server.held().lookups > 0);

    // No RPC is outstanding. The next engine request gives a lookup back.
    let (entered, waiting) = mpsc::channel();
    let (proceed, release) = mpsc::channel();
    *services.wait.lock().unwrap() = Some((entered, release));
    let released = std::thread::scope(|scope| {
        let bounded = scope.spawn(|| server.try_shutdown(Duration::from_millis(200)));
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(server.exited() && server.joined());
        assert_eq!(bounded.join().unwrap(), None);
        let (done, replies) = mpsc::channel();
        let wait = || done.send(server.shutdown()).unwrap();
        std::thread::scope(|callers| {
            callers.spawn(wait);
            callers.spawn(wait);
            assert_eq!(
                replies.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            );
            proceed.send(()).unwrap();
            let first = replies.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(first.lookups > 0);
            assert_eq!(replies.recv_timeout(Duration::from_secs(5)).unwrap(), first);
            assert_eq!(server.try_shutdown(Duration::ZERO), Some(first));
            first
        })
    });
    let (_, outstanding) = rig.stop(released);
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn revoked_export_refuses_even_a_cached_commit() {
    let (base, rig) = fixture("revoked");
    let services = faulty(&rig);
    let server = start(&rig, services.clone(), &Arc::new(AtomicU64::new(0)));
    let mut nfs = Client::connect(server.local_addr(), UID, GID);
    let root = nfs.mnt("/");
    let (file, _) = nfs.lookup(&root, b"README.md").unwrap();
    assert_eq!(nfs.read_all(&file, 4096), b"# fixture\n");
    let before = services.requests.load(Ordering::Acquire);
    nfs.commit(&file).unwrap();
    assert_eq!(services.requests.load(Ordering::Acquire), before);
    server.revoke();
    assert_eq!(nfs.commit(&file), Err(IO));
    assert_eq!(services.requests.load(Ordering::Acquire), before);
    drop(nfs);
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn zero_wait_starts_cleanup_without_a_second_shutdown_or_client() {
    let (base, rig) = fixture("zero");
    let server = start(&rig, faulty(&rig), &Arc::new(AtomicU64::new(0)));
    let mut client = Client::connect(server.local_addr(), UID, GID);
    let root = client.mnt("/");
    client.lookup(&root, b"README.md").unwrap();
    let _ = server.try_shutdown(Duration::ZERO);
    let start = Instant::now();
    while !server.joined() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "listener still asleep"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(outstanding, 0);
    fs::remove_dir_all(base).unwrap();
}
