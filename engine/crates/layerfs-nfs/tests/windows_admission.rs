//! Exercise a real Windows UNC seal with a registration in progress.
//! A separate test binary keeps the allocation gate out of other tests.
#![cfg(windows)]

#[allow(dead_code)]
#[path = "support/client.rs"]
mod client;

use layerfs_nfs::{ExportConfig, Server};
use layerfs_overlay::{Overlay, ProfileConfig};
use layerfs_vfs::ports::mount::{Fence, MountServices, RequestServices, ServiceError};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    fs, io,
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicU8, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

const OFF: u8 = 0;
const ARMED: u8 = 1;
const HELD: u8 = 2;
static GATE: AtomicU8 = AtomicU8::new(OFF);

#[global_allocator]
static ALLOCATOR: Admission = Admission;

struct Admission;

// SAFETY: pass every allocation and deallocation to System with the same
// layout and pointer. The one pause uses only atomics and a CPU hint.
// No allocation, lock, callback, formatting or unwinding in that pause.
unsafe impl GlobalAlloc for Admission {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // Connection::start builds this thread name while holding the
        // table. If that allocation changes, fail the test at setup.
        if layout.size() == b"layerfs-nfs-connection".len()
            && layout.align() == 1
            && GATE
                .compare_exchange(ARMED, HELD, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            // The independent five-second timer releases even a stuck
            // seal. Never make allocator progress depend on its thread.
            for _ in 0..u32::MAX {
                if GATE.load(Ordering::Acquire) != HELD {
                    break;
                }
                std::hint::spin_loop();
            }
            GATE.store(OFF, Ordering::Release);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe { System.dealloc(p, layout) }
    }
}

struct NoRequests;

impl MountServices for NoRequests {
    fn request(&self, _: &Fence) -> Result<Arc<dyn RequestServices>, ServiceError> {
        Err(io::Error::other("unexpected filesystem request").into())
    }
}

#[test]
fn unc_seal_refuses_stalled_worker_registration() {
    let dir = std::env::temp_dir().join(format!("nfs-export-register-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let path = dir.join("overlay.sqlite");
    let db = Overlay::create(&path, ProfileConfig::default()).unwrap();
    db.open_workspace([23; 32]).unwrap();
    let mount = db.create_kernel_mount_named(73, false).unwrap();
    let mut cfg = ExportConfig::writable("/work".to_owned(), 501, 20);
    cfg.windows_client = true;
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let mut server = Server::start_windows_unc(listener, Arc::new(NoRequests), mount, cfg).unwrap();
    let mut peer = client::Client::connect(address, 501, 20);
    let root = peer.mnt("/work");
    assert!(!root.is_empty());
    assert_eq!(peer.call(client::MOUNT, 0, &[]), (0, Vec::new()));
    assert!(server.mount_replied());

    // Even if the old seal blocks, release registration after five seconds.
    // A panic in this test drops the sender, which also releases the gate.
    let (release, stop) = mpsc::sync_channel(1);
    let rescue = thread::spawn(move || {
        let _ = stop.recv_timeout(Duration::from_secs(5));
        GATE.store(OFF, Ordering::Release);
    });
    GATE.store(ARMED, Ordering::Release);
    let incoming = TcpStream::connect_timeout(&address, Duration::from_secs(1)).unwrap();
    let wait = Instant::now();
    while GATE.load(Ordering::Acquire) == ARMED && wait.elapsed() < Duration::from_secs(1) {
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        GATE.load(Ordering::Acquire),
        HELD,
        "registration did not pause"
    );
    let start = Instant::now();
    let result = server.seal_unc();
    let elapsed = start.elapsed();
    let before_wake = GATE.swap(OFF, Ordering::AcqRel) == HELD;
    let _ = release.try_send(());
    rescue.join().unwrap();
    if result.is_err() {
        assert!(server.serving());
        assert_eq!(peer.mnt("/work"), root);
    }
    drop((incoming, peer));
    assert_eq!(server.shutdown().retained, 0);
    assert!(server.joined());
    assert_eq!(db.retained_kernel_mount().unwrap(), Some(mount));
    db.revoke_kernel_mount(mount).unwrap();
    db.close().unwrap();
    db.close_database().unwrap();
    fs::remove_file(path).unwrap();
    fs::remove_dir(dir).unwrap();

    assert!(
        before_wake,
        "seal waited for registration: {elapsed:?} {result:?}"
    );
    let refused = result.unwrap_err();
    eprintln!(
        "UNC seal refused with {:?} after {elapsed:?} before registration resumed",
        refused.kind()
    );
    assert_eq!(refused.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(refused.to_string(), "NFS release deadline elapsed");
    assert!(
        (Duration::from_secs(2)..Duration::from_secs(3)).contains(&elapsed),
        "expected a two-second refusal, took {elapsed:?}"
    );
}
