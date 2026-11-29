//! From outside: a merged Commit of a writeback Workspace must not leave
//! the kernel with a cached size or pages the merge changed. Attacks: an
//! `O_APPEND` descriptor held over a merge of its file, and a first lookup
//! of a merged file racing the Commit's install.
use crate::{bounded_commit, file, put, rig, rig::root, rw, tree_of};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    sync::{mpsc, Arc, Barrier},
    time::{Duration, Instant},
};

/// A writeback Workspace holds an `O_APPEND` descriptor of `debug.log` and
/// changes another file; another Workspace appends to `debug.log` and
/// commits. The merge must refuse while the file is referenced; an append
/// through the held descriptor afterwards must never overwrite the other
/// Workspace's bytes in any later successful Commit.
#[test]
fn append_descriptor_over_merge() {
    let rig = rig::Rig::new("wbf-append-merge");
    let a = rig.mount_writeback(1);
    let b = rig.mount(2);
    let log_a = root(&a).join("debug.log");
    let mut held = OpenOptions::new().append(true).open(&log_a).unwrap();
    put(&rw(&root(&a).join("a-only.txt")), 0, b"a change");
    {
        let mut log_b = OpenOptions::new()
            .append(true)
            .open(root(&b).join("debug.log"))
            .unwrap();
        log_b.write_all(b"from B\n").unwrap();
    }
    crate::commit_ok(&rig, b.token, "B appends and commits");
    let first = bounded_commit(&rig, a.token, "A merges with debug.log referenced");
    match &first {
        Ok(done) => {
            let tree = tree_of(&rig, done, "A merge");
            let view = fs::read(&log_a).unwrap();
            panic!(
                "merge installed over a referenced file: committed {:?}, A's kernel view {:?}",
                String::from_utf8_lossy(file(&tree, "debug.log")),
                String::from_utf8_lossy(&view)
            );
        }
        Err(failure) => {
            let text = format!("{failure:?}");
            assert!(
                text.contains("LiveConflict") || text.contains("Busy"),
                "{text}"
            );
        }
    }
    held.write_all(b"from A late\n").unwrap();
    drop(held);
    let second = bounded_commit(&rig, a.token, "A after its own append");
    match second {
        // Both appends landed at the same offset: a content conflict, with
        // nothing published and both sides kept in A's view.
        Ok(done) if matches!(done.reply, layerfs_protocol::daemon::Reply::Conflict(_)) => {
            let view = String::from_utf8_lossy(&fs::read(&log_a).unwrap()).into_owned();
            assert!(
                view.contains("from B") && view.contains("from A late"),
                "a conflicted merge lost bytes in the view: {view:?}"
            );
            println!("WB_FAULT append_merge: second conflicted, view {view:?}");
        }
        Ok(done) => {
            let tree = tree_of(&rig, &done, "A second");
            let log = String::from_utf8_lossy(file(&tree, "debug.log")).into_owned();
            assert!(
                log.contains("from B") && log.contains("from A late"),
                "a successful Commit lost bytes: {log:?}"
            );
        }
        Err(failure) => println!("WB_FAULT append_merge: second refused {failure:?}"),
    }
    rig.harness.try_unmount(a.token).unwrap();
    rig.harness.unmount(&b);
    rig.finish();
}

const RACE: usize = 90;

fn race_tree(source: &std::path::Path) {
    rig::base_tree(source);
    fs::create_dir(source.join("race")).unwrap();
    for n in 0..RACE {
        fs::write(source.join(format!("race/f{n:02}")), b"base\n").unwrap();
    }
}

/// Per round: a fresh writeback Workspace A with one unrelated change, then
/// B appends to `race/fNN` and commits, then A commits (a merge that changes
/// `race/fNN`, which A never looked up) while another thread makes A's first
/// lookup of `race/fNN` after a swept delay. If A's Commit merges, A's
/// kernel must then show the merged size and bytes; a lookup that lands
/// between the held check and the install would cache the old size, which a
/// writeback mount never refreshes.
#[test]
fn first_lookup_races_merge_install() {
    let rig = rig::Rig::built("wbf-lookup-race", race_tree);
    let b = rig.mount(2);
    let mut span = Duration::from_millis(30);
    let (mut merged, mut refused, mut stale) = (0, 0, Vec::new());
    for n in 0..RACE {
        let a = rig.mount_writeback(10 + n as u8);
        put(&rw(&root(&a).join(format!("scratch{n:02}"))), 0, b"a");
        {
            let mut f = OpenOptions::new()
                .append(true)
                .open(root(&b).join(format!("race/f{n:02}")))
                .unwrap();
            f.write_all(b"merged-append\n").unwrap();
        }
        let pushed = bounded_commit(&rig, b.token, &format!("B round {n}"));
        assert!(pushed.is_ok(), "B round {n}: {pushed:?}");
        let target = root(&a).join(format!("race/f{n:02}"));
        let delay = span.mul_f64(n as f64 / RACE as f64 * 1.3);
        let go = Arc::new(Barrier::new(2));
        let (send, seen) = mpsc::channel();
        let looker = {
            let go = go.clone();
            let target = target.clone();
            std::thread::spawn(move || {
                go.wait();
                std::thread::sleep(delay);
                let _ = send.send(fs::metadata(&target).map(|m| m.len()).ok());
            })
        };
        go.wait();
        let started = Instant::now();
        let done = bounded_commit(&rig, a.token, &format!("A round {n}"));
        if n == 0 {
            span = started.elapsed().max(Duration::from_millis(5));
        }
        looker.join().unwrap();
        let during = seen.recv_timeout(Duration::from_secs(5)).unwrap();
        match done {
            Ok(_) => {
                merged += 1;
                let size = fs::metadata(&target).unwrap().len();
                let bytes = fs::read(&target).unwrap();
                if size != 19 || bytes != b"base\nmerged-append\n" {
                    println!(
                        "WB_FAULT lookup_race STALE round {n} delay {delay:?}: during {during:?} after {size} bytes {:?}",
                        String::from_utf8_lossy(&bytes)
                    );
                    // What a later append through the stale view commits.
                    {
                        let mut f = OpenOptions::new().append(true).open(&target).unwrap();
                        f.write_all(b"A-after\n").unwrap();
                    }
                    let after = bounded_commit(&rig, a.token, "append over stale view");
                    if let Ok(done) = &after {
                        let tree = tree_of(&rig, done, "stale append");
                        println!(
                            "WB_FAULT lookup_race STALE round {n}: committed after append {:?}, A view {:?}",
                            String::from_utf8_lossy(file(&tree, &format!("race/f{n:02}"))),
                            String::from_utf8_lossy(&fs::read(&target).unwrap())
                        );
                    } else {
                        println!("WB_FAULT lookup_race STALE round {n}: append commit {after:?}");
                    }
                    stale.push(format!(
                        "round {n} delay {delay:?}: size during {during:?}, after {size}, bytes {:?}",
                        String::from_utf8_lossy(&bytes)
                    ));
                }
            }
            Err(failure) => {
                let text = format!("{failure:?}");
                assert!(
                    text.contains("LiveConflict") || text.contains("Busy"),
                    "{text}"
                );
                refused += 1;
            }
        }
        rig.harness.try_unmount(a.token).unwrap();
    }
    println!(
        "WB_FAULT lookup_race: span {span:?} merged {merged} refused {refused} stale {}",
        stale.len()
    );
    assert!(
        stale.is_empty(),
        "stale kernel view after merge: {stale:#?}"
    );
    rig.harness.unmount(&b);
    rig.finish();
}
