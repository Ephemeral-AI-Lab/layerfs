//! Concurrent control calls on one writeback Workspace (Commit, Drain and
//! Status loops while writers write; a normal unmount racing a Commit), and
//! a writeback Workspace beside a default one on the same Branch merging
//! each other for 30 rounds under readers.
use crate::{
    bounded_commit, file, live_conflict, outcome, put, rig, rig::root, rw, short, tree_of,
};
use layerfs_protocol::daemon::{CommitControl, Reply, Request, UnmountControl};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Barrier, Mutex,
    },
    time::{Duration, Instant},
};

fn record(writer: usize, n: usize) -> Vec<u8> {
    format!("w{writer}-{n:06}\n").into_bytes()
}
const RECORD: u64 = 10;

/// Four writers write records at increasing offsets through descriptors
/// held open; Commit, Drain and Status loops run against the same
/// Workspace for 8 s. Every call must answer (no hang), with success or a
/// clean refusal; the final Commit holds every record of every writer.
#[test]
fn commit_drain_status_loops_with_writers() {
    let rig = rig::Rig::new("wb3-control-loops");
    let a = rig.mount_writeback(1);
    let stop = Arc::new(AtomicBool::new(false));
    let mut writers = Vec::new();
    for w in 0..4 {
        let (stop, path) = (stop.clone(), root(&a).join(format!("w{w}.log")));
        writers.push(std::thread::spawn(move || {
            let f = rw(&path);
            let mut n = 0;
            while !stop.load(Ordering::SeqCst) {
                put(&f, n as u64 * RECORD, &record(w, n));
                n += 1;
                if n % 64 == 0 {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            n
        }));
    }
    let answers: Arc<Mutex<Vec<String>>> = Arc::default();
    let (done_send, done_receive) = mpsc::channel::<&'static str>();
    let mut loops = Vec::new();
    for kind in ["commit", "drain", "status"] {
        let (stop, answers, done_send) = (stop.clone(), answers.clone(), done_send.clone());
        let service = rig.harness.service.clone();
        let token = a.token;
        loops.push(std::thread::spawn(move || {
            let mut calls = 0;
            while !stop.load(Ordering::SeqCst) {
                let request = match kind {
                    "commit" => Request::Commit(CommitControl {
                        caller: None,
                        token,
                        force: false,
                        message: None,
                        expected: None,
                    }),
                    "drain" => Request::Drain(token),
                    _ => Request::Status(token),
                };
                let started = Instant::now();
                let done = service.execute_control(&request);
                calls += 1;
                let text = match &done {
                    Ok(done) => match &done.reply {
                        Reply::Committed(_) => "Committed".to_owned(),
                        Reply::MergeCommitted(_) => "MergeCommitted".to_owned(),
                        Reply::Drained(_) => "Drained".to_owned(),
                        Reply::Status(_) => "Status".to_owned(),
                        other => format!("{other:?}").chars().take(120).collect(),
                    },
                    Err(failure) => short(failure).chars().take(200).collect(),
                };
                let took = started.elapsed();
                if took > Duration::from_secs(2) {
                    answers
                        .lock()
                        .unwrap()
                        .push(format!("SLOW {kind} {took:?}: {text}"));
                }
                answers.lock().unwrap().push(format!("{kind}: {text}"));
            }
            let _ = done_send.send(kind);
            calls
        }));
    }
    drop(done_send);
    std::thread::sleep(Duration::from_secs(8));
    stop.store(true, Ordering::SeqCst);
    let mut finished = Vec::new();
    for _ in 0..3 {
        match done_receive.recv_timeout(Duration::from_secs(40)) {
            Ok(kind) => finished.push(kind),
            Err(_) => {
                panic!("HANG: control loops finished {finished:?} of 3 within 40 s after stop")
            }
        }
    }
    let calls: Vec<usize> = loops.into_iter().map(|l| l.join().unwrap()).collect();
    let written: Vec<usize> = writers.into_iter().map(|w| w.join().unwrap()).collect();
    let answers = answers.lock().unwrap().clone();
    let mut tally = std::collections::BTreeMap::<String, usize>::new();
    for answer in &answers {
        *tally.entry(answer.clone()).or_default() += 1;
    }
    println!("WB3 loops: calls commit/drain/status {calls:?}; written {written:?}");
    for (answer, n) in &tally {
        println!("WB3 loops:   {n:5} x {answer}");
    }
    let final_done = bounded_commit(&rig, a.token, "loops: final");
    let tree = tree_of(
        &rig,
        final_done.as_ref().expect("final Commit"),
        "loops final",
    )
    .expect("no conflict");
    let mut problems: Vec<String> = tally
        .keys()
        .filter(|a| {
            !(a.ends_with("Committed")
                || a.ends_with("UpToDate")
                || a.ends_with("Drained")
                || a.ends_with("Status")
                || a.contains("Busy")
                || a.contains("code=Busy"))
        })
        .cloned()
        .collect();
    for (w, n) in written.iter().enumerate() {
        let expected: Vec<u8> = (0..*n).flat_map(|k| record(w, k)).collect();
        let committed = file(&tree, &format!("w{w}.log"));
        if committed != expected.as_slice() {
            problems.push(format!(
                "w{w}.log: committed {} bytes, written {}",
                committed.len(),
                expected.len()
            ));
        }
    }
    rig.harness.unmount(&a);
    assert!(problems.is_empty(), "control loops: {problems:#?}");
    rig.finish();
}

/// Five rounds: a writeback Workspace with an uncommitted file (written
/// out by its close) gets a Commit and a normal unmount at once. Each call
/// must answer within 30 s; an unmount that answers `Unmounted` must follow
/// a Commit that published the file. A refused unmount is followed by a
/// discard.
#[test]
fn normal_unmount_races_commit() {
    unmount_race("wb3-unmount-race", true);
}
/// The same race on default mounts, for comparison of the answers.
#[test]
fn normal_unmount_races_commit_default() {
    unmount_race("wb3-unmount-race-default", false);
}
fn unmount_race(label: &str, writeback: bool) {
    let rig = rig::Rig::new(label);
    let mut problems = Vec::new();
    for round in 0..5u8 {
        let a = if writeback {
            rig.mount_writeback(10 + round)
        } else {
            rig.mount(10 + round)
        };
        let name = format!("u{round}");
        let body = crate::bytes_seeded(u32::from(round), 300_000);
        {
            let f = rw(&root(&a).join(&name));
            put(&f, 0, &body);
        }
        let go = Arc::new(Barrier::new(3));
        let (send, receive) = mpsc::channel();
        for which in ["commit", "unmount"] {
            let (go, send, service, token) = (
                go.clone(),
                send.clone(),
                rig.harness.service.clone(),
                a.token,
            );
            std::thread::spawn(move || {
                go.wait();
                if which == "unmount" && round % 2 == 1 {
                    std::thread::sleep(Duration::from_millis(2));
                }
                let done = match which {
                    "commit" => service.execute_control(&Request::Commit(CommitControl {
                        caller: None,
                        token,
                        force: false,
                        message: None,
                        expected: None,
                    })),
                    _ => service.execute_control(&Request::Unmount(UnmountControl {
                        token,
                        discard: false,
                    })),
                };
                let _ = send.send((which, done));
            });
        }
        go.wait();
        let mut results = Vec::new();
        for _ in 0..2 {
            let got = receive
                .recv_timeout(Duration::from_secs(30))
                .unwrap_or_else(|_| {
                    panic!("HANG: round {round}: Commit or unmount did not answer in 30 s")
                });
            results.push(got);
        }
        let commit = results.iter().find(|r| r.0 == "commit").unwrap();
        let unmount = results.iter().find(|r| r.0 == "unmount").unwrap();
        let unmounted = matches!(&unmount.1, Ok(d) if matches!(d.reply, Reply::Unmounted(_)));
        println!(
            "WB3 {label} round {round}: first {} ; commit {} ; unmount {}",
            results[0].0,
            outcome(&commit.1),
            outcome(&unmount.1)
        );
        let head = rig.history().records[0].root;
        let tree = rig.published(head);
        let in_head = tree.get(name.as_bytes()).map(|s| s.payload == body);
        if unmounted && in_head != Some(true) {
            problems.push(format!(
                "round {round}: unmounted with {name} not in the head (commit {})",
                outcome(&commit.1)
            ));
        }
        if commit.1.is_ok() && in_head != Some(true) {
            problems.push(format!(
                "round {round}: Commit ok but {name} not in the head"
            ));
        }
        if !unmounted {
            let gone = rig.harness.try_unmount(a.token);
            if !matches!(&gone, Ok(d) if matches!(d.reply, Reply::Unmounted(_))) {
                problems.push(format!(
                    "round {round}: discard after refusal {}",
                    outcome(&gone)
                ));
                let _ = rig.harness.try_force(a.token, true);
            }
        }
        assert!(
            crate::mounted::mount_entry(&a.directory).is_none(),
            "round {round}: mount left behind"
        );
    }
    assert!(problems.is_empty(), "unmount racing Commit: {problems:#?}");
    rig.finish();
}

fn line(owner: char, n: usize) -> String {
    format!("{owner}{n:05}\n")
}
fn expected(owner: char, records: usize) -> Vec<u8> {
    (0..records)
        .flat_map(|n| line(owner, n).into_bytes())
        .collect()
}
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

/// A writeback Workspace W and a default Workspace D on one Branch, 30
/// rounds of: W appends to w.log and commits, D appends to d.log through
/// one `O_APPEND` descriptor it keeps open for the whole test and commits.
/// Readers on both mounts read both logs throughout. After each successful
/// Commit, the Workspace's own log is committed whole and its view of the
/// other's log equals the published bytes and size.
#[test]
fn writeback_beside_default_30_rounds() {
    let rig = rig::Rig::new("wb3-mixed");
    let w = rig.mount_writeback(1);
    let d = rig.mount(2);
    let stop = Arc::new(AtomicBool::new(false));
    let errors = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));
    let mut readers = Vec::new();
    for (mount, _) in [(&w, 'W'), (&d, 'D')] {
        let paths: Vec<(PathBuf, char)> = vec![
            (root(mount).join("w.log"), 'W'),
            (root(mount).join("d.log"), 'D'),
        ];
        let (stop, errors, reads) = (stop.clone(), errors.clone(), reads.clone());
        readers.push(std::thread::spawn(move || {
            let mut seen = Vec::new();
            while !stop.load(Ordering::SeqCst) {
                for (path, owner) in &paths {
                    let Ok(mut f) = fs::File::open(path) else {
                        continue;
                    };
                    let mut bytes = Vec::new();
                    f.read_to_end(&mut bytes).unwrap();
                    drop(f);
                    reads.fetch_add(1, Ordering::SeqCst);
                    if let Err(why) = well_formed(&bytes, *owner) {
                        errors.fetch_add(1, Ordering::SeqCst);
                        if seen.len() < 5 {
                            seen.push(format!("{path:?}: {why}"));
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(3));
            }
            seen
        }));
    }
    let mut d_log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(root(&d).join("d.log"))
        .unwrap();
    let mut written = [0usize; 2];
    let (mut ok, mut refused, mut other) = (0, 0, Vec::new());
    let mut stale = Vec::new();
    let started = Instant::now();
    for round in 0..30 {
        for side in 0..2 {
            let (ready, mine, owner, theirs) = if side == 0 {
                (&w, "w.log", 'W', "d.log")
            } else {
                (&d, "d.log", 'D', "w.log")
            };
            if side == 0 {
                let mut f = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(root(&w).join("w.log"))
                    .unwrap();
                f.write_all(line('W', written[0]).as_bytes()).unwrap();
            } else {
                d_log.write_all(line('D', written[1]).as_bytes()).unwrap();
            }
            written[side] += 1;
            let peer = root(ready).join(theirs);
            let before = peer.try_exists().unwrap().then(|| fs::read(&peer).unwrap());
            let done = bounded_commit(&rig, ready.token, &format!("mixed round {round} {owner}"));
            if live_conflict(&done).is_some() {
                refused += 1;
                continue;
            }
            let Ok(done) = done else {
                other.push(format!("round {round} {owner}: {}", outcome(&done)));
                continue;
            };
            let Some(tree) = tree_of(&rig, &done, "mixed") else {
                other.push(format!("round {round} {owner}: content conflict"));
                continue;
            };
            ok += 1;
            if file(&tree, mine) != expected(owner, written[side]).as_slice() {
                stale.push(format!(
                    "round {round} {owner}: own log committed {} bytes, {} records written",
                    file(&tree, mine).len(),
                    written[side]
                ));
            }
            if let Some(entry) = tree.get(theirs.as_bytes()) {
                // A fold publishes without replacing the local view.
                // Check the previous bytes (or absence) for that receipt.
                let expected =
                    if matches!(done.reply, layerfs_protocol::daemon::Reply::MergeFolded(_)) {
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
                        "round {round} {owner}: view of {theirs} size {size:?} / {:?} bytes, published {}",
                        bytes.as_ref().map(Vec::len),
                        entry.payload.len()
                    ));
                }
            }
        }
    }
    stop.store(true, Ordering::SeqCst);
    let torn: Vec<String> = readers
        .into_iter()
        .flat_map(|r| r.join().unwrap())
        .collect();
    drop(d_log);
    let mut last = None;
    for pass in 0..2 {
        for ready in [&w, &d] {
            if let Ok(done) = bounded_commit(&rig, ready.token, &format!("mixed final {pass}")) {
                last = tree_of(&rig, &done, "mixed final");
            }
        }
    }
    let tree = last.expect("a final Commit");
    println!(
        "WB3 mixed: 30 rounds in {:?}; ok {ok} refused {refused}; reads {} reader errors {}; final w.log {} d.log {}; stale {stale:#?}; torn {torn:#?}; other {other:#?}",
        started.elapsed(),
        reads.load(Ordering::SeqCst),
        errors.load(Ordering::SeqCst),
        file(&tree, "w.log").len(),
        file(&tree, "d.log").len()
    );
    let mut problems = Vec::new();
    problems.extend(other);
    problems.extend(stale);
    problems.extend(torn);
    if file(&tree, "w.log") != expected('W', written[0]).as_slice() {
        problems.push("final w.log incomplete".into());
    }
    if file(&tree, "d.log") != expected('D', written[1]).as_slice() {
        problems.push("final d.log incomplete".into());
    }
    rig.harness.unmount(&w);
    rig.harness.unmount(&d);
    assert!(problems.is_empty(), "mixed Workspaces: {problems:#?}");
    rig.finish();
}
