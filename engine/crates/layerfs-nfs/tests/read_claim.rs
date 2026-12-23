//! NFS cache retirement must preserve in-flight data visits.
#[allow(dead_code)]
#[path = "support/client.rs"]
mod client;
#[allow(dead_code)]
#[path = "support/rig.rs"]
mod rig;
#[allow(dead_code)]
#[path = "support/spy.rs"]
mod spy;

use client::Client;
use std::{
    fs,
    net::TcpListener,
    sync::{mpsc, Arc},
    thread,
    time::{Duration, Instant},
};

const UID: u32 = 501;
const GID: u32 = 20;
const DEADLINE: Duration = Duration::from_secs(5);

struct Fixture {
    path: std::path::PathBuf,
    rig: rig::Rig,
    watch: Arc<spy::Watch>,
    server: layerfs_nfs::Server,
    writer: Client,
    root: Vec<u8>,
    handle: Vec<u8>,
}

impl Fixture {
    fn new(case: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "layerfs-nfs-read-claim-{}-{case}",
            std::process::id()
        ));
        let source = path.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("file"), b"abc").unwrap();
        let rig = rig::Rig::new(&source, &path.join("work"), Duration::from_secs(30));
        let watch = Arc::new(spy::Watch::default());
        let services = Arc::new(spy::Spy {
            inner: Arc::new(layerfs_daemon::Mounted(rig.bound.clone())),
            watch: watch.clone(),
        });
        let server = rig.export_services(
            TcpListener::bind("127.0.0.1:0").unwrap(),
            services,
            UID,
            GID,
            false,
        );
        let mut writer = Client::connect(server.local_addr(), UID, GID);
        writer.wire = Some(watch.wire.clone());
        let root = writer.mnt("/");
        let (handle, _) = writer.lookup(&root, b"file").unwrap();
        Self {
            path,
            rig,
            watch,
            server,
            writer,
            root,
            handle,
        }
    }
    fn finish(self) {
        drop(self.writer);
        let (_, held) = self.rig.stop(self.server.stop());
        assert_eq!(held, 0);
        fs::remove_dir_all(self.path).unwrap();
    }
}

fn pending_read(commit: bool) {
    let mut fixture = Fixture::new(if commit { "drain" } else { "upgrade" });
    let Fixture {
        watch,
        server,
        writer,
        handle,
        ..
    } = &mut fixture;
    let address = server.local_addr();
    let (entered, selected) = mpsc::channel();
    let (resume, proceed) = mpsc::channel();
    *watch.pause_read.lock().unwrap() = Some(spy::PauseRead { entered, proceed });
    let reader = thread::spawn({
        let handle = handle.to_vec();
        move || Client::connect(address, UID, GID).read(&handle, 0, 3)
    });
    let descriptor = selected.recv_timeout(DEADLINE).unwrap();
    let answer = if commit {
        thread::scope(|scope| {
            let drain = scope.spawn(|| server.close_files());
            let until = Instant::now() + DEADLINE;
            while server.held().files != 0 && Instant::now() < until {
                thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(
                server.held().files,
                0,
                "retire stopped offering the descriptor"
            );
            assert!(
                !watch.file_closes.lock().unwrap().contains(&descriptor),
                "Commit closed the descriptor while READ was paused"
            );
            resume.send(()).unwrap();
            let answer = reader.join().unwrap().unwrap();
            assert_eq!(drain.join().unwrap().unwrap(), 1);
            answer
        })
    } else {
        assert_eq!(writer.write(handle, 0, b"A").unwrap().0, 1);
        assert!(
            !watch.file_closes.lock().unwrap().contains(&descriptor),
            "WRITE upgrade closed the descriptor while READ was paused"
        );
        resume.send(()).unwrap();
        reader.join().unwrap().unwrap()
    };
    let expected = if commit { b"abc" } else { b"Abc" };
    assert_eq!(answer, (expected.to_vec(), true));
    assert_eq!(
        watch
            .file_closes
            .lock()
            .unwrap()
            .iter()
            .filter(|id| **id == descriptor)
            .count(),
        1,
        "the descriptor was closed once after the read visit"
    );

    fixture.finish();
}

#[test]
fn writable_upgrade_does_not_close_a_descriptor_a_read_is_using() {
    pending_read(false);
}

#[test]
fn commit_drain_retires_a_descriptor_then_waits_for_its_read_visit() {
    pending_read(true);
}

#[test]
fn commit_drain_skips_a_file_becoming_silly_named() {
    let mut fixture = Fixture::new("silly");
    let name = b".nfs000000000000000000000001";
    let (entered, selected) = mpsc::channel();
    let (resume, proceed) = mpsc::channel();
    *fixture.watch.pause_mutation.lock().unwrap() = Some(spy::PauseMutation { entered, proceed });
    let address = fixture.server.local_addr();
    let root = fixture.root.clone();
    let mover = thread::spawn(move || {
        Client::connect(address, UID, GID).rename(&root, b"file", &root, name)
    });
    selected.recv_timeout(DEADLINE).unwrap();
    thread::scope(|scope| {
        let (done, drained) = mpsc::channel();
        let server = &fixture.server;
        let drain = scope.spawn(move || done.send(server.close_files()).unwrap());
        let outcome = drained.recv_timeout(Duration::from_secs(2));
        resume.send(()).unwrap();
        mover.join().unwrap().unwrap();
        drain.join().unwrap();
        assert_eq!(outcome.unwrap().unwrap(), 0);
    });
    let (handle, _) = fixture.writer.lookup(&fixture.root, name).unwrap();
    assert_eq!(handle, fixture.handle);
    assert_eq!(
        fixture.writer.read(&handle, 0, 3).unwrap(),
        (b"abc".to_vec(), true)
    );
    fixture.finish();
}

#[test]
fn commit_drain_reports_an_uncertain_close_without_attempting_it_again() {
    let mut fixture = Fixture::new("uncertain");
    assert_eq!(
        fixture.writer.read(&fixture.handle, 0, 3).unwrap(),
        (b"abc".to_vec(), true)
    );
    fixture
        .watch
        .obscure_file_close
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let first = fixture.server.close_files().unwrap_err();
    let second = fixture.server.close_files().unwrap_err();
    assert_eq!(first.to_string(), second.to_string());
    assert!(first.to_string().contains("injected uncertain close"));
    assert_eq!(fixture.watch.file_closes.lock().unwrap().len(), 1);
    fixture.finish();
}

#[test]
fn worker_panic_returns_system_err_without_deadlocking_shutdown() {
    use layerfs_nfs::protocol::xdr::Writer;

    let fixture = Fixture::new("worker-panic");
    let address = fixture.server.local_addr();
    let handle = fixture.handle.clone();
    fixture
        .watch
        .panic_next_read
        .store(true, std::sync::atomic::Ordering::Release);

    // Send NFSv3 READ (proc 6, always dispatched to worker_loop) on a dedicated
    // client with a bounded timeout so an unguarded worker panic fails cleanly
    // instead of hanging the test runner.
    let (tx, rx) = mpsc::channel();
    let h = handle.clone();
    let caller = thread::spawn(move || {
        let mut c = Client::connect(address, UID, GID);
        let mut args = Writer::new();
        args.opaque(&h).u64(0).u32(3);
        let (accept, _) = c.call(client::NFS, 6, args.as_bytes());
        let follow_up = c.read(&h, 0, 3);
        let _ = tx.send((accept, follow_up));
    });

    let outcome = rx.recv_timeout(Duration::from_secs(3));
    if let Ok((accept, follow_up)) = outcome {
        assert_eq!(accept, 5, "expected RPC SYSTEM_ERR (5) on worker panic");
        assert_eq!(
            follow_up.unwrap(),
            (b"abc".to_vec(), true),
            "connection and worker pool must keep serving after a worker panic"
        );
        caller.join().unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        let server = fixture.server;
        drop(fixture.writer);
        let stopper = thread::spawn(move || {
            let released = server.stop();
            let _ = done_tx.send(released);
        });
        let released = done_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("Server::stop() deadlocked in drain_inflight after worker panic");
        stopper.join().unwrap();
        let (_, held) = fixture.rig.stop(released);
        assert_eq!(held, 0);
        fs::remove_dir_all(fixture.path).unwrap();
    } else {
        // Parent bug reproduced: worker panicked without replying or decrementing inflight.
        // Do NOT block in Server::stop() on the buggy parent (it deadlocks forever);
        // clean up temp dir and fail with diagnostic.
        let _ = fs::remove_dir_all(&fixture.path);
        std::mem::forget(fixture.server);
        panic!("worker panic produced no SYSTEM_ERR reply within 3s (inflight leaked / shutdown would deadlock)");
    }
}
