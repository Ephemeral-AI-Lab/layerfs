//! A merged Commit of a writeback Workspace refuses
//! `LiveConflict` (`Busy`) while the kernel holds open a regular file the
//! merge changes; the same merge with no kernel reference installs, and the
//! view shows the merged bytes and size. A file the kernel references only
//! through cached names is released first (entry invalidation), so the
//! merge installs. A first lookup that lands after the held check is caught
//! by the install itself: the Commit is published, the Workspace not
//! advanced, and its next Commit installs it.
#![cfg(target_os = "linux")]
use crate::rig::{bash_in, passed, root, Rig};
use crate::{file, published_any, same_bytes};
use layerfs_daemon::workspace::Failure;
use layerfs_protocol::daemon::Reply;
use layerfs_store_service::store::CommitError;
use std::{
    fs,
    io::Write,
    sync::{mpsc, Arc, Barrier},
    time::Duration,
};

const COMMAND: u32 = crate::mounted::COMMAND;

#[test]
fn a_merge_changing_a_referenced_file_refuses_and_an_unreferenced_one_installs() {
    let rig = Rig::built("wb-merge", |source| {
        fs::write(source.join("log"), b"L1\n").unwrap();
    });
    let referenced = rig.mount_writeback(1);
    let unreferenced = rig.mount_writeback(2);
    let other = rig.mount(3);
    // The kernel of the first Workspace holds the file open.
    let held = fs::File::open(root(&referenced).join("log")).unwrap();
    for (ready, name) in [(&referenced, "from-a"), (&unreferenced, "from-b")] {
        fs::write(root(ready).join(name), name).unwrap();
    }
    passed(
        &bash_in(COMMAND, root(&other), "printf 'L2\\n' >> log"),
        "another Workspace appends",
    );
    rig.committed(other.token, "the other Workspace publishes L2");

    match rig.commit(referenced.token) {
        Err(Failure::Commit(failed)) => match &failed.error {
            CommitError::LiveConflict { paths } => {
                assert_eq!(paths, &vec!["/log".to_owned()], "{failed:?}")
            }
            other => panic!("{other:?}"),
        },
        other => panic!("the referenced merge must refuse: {other:?}"),
    }

    drop(held);
    let done = rig.commit(unreferenced.token).expect("unreferenced merge");
    assert!(
        matches!(
            done.reply,
            Reply::Committed {
                merged: Some(_),
                folded: false,
                ..
            }
        ),
        "{:?}",
        done.reply
    );
    let tree = published_any(&rig, &done, "merged");
    same_bytes(file(&tree, "log"), b"L1\nL2\n", "published log");
    let log = root(&unreferenced).join("log");
    assert_eq!(fs::metadata(&log).unwrap().len(), 6, "merged size in view");
    same_bytes(
        &fs::read(&log).unwrap(),
        b"L1\nL2\n",
        "merged bytes in view",
    );
    rig.unmount(&referenced);
    rig.unmount(&unreferenced);
    rig.unmount(&other);
    rig.finish();
}

/// The kernel looked the file up and closed it: its cached entry is
/// invalidated before the check, the reference goes, and the merge
/// installs with the merged size visible through the same mount.
#[test]
fn a_file_referenced_only_by_cached_names_is_released_and_the_merge_installs() {
    let rig = Rig::built("wb-release", |source| {
        fs::write(source.join("log"), b"L1\n").unwrap();
    });
    let looked = rig.mount_writeback(1);
    let other = rig.mount(2);
    let log = root(&looked).join("log");
    assert_eq!(fs::metadata(&log).unwrap().len(), 3);
    assert_eq!(fs::read(&log).unwrap(), b"L1\n".to_vec());
    fs::write(root(&looked).join("mine"), b"mine").unwrap();
    passed(
        &bash_in(COMMAND, root(&other), "printf 'L2\\n' >> log"),
        "another Workspace appends",
    );
    rig.committed(other.token, "the other Workspace publishes L2");
    let done = rig.commit(looked.token).expect("released merge");
    assert!(
        matches!(
            done.reply,
            Reply::Committed {
                merged: Some(_),
                folded: false,
                ..
            }
        ),
        "{:?}",
        done.reply
    );
    assert_eq!(fs::metadata(&log).unwrap().len(), 6, "merged size in view");
    same_bytes(
        &fs::read(&log).unwrap(),
        b"L1\nL2\n",
        "merged bytes in view",
    );
    rig.unmount(&looked);
    rig.unmount(&other);
    rig.finish();
}

const RACE: usize = 200;

/// Per round a fresh writeback Workspace merges a file another Workspace
/// appended to while a thread makes its first lookup of that file after a
/// swept delay. Whatever the Commit answers, the view never shows the old
/// size after it. A refusal after the publication (the lookup landed after
/// the held check) leaves the Commit published and the Workspace behind;
/// its next Commit installs it, and the view then shows the merged file.
#[test]
fn a_lookup_after_the_held_check_defers_the_install_to_the_next_commit() {
    let rig = Rig::built("wb-late-lookup", |source| {
        fs::create_dir(source.join("race")).unwrap();
        for n in 0..RACE {
            fs::write(source.join(format!("race/f{n:02}")), b"base\n").unwrap();
        }
    });
    let other = rig.mount(2);
    let (mut deferred, mut refused, mut merged) = (0, 0, 0);
    let mut span = Duration::from_millis(20);
    for n in 0..RACE {
        let ready = rig.mount_writeback(10 + n as u8);
        fs::write(root(&ready).join(format!("scratch{n:02}")), b"a").unwrap();
        {
            let mut appended = fs::OpenOptions::new()
                .append(true)
                .open(root(&other).join(format!("race/f{n:02}")))
                .unwrap();
            appended.write_all(b"merged-append\n").unwrap();
        }
        rig.commit(other.token)
            .expect("the other Workspace appends");
        let target = root(&ready).join(format!("race/f{n:02}"));
        let delay = span.mul_f64(n as f64 / RACE as f64 * 1.3);
        let go = Arc::new(Barrier::new(2));
        let (send, seen) = mpsc::channel();
        let looker = {
            let (go, target) = (go.clone(), target.clone());
            std::thread::spawn(move || {
                go.wait();
                std::thread::sleep(delay);
                let _ = send.send(fs::metadata(&target).map(|m| m.len()).ok());
            })
        };
        go.wait();
        let started = std::time::Instant::now();
        let first = rig.commit(ready.token);
        if n == 0 {
            span = started.elapsed().max(Duration::from_millis(5));
        }
        looker.join().unwrap();
        seen.recv_timeout(Duration::from_secs(5)).unwrap();
        match first {
            Ok(done)
                if matches!(
                    done.reply,
                    Reply::Committed {
                        merged: Some(_),
                        folded: true,
                        ..
                    }
                ) =>
            {
                deferred += 1;
                let next = rig.commit(ready.token);
                assert!(
                    matches!(&next, Ok(done) if matches!(done.reply, Reply::Committed { merged: None, folded: false, .. } | Reply::Committed { merged: Some(_), folded: false, .. })),
                    "after the late lookup: {next:?}"
                );
                assert_eq!(fs::metadata(&target).unwrap().len(), 19, "round {n}");
                same_bytes(
                    &fs::read(&target).unwrap(),
                    b"base
merged-append
",
                    &format!("round {n}, after fold"),
                );
            }
            Ok(_) => {
                merged += 1;
                // Merged and installed: the view is the merge at once.
                assert_eq!(fs::metadata(&target).unwrap().len(), 19, "round {n}");
                same_bytes(
                    &fs::read(&target).unwrap(),
                    b"base\nmerged-append\n",
                    &format!("round {n}, at once"),
                );
            }
            Err(Failure::Commit(failed)) => {
                assert!(
                    matches!(failed.error, CommitError::LiveConflict { .. }),
                    "{failed:?}"
                );
                if failed.published.is_some() {
                    deferred += 1;
                    let next = rig.commit(ready.token);
                    assert!(next.is_ok(), "the deferred install: {next:?}");
                } else {
                    refused += 1;
                }
            }
            Err(other) => panic!("round {n}: {other:?}"),
        }
        // Published or deferred-and-installed: the view is the merge.
        if !matches!(rig.commit(ready.token), Err(Failure::Commit(_))) {
            assert_eq!(fs::metadata(&target).unwrap().len(), 19, "round {n}");
            same_bytes(
                &fs::read(&target).unwrap(),
                b"base\nmerged-append\n",
                &format!("round {n}"),
            );
        }
        rig.unmount(&ready);
    }
    println!("WB late lookup: merged {merged} deferred {deferred} refused {refused}");
    rig.unmount(&other);
    rig.finish();
}

const CACHED: usize = 40;

/// A merge that changes more files than a refusal names, every one only
/// in the kernel's name cache: each is released, not just the ones the
/// refusal would list, and the merge installs in one Commit.
#[test]
fn a_merge_changing_many_cached_only_files_installs_in_one_commit() {
    let rig = Rig::built("wb-release-many", |source| {
        fs::create_dir(source.join("many")).unwrap();
        for n in 0..CACHED {
            fs::write(source.join(format!("many/f{n:02}")), b"L1\n").unwrap();
        }
    });
    let looked = rig.mount_writeback(1);
    let other = rig.mount(2);
    for n in 0..CACHED {
        let path = root(&looked).join(format!("many/f{n:02}"));
        assert_eq!(fs::read(&path).unwrap(), b"L1\n".to_vec());
    }
    fs::write(root(&looked).join("mine"), b"mine").unwrap();
    passed(
        &bash_in(
            COMMAND,
            root(&other),
            "for f in many/*; do printf 'L2\\n' >> \"$f\"; done",
        ),
        "another Workspace appends to every file",
    );
    rig.committed(other.token, "the other Workspace publishes L2");
    let done = rig
        .commit(looked.token)
        .expect("every cached file released");
    assert!(
        matches!(
            done.reply,
            Reply::Committed {
                merged: Some(_),
                folded: false,
                ..
            }
        ),
        "{:?}",
        done.reply
    );
    for n in 0..CACHED {
        let path = root(&looked).join(format!("many/f{n:02}"));
        assert_eq!(
            fs::metadata(&path).unwrap().len(),
            6,
            "merged size of f{n:02}"
        );
        same_bytes(
            &fs::read(&path).unwrap(),
            b"L1\nL2\n",
            "merged bytes in view",
        );
    }
    rig.unmount(&looked);
    rig.unmount(&other);
    rig.finish();
}
