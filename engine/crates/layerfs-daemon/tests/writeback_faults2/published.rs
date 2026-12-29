//! "Published, not installed": a writeback Workspace's merged Commit whose
//! install met a kernel reference that arrived after the held check. The
//! Commit stays published, the Workspace keeps the old base. Attacks: keep
//! writing through the late descriptor, close it, then a Commit, a normal
//! unmount, or a discard unmount. No byte the kernel accepted may be lost
//! without a report, none duplicated, and the Workspace must not be left
//! with no way out but a forced unmount.
use crate::{
    bounded_commit, bounded_unmount, commit_ok, count, file, outcome, put, rig, rig::root, rw,
    tree_of,
};
use layerfs_protocol::daemon::{CommitControl, ReadyMount, Reply, Request};
use layerfs_store_service::telemetry::{mark_phases, Recording};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::PathBuf,
    sync::mpsc,
    time::Duration,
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

/// A fresh writeback Workspace A with one unrelated change; the default
/// Workspace B appends to `race/f000` and publishes; then A commits. When
/// A's Commit starts its `install` phase, its publication is complete: the
/// phase observer opens A's `race/f000` (read-write, append) there and keeps
/// the descriptor through the install's second check of live references, so
/// the Commit is published but not installed every time (#925, #970).
/// Returned with the late descriptor still open.
fn defer(rig: &rig::Rig, b: &ReadyMount) -> Deferred {
    let a = rig.mount_writeback(10);
    put(&rw(&root(&a).join("scratch000")), 0, b"a");
    let name = "race/f000".to_owned();
    {
        let mut f = OpenOptions::new()
            .append(true)
            .open(root(b).join(&name))
            .unwrap();
        f.write_all(b"merged-append\n").unwrap();
    }
    commit_ok(rig, b.token, "B publishes the append");
    let target = root(&a).join(&name);
    let late_target = target.clone();
    let service = rig.harness.service.clone();
    let token = a.token;
    let (opened, descriptor) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    std::thread::spawn(move || {
        let _recording = Recording::start();
        let opened = std::cell::Cell::new(Some(opened));
        mark_phases(Some(Box::new(move |phase, end| {
            if phase != "install" || end {
                return;
            }
            if let Some(opened) = opened.take() {
                // A failed open is reported on the calling thread.
                let _ = opened.send(
                    OpenOptions::new()
                        .read(true)
                        .append(true)
                        .open(&late_target),
                );
            }
        })));
        let done = service.execute_control(&Request::Commit(CommitControl {
            caller: None,
            token,
            force: false,
            message: None,
            expected: None,
        }));
        mark_phases(None);
        let _ = finished.send(done);
    });
    let first = result
        .recv_timeout(Duration::from_secs(30))
        .expect("A's Commit did not return");
    let fd = descriptor
        .try_recv()
        .unwrap_or_else(|_| panic!("A's Commit reached no install phase: {}", outcome(&first)))
        .expect("open the merge-changed file before install");
    assert!(
        matches!(&first, Ok(done) if matches!(done.reply, Reply::MergeFolded(_))),
        "A must publish but defer installation: {}",
        outcome(&first)
    );
    println!("WB2 defer: published, not installed");
    Deferred {
        a,
        fd,
        target,
        name,
    }
}

fn setup(label: &str) -> (rig::Rig, ReadyMount, Deferred) {
    let rig = rig::Rig::built(label, race_tree);
    let b = rig.mount(2);
    let deferred = defer(&rig, &b);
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
