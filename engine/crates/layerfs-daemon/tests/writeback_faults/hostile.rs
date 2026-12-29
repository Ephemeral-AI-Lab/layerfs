//! Names and paths the drain must render or open: a non-UTF-8 file name, a
//! file nested deeper than the dirty walk's depth, a stale drain path that
//! a symlink turns into a FIFO outside the mount, the `Drain` request,
//! and a Commit while an unpaced writer saturates the dirty limit.
use crate::{
    bounded_commit, bytes_seeded, commit_ok, file, mounted::COMMAND, put, rig, rig::root, rw,
    same_bytes, PAGE,
};
use layerfs_daemon::workspace::{Failure, Success};
use layerfs_protocol::daemon::{Request, WorkspaceToken};
use std::{
    ffi::OsStr,
    fs::{self, OpenOptions},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};

/// A Commit waited for `wait`; on expiry `rescue` runs once and the Commit
/// is waited for 10 s more. Returns whether it had hung, and its answer.
fn commit_rescued(
    rig: &rig::Rig,
    token: WorkspaceToken,
    wait: Duration,
    rescue: impl FnOnce(),
) -> (bool, Result<Success, Failure>) {
    let service = rig.harness.service.clone();
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send.send(service.execute_control(&Request::Commit(
            layerfs_protocol::daemon::CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
        )));
    });
    match receive.recv_timeout(wait) {
        Ok(done) => (false, done),
        Err(_) => {
            rescue();
            let done = receive
                .recv_timeout(Duration::from_secs(10))
                .expect("Commit still blocked after the rescue");
            (true, done)
        }
    }
}

/// A file whose name holds a newline, a space and a multi-byte character,
/// open for writing at Commit. (A non-UTF-8 name is refused `EINVAL` at
/// create on every mount, so it cannot be held open.)
#[test]
fn odd_name_open_at_commit() {
    let rig = rig::Rig::new("wbf-odd-name");
    let ready = rig.mount_writeback(1);
    let name = OsStr::from_bytes(b"we\nird \xe2\x9c\x93.bin");
    let held = rw(&root(&ready).join(name));
    put(&held, 0, b"non-utf8 name bytes");
    let done = bounded_commit(&rig, ready.token, "odd name open");
    let result = done.map(|done| crate::tree_of(&rig, &done, "odd name"));
    drop(held);
    match result {
        Ok(tree) => {
            let seen = tree
                .get(&b"we\nird \xe2\x9c\x93.bin"[..])
                .expect("odd name committed");
            same_bytes(&seen.payload, b"non-utf8 name bytes", "odd name");
        }
        Err(failure) => panic!("a file with an odd name blocked the Commit: {failure:?}"),
    }
    rig.harness.unmount(&ready);
    rig.finish();
}

/// A new file 300 directories deep, open for writing at Commit.
#[test]
fn deep_path_open_at_commit() {
    let rig = rig::Rig::new("wbf-deep");
    let ready = rig.mount_writeback(1);
    let mut relative = PathBuf::new();
    for _ in 0..300 {
        relative.push("d");
    }
    fs::create_dir_all(root(&ready).join(&relative)).unwrap();
    let leaf = relative.join("leaf.bin");
    let held = rw(&root(&ready).join(&leaf));
    put(&held, 0, b"deep bytes");
    let done = bounded_commit(&rig, ready.token, "300 deep open");
    let text = done.as_ref().err().map(|f| format!("{f:?}"));
    let tree = done.map(|done| crate::tree_of(&rig, &done, "deep"));
    drop(held);
    match tree {
        Ok(tree) => same_bytes(file(&tree, leaf.to_str().unwrap()), b"deep bytes", "deep"),
        Err(_) => panic!(
            "a file 300 directories deep blocked the Commit: {}",
            text.unwrap()
        ),
    }
    rig.harness.unmount(&ready);
    rig.finish();
}

/// The first base name of a two-name file is removed while the other name
/// is held open (the drain renders the removed name) and replaced by a
/// symlink to a FIFO outside the mount, made by the command identity. The
/// drain must never block on it: a Commit is a bounded answer.
#[test]
fn stale_drain_path_symlink_to_fifo() {
    let rig = rig::Rig::new("wbf-fifo");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let fifo = PathBuf::from(format!("/tmp/wbf-fifo-{}", std::process::id()));
    let _ = fs::remove_file(&fifo);
    rig::passed(
        &rig::bash(COMMAND, &format!("mkfifo -m 0666 {}", fifo.display())),
        "mkfifo",
    );
    let held = rw(&mount.join("docs/README-alias.md"));
    put(&held, 0, b"via alias");
    fs::remove_file(mount.join("README.md")).unwrap();
    std::os::unix::fs::symlink(&fifo, mount.join("README.md")).unwrap();
    let started = Instant::now();
    let (hung, done) = commit_rescued(&rig, ready.token, Duration::from_secs(5), || {
        // Unblocks a reader stuck in open(2) of the FIFO.
        let writer = OpenOptions::new()
            .write(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(&fifo);
        println!(
            "WB_FAULT fifo: rescue writer open -> {:?}",
            writer.as_ref().map(|_| ())
        );
    });
    println!(
        "WB_FAULT fifo: hung={hung} after {:?}: {:?}",
        started.elapsed(),
        done.as_ref()
            .map(|d| &d.reply)
            .map_err(|f| format!("{f:?}"))
    );
    drop(held);
    let _ = fs::remove_file(&fifo);
    assert!(
        !hung,
        "the Commit's drain blocked opening a FIFO through a workspace symlink"
    );
    rig.harness.try_unmount(ready.token).unwrap();
    rig.finish();
}

/// The daemon half of a writeback status: `Drain` writes a writeback Workspace's cached pages out
/// (the local revision moves), and is a no-op success on a default mount.
#[test]
fn drain_request_moves_revision() {
    let rig = rig::Rig::new("wbf-drain-request");
    let a = rig.mount_writeback(1);
    let b = rig.mount(2);
    let revision = |token| rig.harness.status(token).local.expect("local").revision;
    let held = rw(&root(&a).join("status.bin"));
    put(&held, 0, &bytes_seeded(8, 3 * PAGE + 9));
    let before = revision(a.token);
    rig.harness.try_drain(a.token).expect("drain");
    let after = revision(a.token);
    println!("WB_FAULT drain_request: revision {before} -> {after}");
    assert!(after > before, "Drain moved nothing ({before} -> {after})");
    rig.harness
        .try_drain(b.token)
        .expect("drain of a default mount");
    let tree = commit_ok(&rig, a.token, "after drain");
    same_bytes(
        file(&tree, "status.bin"),
        &bytes_seeded(8, 3 * PAGE + 9),
        "drained",
    );
    drop(held);
    rig.harness.unmount(&a);
    rig.harness.unmount(&b);
    rig.finish();
}

/// An unpaced writer streams 96 MiB (far beyond the mount's dirty limit, so
/// it throttles in the kernel) while two Commits run: neither hangs, each
/// holds the acknowledged prefix.
#[test]
fn commit_while_writer_saturates_dirty_limit() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    let rig = rig::Rig::new("wbf-saturate");
    let ready = rig.mount_writeback(1);
    let path = root(&ready).join("stream.bin");
    let chunk = bytes_seeded(5, 1 << 20);
    let acked = Arc::new(AtomicUsize::new(0));
    let writer = {
        let (acked, chunk) = (acked.clone(), chunk.clone());
        std::thread::spawn(move || {
            let handle = rw(&path);
            for n in 0..96u64 {
                put(&handle, n << 20, &chunk);
                acked.store(n as usize + 1, Ordering::SeqCst);
            }
            handle
        })
    };
    std::thread::sleep(Duration::from_millis(30));
    for round in 0..2 {
        let before = acked.load(Ordering::SeqCst);
        let started = Instant::now();
        let done = bounded_commit(&rig, ready.token, &format!("saturated commit {round}"))
            .unwrap_or_else(|f| panic!("{f:?}"));
        println!(
            "WB_FAULT saturate: commit {round} with {before} MiB acknowledged took {:?}",
            started.elapsed()
        );
        let tree = crate::tree_of(&rig, &done, "saturate");
        if let Some(seen) = tree.get(&b"stream.bin"[..]) {
            assert!(
                seen.payload.len() >= before << 20,
                "lost acknowledged bytes"
            );
            for n in 0..before {
                same_bytes(
                    &seen.payload[n << 20..(n + 1) << 20],
                    &chunk,
                    &format!("commit {round}, chunk {n}"),
                );
            }
        } else {
            assert_eq!(before, 0);
        }
    }
    drop(writer.join().unwrap());
    let tree = commit_ok(&rig, ready.token, "after stream");
    let bytes = file(&tree, "stream.bin");
    assert_eq!(bytes.len(), 96 << 20);
    for (n, seen) in bytes.chunks(chunk.len()).enumerate() {
        same_bytes(seen, &chunk, &format!("after stream, chunk {n}"));
    }
    rig.harness.unmount(&ready);
    rig.finish();
}
