//! From outside: a merged Commit of a writeback Workspace must not leave
//! the kernel with a cached size or pages the merge changed. Attacks: an
//! `O_APPEND` descriptor held over a merge of its file. A first lookup that
//! races the Commit's install is in `writeback/merge.rs`.
use crate::{bounded_commit, file, put, rig, rig::root, rw, tree_of};
use std::{
    fs::{self, OpenOptions},
    io::Write,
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
