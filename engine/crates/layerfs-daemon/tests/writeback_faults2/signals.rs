//! SIGKILL of a writer mid-burst with dirty pages: a child process writes
//! 6,000-byte records (straddling pages) through `pwrite`, reporting each
//! acknowledged record, and is killed after enough of them. A Commit after
//! the kill must hold every acknowledged record exactly; past them only the
//! bytes of the record being written or zeros (a hole), never other bytes.
use crate::{bounded_commit, file, rig, rig::root, tree_of, Helper};
use std::{
    io::BufRead,
    os::unix::process::ExitStatusExt,
    sync::mpsc,
    time::{Duration, Instant},
};

const RECORD: usize = 6000;

fn record(n: usize) -> Vec<u8> {
    format!("{n:08}").into_bytes().repeat(RECORD / 8)
}

#[test]
fn kill_writer_mid_burst_then_commit() {
    let rig = rig::Rig::new("wb2-kill9");
    let ready = rig.mount_writeback(1);
    // An acknowledgement is 64 bytes, so the pipe holds at most about 1,000 of
    // them and the writer cannot run far ahead of the count read here.
    let script = r"
import os,sys
fd=os.open('burst.bin',os.O_RDWR|os.O_CREAT,0o644)
i=0
while True:
    if os.pwrite(fd,(b'%08d'%i)*750,i*6000) != 6000:
        sys.exit('short record write')
    i+=1
    print('%063d'%i,flush=True)
";
    let mut helper = Helper::spawn("python3", &["-c", script], root(&ready));
    let started = Instant::now();
    // One bounded wait for the burst. Return the same buffered reader so
    // records read ahead by the thread still count after the writer dies.
    let mut lines = helper.stdout.take().unwrap().lines();
    let (send, receive) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for n in 1..=3000 {
            let line = lines.next().expect("writer exited").unwrap();
            assert_eq!(line.parse::<usize>().unwrap(), n);
        }
        let _ = send.send(lines);
    });
    let pending = receive.recv_timeout(Duration::from_secs(30)).unwrap();
    let child = helper.child.as_mut().unwrap();
    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(nix::libc::SIGKILL));
    reader.join().unwrap();
    let mut acked = 3000usize;
    for line in pending {
        acked += 1;
        assert_eq!(line.unwrap().parse::<usize>().unwrap(), acked);
    }
    println!(
        "WB2 kill9: {acked} records acknowledged in {:?}",
        started.elapsed()
    );
    let done = bounded_commit(&rig, ready.token, "kill9: after the kill");
    let tree = tree_of(
        &rig,
        &done.unwrap_or_else(|f| panic!("{}", crate::short(&f))),
        "kill9",
    )
    .expect("no conflict");
    let bytes = file(&tree, "burst.bin");
    assert!(
        bytes.len() >= acked * RECORD && bytes.len() <= (acked + 1) * RECORD,
        "committed {} bytes for {acked} acknowledged records",
        bytes.len()
    );
    for n in 0..acked {
        crate::same_bytes(
            &bytes[n * RECORD..(n + 1) * RECORD],
            &record(n),
            &format!("acknowledged record {n} at offset {}", n * RECORD),
        );
    }
    let tail = &bytes[acked * RECORD..];
    let expected = record(acked);
    let foreign = tail
        .iter()
        .enumerate()
        .filter(|(i, b)| **b != 0 && **b != expected[*i])
        .count();
    println!(
        "WB2 kill9: committed {} bytes, tail {} bytes ({} nonzero, {foreign} foreign)",
        bytes.len(),
        tail.len(),
        tail.iter().filter(|b| **b != 0).count()
    );
    assert_eq!(foreign, 0, "garbage after the acknowledged records");
    // The mounted view agrees with the Commit.
    let view = std::fs::read(root(&ready).join("burst.bin")).unwrap();
    assert!(
        view == bytes,
        "view {} bytes differs from the Commit",
        view.len()
    );
    rig.harness.unmount(&ready);
    rig.finish();
}
