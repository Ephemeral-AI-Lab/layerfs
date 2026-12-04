//! A long-running writer in another process appends fixed-size records to
//! one file and `fsync`s every 7 writes, announcing the count after each
//! `fsync` returns. 20 Commits are taken while it runs: each Commit must
//! hold at least every record announced before it was requested, as an
//! exact prefix of the record stream (the drain may add more).
use crate::{bounded_commit, file, rig, rig::root, tree_of, Helper};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

const SCRIPT: &str = r"import os,sys
fd=os.open('log',os.O_WRONLY|os.O_CREAT|os.O_TRUNC,0o644)
n=0
while n<5000000:
    os.write(fd,b'%07d\n'%n)
    n+=1
    if n%7==0:
        os.fsync(fd)
        sys.stdout.write('%d\n'%n); sys.stdout.flush()
";

fn stream(records: usize) -> Vec<u8> {
    (0..records)
        .flat_map(|n| format!("{n:07}\n").into_bytes())
        .collect()
}

#[test]
fn fsynced_prefixes_in_following_commits() {
    let rig = rig::Rig::new("wb3-fsync-prefix");
    let a = rig.mount_writeback(1);
    let mut helper = Helper::spawn("python3", &["-c", SCRIPT], root(&a));
    let first = helper.line(Duration::from_secs(10));
    assert!(first.is_some(), "writer did not start");
    let synced = Arc::new(AtomicU64::new(first.unwrap().parse().unwrap()));
    let mut stdout = helper.stdout.take().unwrap();
    let reader = {
        let synced = synced.clone();
        std::thread::spawn(move || {
            use std::io::BufRead;
            let mut line = String::new();
            while matches!(stdout.read_line(&mut line), Ok(n) if n > 0) {
                if let Ok(n) = line.trim().parse::<u64>() {
                    synced.store(n, Ordering::SeqCst);
                }
                line.clear();
            }
        })
    };
    let mut problems = Vec::new();
    let mut rows = Vec::new();
    for round in 0..20 {
        std::thread::sleep(Duration::from_millis(40));
        let announced = synced.load(Ordering::SeqCst) as usize;
        let done = bounded_commit(&rig, a.token, &format!("fsync round {round}"));
        let Ok(done) = done else {
            problems.push(format!("round {round}: {}", crate::outcome(&done)));
            continue;
        };
        let Some(tree) = tree_of(&rig, &done, "fsync") else {
            problems.push(format!("round {round}: conflict"));
            continue;
        };
        let log = file(&tree, "log");
        let whole = log.len() / 8;
        let exact = stream(whole);
        let prefix_ok = log[..whole * 8] == exact[..] && {
            let tail = &log[whole * 8..];
            let next = format!("{whole:07}\n").into_bytes();
            next.starts_with(tail)
        };
        rows.push(format!("{round}:{announced}->{whole}"));
        if whole < announced {
            problems.push(format!(
                "round {round}: {announced} records fsync'd before the Commit, {whole} committed"
            ));
        }
        if !prefix_ok {
            problems.push(format!(
                "round {round}: committed log is not a prefix of the stream"
            ));
        }
    }
    println!("WB3 fsync: announced->committed {rows:?}");
    helper.kill();
    let _ = reader.join();
    let gone = rig.harness.try_unmount(a.token);
    println!("WB3 fsync: discard unmount {}", crate::outcome(&gone));
    assert!(problems.is_empty(), "fsync'd prefixes: {problems:#?}");
    rig.finish();
}
