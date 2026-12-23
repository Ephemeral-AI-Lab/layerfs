//! Concurrent multi-client NFSv3 READs on cold large files spill across
//! bounded auxiliary SQLite Workspace readers instead of serializing all
//! `layerfs-nfs-worker-*` threads on a single `ReadSession` mutex, and
//! clean up every reader at unmount/stop.
use crate::client::Client;
use crate::rig;
use std::{
    fs,
    net::TcpListener,
    path::PathBuf,
    sync::{Arc, Barrier},
    thread,
    time::Duration,
};

const UID: u32 = 501;
const GID: u32 = 20;
const CLIENTS: usize = 8;
const FILE_BYTES: usize = 1_536 * 1024;
const READ_CHUNK: u32 = 64 * 1024;

fn temp(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!("layerfs-nfs-conc-{}-{label}", std::process::id()))
}

fn incompressible(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        out.push((state >> 32) as u8);
    }
    out
}

#[test]
fn concurrent_nfs_reads_scale_workspace_readers_and_close_cleanly() {
    let source = temp("src");
    let work = temp("work");
    drop(fs::remove_dir_all(&source));
    drop(fs::remove_dir_all(&work));
    fs::create_dir_all(&source).unwrap();

    let mut expected = Vec::with_capacity(CLIENTS);
    for i in 0..CLIENTS {
        let payload = incompressible(5000 + i as u64, FILE_BYTES);
        fs::write(source.join(format!("cold-{i:02}.bin")), &payload).unwrap();
        expected.push((format!("cold-{i:02}.bin"), payload));
    }

    let rig = rig::Rig::new(&source, &work, Duration::from_secs(60));
    let before_readers = rig.read_work().readers;
    let before_opened = rig.readers_opened();
    assert_eq!(before_readers, 2, "control + primary Workspace reader only");

    let server = rig.serve(TcpListener::bind("127.0.0.1:0").unwrap(), UID, GID);
    let addr = server.local_addr();
    let max_total = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(4, 8);

    // Connect 8 clients and look up each cold file before releasing them
    // together on the cold chunked READs (plus triggered read-ahead).
    let barrier = Arc::new(Barrier::new(CLIENTS));
    let mut workers = Vec::with_capacity(CLIENTS);
    for (name, want) in expected {
        let barrier = barrier.clone();
        workers.push(thread::spawn(move || {
            let mut client = Client::connect(addr, UID, GID);
            let root = client.mnt("/");
            let (handle, attr) = client.lookup(&root, name.as_bytes()).unwrap();
            assert_eq!(attr.size, FILE_BYTES as u64);
            barrier.wait();
            let got = client.read_all(&handle, READ_CHUNK);
            assert_eq!(got.len(), want.len());
            assert_eq!(got, want, "content mismatch for {name}");
        }));
    }
    for worker in workers {
        worker.join().unwrap();
    }

    let rw = rig.read_work();
    assert!(
        rw.readers > 2 && rw.readers <= 1 + max_total,
        "expected concurrent NFSv3 reads to expand SQLite readers within 1..={max_total}, got {:?}",
        rw
    );
    assert_eq!((rw.quarantined, rw.opening_failures), (0, 0));
    assert_eq!(
        rig.readers_opened() - before_opened,
        (rw.readers - before_readers) as u64
    );

    let (_, outstanding) = rig.stop(server.stop());
    assert_eq!(
        outstanding, 0,
        "all auxiliary and primary readers must close"
    );
    fs::remove_dir_all(&source).unwrap();
}
