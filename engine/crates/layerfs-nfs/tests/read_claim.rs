//! NFS cache retirement must preserve in-flight data visits.
// The Store fixture uses the Unix daemon and its mount helpers.
#![cfg(unix)]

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
