//! Two writeback Workspaces of one Branch, each appending records to its own
//! log and merging the other's in a loop, while readers on both mounts stat
//! and read both logs. After each installed Commit the Workspace's view of
//! the other log must have the published size and bytes (no stale cached
//! size), readers must never see torn or foreign bytes, and the final
//! Commits hold every record of both writers.
use crate::{bounded_commit, file, live_conflict, outcome, rig, rig::root, tree_of};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

fn record(owner: char, n: usize) -> String {
    format!("{owner}{n:05}\n")
}
fn expected(owner: char, records: usize) -> Vec<u8> {
    (0..records)
        .flat_map(|n| record(owner, n).into_bytes())
        .collect()
}
/// A prefix of the record sequence, ending at a record boundary.
fn well_formed(bytes: &[u8], owner: char) -> Result<usize, String> {
    if bytes.len() % 7 != 0 {
        return Err(format!("{} bytes, not whole records", bytes.len()));
    }
    let records = bytes.len() / 7;
    if bytes != expected(owner, records).as_slice() {
        return Err(format!(
            "foreign bytes: {:?}",
            String::from_utf8_lossy(&bytes[..bytes.len().min(80)])
        ));
    }
    Ok(records)
}

fn reader(
    paths: Vec<(PathBuf, char)>,
    stop: Arc<AtomicBool>,
    errors: Arc<AtomicUsize>,
    reads: Arc<AtomicUsize>,
) -> std::thread::JoinHandle<Vec<String>> {
    std::thread::spawn(move || {
        let mut seen = Vec::new();
        while !stop.load(Ordering::SeqCst) {
            for (path, owner) in &paths {
                let Ok(mut f) = fs::File::open(path) else {
                    continue;
                };
                let size = f.metadata().unwrap().len();
                let mut bytes = Vec::new();
                f.read_to_end(&mut bytes).unwrap();
                drop(f);
                reads.fetch_add(1, Ordering::SeqCst);
                if let Err(why) = well_formed(&bytes, *owner) {
                    errors.fetch_add(1, Ordering::SeqCst);
                    if seen.len() < 5 {
                        seen.push(format!("{path:?} size {size}: {why}"));
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(3));
        }
        seen
    })
}

fn append(path: &Path, line: &str) {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    f.write_all(line.as_bytes()).unwrap();
}

#[test]
fn two_writeback_workspaces_merge_each_other() {
    let rig = rig::Rig::new("wb2-two-writeback");
    let a = rig.mount_writeback(1);
    let b = rig.mount_writeback(2);
    let stop = Arc::new(AtomicBool::new(false));
    let errors = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));
    let readers = [
        reader(
            vec![(root(&a).join("b.log"), 'B'), (root(&a).join("a.log"), 'A')],
            stop.clone(),
            errors.clone(),
            reads.clone(),
        ),
        reader(
            vec![(root(&b).join("a.log"), 'A'), (root(&b).join("b.log"), 'B')],
            stop.clone(),
            errors.clone(),
            reads.clone(),
        ),
    ];
    let mut written = [0usize; 2];
    let (mut ok, mut refused, mut conflicts, mut other) = (0, 0, 0, Vec::new());
    let mut stale = Vec::new();
    let started = Instant::now();
    let mut round = 0;
    // `Rig::published` has 127 bind tags; two per round at most.
    while round < 50 && started.elapsed() < Duration::from_secs(55) {
        for (side, (ready, mine, owner, theirs, their_owner)) in [
            (&a, "a.log", 'A', "b.log", 'B'),
            (&b, "b.log", 'B', "a.log", 'A'),
        ]
        .into_iter()
        .enumerate()
        {
            append(&root(ready).join(mine), &record(owner, written[side]));
            written[side] += 1;
            let peer = root(ready).join(theirs);
            let before = peer.try_exists().unwrap().then(|| fs::read(&peer).unwrap());
            let done = bounded_commit(&rig, ready.token, &format!("round {round} {owner}"));
            if live_conflict(&done).is_some() {
                refused += 1;
                continue;
            }
            let Ok(done) = done else {
                other.push(format!("round {round} {owner}: {}", outcome(&done)));
                continue;
            };
            let Some(tree) = tree_of(&rig, &done, "loop") else {
                conflicts += 1;
                continue;
            };
            ok += 1;
            let committed_mine = file(&tree, mine);
            if committed_mine != expected(owner, written[side]).as_slice() {
                stale.push(format!(
                    "round {round} {owner}: own log committed {} bytes, {} records written",
                    committed_mine.len(),
                    written[side]
                ));
            }
            if let Some(entry) = tree.get(theirs.as_bytes()) {
                // A fold publishes without replacing the local view.
                // Check the previous bytes (or absence) for that receipt.
                let expected = if matches!(
                    done.reply,
                    layerfs_protocol::daemon::Reply::Committed {
                        merged: Some(_),
                        folded: true,
                        ..
                    }
                ) {
                    before.as_deref()
                } else {
                    Some(entry.payload.as_slice())
                };
                let size = peer
                    .try_exists()
                    .unwrap()
                    .then(|| fs::metadata(&peer).unwrap().len() as usize);
                let bytes = size.map(|_| fs::read(&peer).unwrap());
                if size != expected.map(<[u8]>::len) || bytes.as_deref() != expected {
                    stale.push(format!(
                        "round {round} {owner}: view of {theirs} size {size:?} / {:?} bytes, published {} bytes",
                        bytes.as_ref().map(Vec::len),
                        entry.payload.len()
                    ));
                }
                if let Err(why) = well_formed(&entry.payload, their_owner) {
                    stale.push(format!("round {round} {owner}: published {theirs}: {why}"));
                }
            }
        }
        round += 1;
    }
    stop.store(true, Ordering::SeqCst);
    let torn: Vec<String> = readers
        .into_iter()
        .flat_map(|r| r.join().unwrap())
        .collect();
    println!(
        "WB2 two_writeback: {round} rounds in {:?}; ok {ok} refused {refused} conflicts {conflicts} other {}; reads {} reader errors {}",
        started.elapsed(),
        other.len(),
        reads.load(Ordering::SeqCst),
        errors.load(Ordering::SeqCst)
    );
    // Final: readers stopped; each side commits until both describe all.
    let mut last = None;
    for pass in 0..3 {
        for ready in [&a, &b] {
            let done = bounded_commit(&rig, ready.token, &format!("final pass {pass}"));
            if let Ok(done) = done {
                last = tree_of(&rig, &done, "final");
            }
        }
    }
    let tree = last.expect("a final Commit");
    let final_a = file(&tree, "a.log") == expected('A', written[0]).as_slice();
    let final_b = file(&tree, "b.log") == expected('B', written[1]).as_slice();
    println!(
        "WB2 two_writeback: final a.log {} b.log {}; stale {stale:#?}; torn {torn:#?}; other {other:#?}",
        file(&tree, "a.log").len(),
        file(&tree, "b.log").len()
    );
    assert!(other.is_empty(), "unexpected refusals: {other:#?}");
    assert!(
        torn.is_empty() && errors.load(Ordering::SeqCst) == 0,
        "torn reads: {torn:#?}"
    );
    assert!(stale.is_empty(), "stale views or lost bytes: {stale:#?}");
    assert!(final_a && final_b, "final Commit lost records");
    assert!(ok > 0, "no merge ever succeeded under readers");
    rig.harness.unmount(&a);
    rig.harness.unmount(&b);
    rig.finish();
}

/// Diagnosis for the loop above: does reading a file (no write) through a
/// writeback mount write a row to the Workspace (an atime/ctime SETATTR
/// from kernel inode write-back)? The local revision is the observation.
#[test]
fn read_only_access_writes_no_row() {
    let rig = rig::Rig::new("wb2-read-row");
    let a = rig.mount_writeback(1);
    let revision = |rig: &rig::Rig| rig.harness.local(a.token).revision;
    let before = revision(&rig);
    for _ in 0..5 {
        let _ = fs::read(root(&a).join("README.md")).unwrap();
        let _ = fs::metadata(root(&a).join("README.md")).unwrap();
    }
    let reads = revision(&rig);
    let sync = std::process::Command::new("sync")
        .args(["-f", "."])
        .current_dir(root(&a))
        .status()
        .unwrap();
    let drained = rig.harness.try_drain(a.token);
    let after = revision(&rig);
    let commit = bounded_commit(&rig, a.token, "read_row: commit");
    println!(
        "WB2 read_row: revision {before} -> {reads} after reads -> {after} after sync {sync:?} / drain ok={}; commit {}",
        drained.is_ok(),
        outcome(&commit)
    );
    assert_eq!(before, after, "read-only access wrote rows");
    rig.harness.unmount(&a);
    rig.finish();
}
