//! Four writers on four files while Commits run in a loop: no Commit hangs,
//! every write that returned before a Commit was sent is in it, and the
//! final Commit after the writers close holds every byte.
use crate::{bounded_commit, bytes_seeded, file, rig, rig::root, rw, same_bytes, tree_of, PAGE};
use std::{
    os::unix::fs::FileExt,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Instant,
};

const WRITERS: usize = 4;
const RECORDS: usize = 4000;

fn expected(writer: usize) -> Vec<u8> {
    bytes_seeded(1000 + writer as u32, RECORDS * PAGE)
}

#[test]
fn writers_and_commit_loop() {
    let rig = rig::Rig::new("wbf-concurrency");
    let ready = rig.mount_writeback(1);
    let mount = root(&ready).to_path_buf();
    let acked: Arc<Vec<AtomicUsize>> =
        Arc::new((0..WRITERS).map(|_| AtomicUsize::new(0)).collect());
    let threads: Vec<_> = (0..WRITERS)
        .map(|w| {
            let path = mount.join(format!("w{w}.bin"));
            let acked = acked.clone();
            std::thread::spawn(move || {
                let handle = rw(&path);
                let content = expected(w);
                for record in 0..RECORDS {
                    let at = record * PAGE;
                    handle
                        .write_all_at(&content[at..at + PAGE], at as u64)
                        .unwrap();
                    acked[w].store(record + 1, Ordering::SeqCst);
                    // Paced so the Commit loop overlaps the writers.
                    if record % 16 == 15 {
                        std::thread::sleep(std::time::Duration::from_millis(6));
                    }
                }
                handle
            })
        })
        .collect();
    let started = Instant::now();
    let (mut commits, mut torn) = (0, 0usize);
    while threads.iter().any(|t| !t.is_finished()) && commits < 15 {
        let before: Vec<usize> = acked.iter().map(|a| a.load(Ordering::SeqCst)).collect();
        let done = bounded_commit(&rig, ready.token, &format!("loop commit {commits}"))
            .unwrap_or_else(|f| panic!("loop commit {commits}: {f:?}"));
        let tree = tree_of(&rig, &done, "loop");
        for (w, acked) in before.iter().enumerate() {
            let name = format!("w{w}.bin");
            let Some(seen) = tree.get(name.as_bytes()) else {
                assert_eq!(*acked, 0, "{name} missing with {acked} acked records");
                continue;
            };
            let bytes = &seen.payload;
            let full = expected(w);
            assert!(
                bytes.len() >= acked * PAGE,
                "commit {commits}: {name} has {} bytes, {acked} records were acknowledged",
                bytes.len()
            );
            same_bytes(
                &bytes[..acked * PAGE],
                &full[..acked * PAGE],
                &format!("commit {commits}: {name} acknowledged prefix"),
            );
            // Beyond the acknowledged prefix a racing page may be absent
            // (zeros) or present, never other bytes.
            for (page, chunk) in bytes[acked * PAGE..].chunks(PAGE).enumerate() {
                let at = acked * PAGE + page * PAGE;
                if chunk != &full[at..at + chunk.len()] {
                    assert!(
                        chunk.iter().all(|b| *b == 0),
                        "commit {commits}: {name} page at {at} holds foreign bytes"
                    );
                    torn += 1;
                }
            }
        }
        commits += 1;
    }
    let handles: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    drop(handles);
    let tree = crate::commit_ok(&rig, ready.token, "final after writers closed");
    for w in 0..WRITERS {
        same_bytes(file(&tree, &format!("w{w}.bin")), &expected(w), "final");
    }
    println!(
        "WB_FAULT concurrency: {commits} loop commits in {:?}; zero pages after an acknowledged prefix: {torn}",
        started.elapsed()
    );
    rig.harness.unmount(&ready);
    rig.finish();
}
