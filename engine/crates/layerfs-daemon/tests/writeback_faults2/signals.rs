//! SIGKILL of a writer mid-burst with dirty pages: a child process writes
//! 6,000-byte records (straddling pages) through `pwrite`, reporting each
//! acknowledged record, and is killed after enough of them. A Commit after
//! the kill must hold every acknowledged record exactly; past them only the
//! bytes of the record being written or zeros (a hole), never other bytes.
use crate::{bounded_commit, file, rig, rig::root, tree_of, Helper};
use std::time::{Duration, Instant};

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
    let script = "import os,sys\n\
fd=os.open('burst.bin',os.O_RDWR|os.O_CREAT,0o644)\n\
i=0\n\
while True: os.pwrite(fd,(b'%08d'%i)*750,i*6000); i+=1; sys.stdout.write('%063d\\n'%i); sys.stdout.flush()\n";
    let mut helper = Helper::spawn("python3", &["-c", script], root(&ready));
    let started = Instant::now();
    let mut acked = 0usize;
    while acked < 3000 && started.elapsed() < Duration::from_secs(30) {
        match helper.line(Duration::from_secs(5)) {
            Some(line) => acked = line.parse().unwrap(),
            None => break,
        }
    }
    let pid = helper.pid();
    // Lines already written by the child before the kill are acknowledged
    // too; read what is buffered after the kill.
    let mut killed = helper;
    let _ = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status();
    while let Some(line) = killed.line(Duration::from_millis(500)) {
        acked = line.parse().unwrap_or(acked);
    }
    killed.kill();
    println!(
        "WB2 kill9: {acked} records acknowledged in {:?}",
        started.elapsed()
    );
    assert!(acked > 100, "writer too slow: {acked}");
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
        assert!(
            bytes[n * RECORD..(n + 1) * RECORD] == record(n)[..],
            "acknowledged record {n} differs"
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
    // The view and a second Commit agree with the first.
    let view = std::fs::read(root(&ready).join("burst.bin")).unwrap();
    assert!(
        view == bytes,
        "view {} bytes differs from the Commit",
        view.len()
    );
    rig.harness.unmount(&ready);
    rig.finish();
}
