//! "Published, not installed": a writeback Workspace's merged Commit whose
//! install met a kernel reference that arrived after the held check. The
//! Commit stays published, the Workspace keeps the old base. Attacks: keep
//! writing through the late descriptor, close it, then a Commit, a normal
//! unmount, or a discard unmount. No byte the kernel accepted may be lost
//! without a report, none duplicated, and the Workspace must not be left
//! with no way out but a forced unmount.
use crate::{
    bounded_commit, bounded_unmount, count, file, live_conflict, outcome, put, rig, rig::root, rw,
    timed_commit, tree_of,
};
use layerfs_protocol::daemon::{ReadyMount, Reply};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::{mpsc, Arc, Barrier},
    time::{Duration, Instant},
};

const RACE: usize = 110;
const MERGED: &[u8] = b"base\nmerged-append\n";

fn race_tree(source: &std::path::Path) {
    fs::create_dir(source.join("race")).unwrap();
    for n in 0..RACE {
        fs::write(source.join(format!("race/f{n:03}")), b"base\n").unwrap();
    }
}

struct Deferred {
    a: ReadyMount,
    fd: File,
    target: PathBuf,
    name: String,
}

/// Rounds of: a fresh writeback Workspace A with one unrelated change; the
/// default Workspace B appends to `race/fNNN` and commits; A commits while a
/// thread opens A's `race/fNNN` (read-write, append) after a delay. The
/// delays close in on the boundary between a lookup early enough to be
/// refused before the publication and one late enough to merge: the window
/// sought lies between them, and a fixed spread of delays meets it rarely.
/// Returns the first round whose Commit was published but not installed,
/// with the late descriptor still open.
fn defer(rig: &rig::Rig, b: &ReadyMount, budget: Duration) -> Option<Deferred> {
    let started = Instant::now();
    let mut span = Duration::from_millis(20);
    // Delays known to be too early (refused) and too late (merged).
    let (mut early, mut late) = (Duration::ZERO, None::<Duration>);
    let (mut merged, mut refused) = (0, 0);
    for n in 0..RACE {
        if started.elapsed() > budget {
            break;
        }
        let a = rig.mount_writeback(10 + n as u8);
        put(&rw(&root(&a).join(format!("scratch{n:03}"))), 0, b"a");
        {
            let mut f = OpenOptions::new()
                .append(true)
                .open(root(b).join(format!("race/f{n:03}")))
                .unwrap();
            f.write_all(b"merged-append\n").unwrap();
        }
        let (pushed, _) = timed_commit(rig, b.token, "B");
        assert!(pushed.is_ok(), "B round {n}: {}", outcome(&pushed));
        let name = format!("race/f{n:03}");
        let target = root(&a).join(&name);
        // Round 0 measures the span; then the midpoint of what is still
        // open, with a scattered offset so noise does not pin it.
        let open = late.unwrap_or(span.mul_f64(1.3)).saturating_sub(early);
        let delay = if n == 0 {
            Duration::ZERO
        } else {
            early + open.mul_f64(0.3 + ((n * 37) % 40) as f64 / 100.0)
        };
        let go = Arc::new(Barrier::new(2));
        let (send, seen) = mpsc::channel();
        let opener = {
            let (go, target) = (go.clone(), target.clone());
            std::thread::spawn(move || {
                go.wait();
                std::thread::sleep(delay);
                let _ = send.send(
                    OpenOptions::new()
                        .read(true)
                        .append(true)
                        .open(&target)
                        .unwrap(),
                );
            })
        };
        go.wait();
        let (first, took) = timed_commit(rig, a.token, "A");
        if n == 0 {
            span = took.max(Duration::from_millis(5));
        }
        opener.join().unwrap();
        let fd = seen.recv_timeout(Duration::from_secs(5)).unwrap();
        match live_conflict(&first) {
            Some(true) => {
                println!(
                    "WB2 defer: round {n} published, not installed (delay {delay:?}, span {span:?}) after {merged} merged, {refused} refused"
                );
                return Some(Deferred {
                    a,
                    fd,
                    target,
                    name,
                });
            }
            Some(false) => {
                refused += 1;
                early = early.max(delay);
            }
            None => {
                assert!(first.is_ok(), "round {n}: {}", outcome(&first));
                merged += 1;
                late = Some(late.map_or(delay, |late| late.min(delay)));
            }
        }
        // Noise closed the interval: open it again around its middle.
        if let Some(bound) = late {
            if bound <= early + Duration::from_micros(100) {
                let middle = (early + bound) / 2;
                early = middle.saturating_sub(Duration::from_micros(600));
                late = Some(middle + Duration::from_micros(600));
            }
        }
        drop(fd);
        let gone = rig.harness.try_unmount(a.token);
        assert!(gone.is_ok(), "round {n} discard: {}", outcome(&gone));
    }
    println!("WB2 defer: NOT REACHED in {RACE} rounds: merged {merged} refused {refused}");
    None
}

fn setup(label: &str) -> (rig::Rig, ReadyMount, Deferred) {
    let rig = rig::Rig::built(label, race_tree);
    let b = rig.mount(2);
    let deferred = defer(&rig, &b, Duration::from_secs(60))
        .unwrap_or_else(|| panic!("NOT_REACHED: no published-not-installed round"));
    (rig, b, deferred)
}

/// After the deferral: two appends through the late descriptor (one while
/// still open across a Commit, one after), close, Commit. Every successful
/// Commit after the close must hold base, the merged append and both late
/// appends exactly once; a conflict must keep both sides in the view. A
/// Workspace that refuses every Commit after the descriptor is closed is
/// stuck.
#[test]
fn deferred_then_write_close_commit() {
    let (rig, b, d) = setup("wb2-pni-commit");
    let mut fd = d.fd;
    println!(
        "WB2 pni_commit: view after deferral {} bytes",
        fs::metadata(&d.target).unwrap().len()
    );
    fd.write_all(b"A-late-1\n").unwrap();
    let open = bounded_commit(&rig, d.a.token, "pni_commit: descriptor open");
    fd.write_all(b"A-late-2\n").unwrap();
    drop(fd);
    let mut answers = vec![outcome(&open)];
    let mut good = None;
    for attempt in 0..3 {
        let done = bounded_commit(
            &rig,
            d.a.token,
            &format!("pni_commit: after close #{attempt}"),
        );
        answers.push(outcome(&done));
        if let Ok(done) = done {
            good = Some(done);
            break;
        }
    }
    let view = fs::read(&d.target).unwrap();
    println!(
        "WB2 pni_commit: A view {:?}; history {} records",
        String::from_utf8_lossy(&view),
        rig.history().records.len()
    );
    let Some(done) = good else {
        panic!(
            "STUCK: after the late descriptor closed, every Commit refused: {answers:#?}; A view {:?}",
            String::from_utf8_lossy(&view)
        );
    };
    match tree_of(&rig, &done, "pni_commit") {
        None => {
            for part in [&b"merged-append"[..], b"A-late-1", b"A-late-2"] {
                assert_eq!(count(&view, part), 1, "conflicted view {view:?}");
            }
        }
        Some(tree) => {
            let log = file(&tree, &d.name);
            for part in [
                &b"base\n"[..],
                b"merged-append\n",
                b"A-late-1\n",
                b"A-late-2\n",
            ] {
                assert_eq!(
                    count(log, part),
                    1,
                    "{part:?} in committed {:?}",
                    String::from_utf8_lossy(log)
                );
            }
        }
    }
    let _ = rig.harness.try_unmount(d.a.token);
    rig.harness.unmount(&b);
    rig.finish();
}

/// After the deferral: one append through the late descriptor, close, then a
/// normal unmount. It must not answer `Unmounted` with the append
/// uncommitted; it reports Dirty or refuses, and the Workspace must then be
/// committable or discardable.
#[test]
fn deferred_then_write_close_normal_unmount() {
    let (rig, b, d) = setup("wb2-pni-unmount");
    let mut fd = d.fd;
    fd.write_all(b"A-late\n").unwrap();
    drop(fd);
    let first = bounded_unmount(&rig, d.a.token, false, "pni_unmount: normal");
    let gone = matches!(&first, Ok(done) if matches!(done.reply, Reply::Unmounted(_)));
    assert!(
        !gone,
        "a normal unmount detached with the late append uncommitted"
    );
    let commit = bounded_commit(&rig, d.a.token, "pni_unmount: Commit after the refusal");
    let discard = bounded_unmount(&rig, d.a.token, true, "pni_unmount: discard");
    let discarded = matches!(&discard, Ok(done) if matches!(done.reply, Reply::Unmounted(_)));
    if !discarded {
        let forced = rig.harness.try_force(d.a.token, true);
        println!("WB2 pni_unmount: forced -> {}", outcome(&forced));
    }
    rig.harness.unmount(&b);
    assert!(
        commit.is_ok() || discarded,
        "STUCK: normal unmount {}, Commit {}, discard unmount {}",
        outcome(&first),
        outcome(&commit),
        outcome(&discard)
    );
    rig.finish();
}

/// After the deferral: one append through the late descriptor, close, then a
/// discard unmount. Discarding uncommitted changes must end the Workspace.
#[test]
fn deferred_then_write_close_discard_unmount() {
    let (rig, b, d) = setup("wb2-pni-discard");
    let mut fd = d.fd;
    fd.write_all(b"A-late\n").unwrap();
    drop(fd);
    let first = bounded_unmount(&rig, d.a.token, true, "pni_discard: discard");
    let gone = matches!(&first, Ok(done) if matches!(done.reply, Reply::Unmounted(_)));
    // The published merge must be in the Branch whatever the unmount did.
    let head = rig.history().records[0].root;
    let tree = rig.published(head);
    let log = file(&tree, &d.name).to_vec();
    if !gone {
        let forced = rig.harness.try_force(d.a.token, true);
        println!("WB2 pni_discard: forced -> {}", outcome(&forced));
    }
    rig.harness.unmount(&b);
    assert_eq!(log, MERGED, "head after deferral");
    assert!(gone, "STUCK: discard unmount refused: {}", outcome(&first));
    rig.finish();
}
