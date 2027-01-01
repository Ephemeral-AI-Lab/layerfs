//! The drain skips an open file that has no name left (it is not
//! committed). A file whose directory was renamed, in the Workspace or by a
//! merge, is found by the kernel's own name chain at its current name, while it
//! stays open. One that lost the name it was opened by, and has another that
//! nobody looked up, is found by its live-view name.
//! Hard links, renames of the file, deep paths and hostile names are in the
//! `writeback_faults` area.
#![cfg(target_os = "linux")]
use crate::hold_dirty::hold_dirty_pages;
use crate::reply_gate::{hold_next, WRITE};
use crate::rig::{bash_in, passed, root, Rig};
use crate::writer::Writer;
use crate::{file, published, published_any, revision, same_bytes};
use layerfs_protocol::daemon::{CommitControl, Request};
use nix::mount::{mount, umount2, MntFlags, MsFlags};
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::FileExt,
    sync::mpsc,
    thread,
    time::Duration,
};

#[test]
fn an_unlinked_open_file_is_skipped() {
    let rig = Rig::built("wb-unlinked", |source| {
        fs::write(source.join("a"), b"a").unwrap();
    });
    let ready = rig.mount_writeback(1);
    let path = root(&ready).join("scratch");
    let open = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&path)
        .unwrap();
    open.write_all_at(b"never committed", 0).unwrap();
    fs::remove_file(&path).unwrap();
    let done = rig.commit(ready.token).expect("the drain skips it");
    let tree = published_any(&rig, &done, "unlinked");
    assert!(!tree.contains_key(b"scratch".as_slice()));
    drop(open);
    rig.unmount(&ready);
    rig.finish();
}

#[test]
fn a_file_under_a_renamed_directory_is_drained_at_its_current_name() {
    let rig = Rig::built("wb-renamed", |source| {
        fs::create_dir(source.join("dir")).unwrap();
        fs::write(source.join("dir/file"), b"base").unwrap();
    });
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let open = OpenOptions::new()
        .write(true)
        .open(mount.join("dir/file"))
        .unwrap();
    open.write_all_at(b"BASE", 0).unwrap();
    fs::rename(mount.join("dir"), mount.join("moved")).unwrap();
    let tree = published(&rig, ready.token, "renamed directory, file open");
    same_bytes(file(&tree, "moved/file"), b"BASE", "moved file");
    assert!(!tree.contains_key(b"dir/file".as_slice()));
    open.write_all_at(b"MORE", 4).unwrap();
    let tree = published(&rig, ready.token, "written again, still open");
    same_bytes(file(&tree, "moved/file"), b"BASEMORE", "moved file");
    drop(open);
    rig.unmount(&ready);
    rig.finish();
}

/// Two open files lost the names they were opened by and have another each, and
/// something is mounted over the first. The drain names both from the live view, is refused at the
/// first and must not touch the second: an `fsync` whose answer nobody records
/// could consume a write-out error for good. The reply to the next write-out is
/// held, so a drain that went on would not answer.
///
/// Each file has a directory of its own. To mount over the first the kernel
/// looks its new directory up, and a file beside it would have a kernel name
/// again: the drain would rightly write it out before it asks the live view.
///
/// Another process holds the files open (`writer.rs`).
#[test]
fn a_refused_drain_leaves_the_files_after_it_alone() {
    let rig = Rig::built("wb-refused", |source| {
        for (directory, file) in [("first", "a"), ("second", "b")] {
            fs::create_dir(source.join(directory)).unwrap();
            // Deeper than the other name: the base is searched from its root.
            fs::create_dir_all(source.join("opened/by").join(file)).unwrap();
            fs::write(source.join("opened/by").join(file).join(file), file).unwrap();
            fs::hard_link(
                source.join("opened/by").join(file).join(file),
                source.join(directory).join(file),
            )
            .unwrap();
        }
        fs::write(source.join("other"), b"other").unwrap();
    });
    let ready = rig.mount_writeback(1);
    let other = rig.mount(2);
    let mut writer = Writer::open(root(&ready), &["opened/by/a/a", "opened/by/b/b"]);
    writer.write(0, 1, "1");
    writer.write(1, 1, "1");
    for file in ["opened/by/a/a", "opened/by/b/b"] {
        fs::remove_file(root(&ready).join(file)).unwrap();
    }
    // The kernel may write a dirty page out whenever it weighs the mount.
    let held = hold_dirty_pages(root(&ready)).expect("dirty-page setup");
    let before = revision(&rig, ready.token);
    writer.write(0, 2, "2");
    writer.write(1, 2, "2");
    let covered = root(&ready).join("first/a");
    let over = root(&other).join("other");
    mount(
        Some(&over),
        &covered,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .unwrap();

    let hold = hold_next(WRITE);
    let (service, token) = (rig.harness.service.clone(), ready.token);
    let (tell, answer) = mpsc::channel();
    thread::spawn(move || {
        let _ = tell.send(service.execute_control(&Request::Commit(
            CommitControl {
                caller: None,
                token,
                force: false,
                message: None,
                expected: None,
            },
            None,
        )));
    });
    let refused = answer.recv_timeout(Duration::from_secs(5));
    let after = revision(&rig, ready.token);
    drop(hold);
    umount2(&covered, MntFlags::MNT_DETACH).unwrap();
    let refused = refused.expect("the refused drain touched the file after it");
    let reason = format!("{:?}", refused.expect_err("first/a is not reached"));
    assert!(reason.contains("by its live name /first/a"), "{reason}");
    if held.is_some() {
        assert_eq!(after, before, "nothing written out");
    }

    let tree = published(&rig, ready.token, "nothing mounted over it any more");
    same_bytes(file(&tree, "first/a"), b"a12", "the first file");
    same_bytes(file(&tree, "second/b"), b"b12", "the second file");
    drop(writer);
    drop(held);
    rig.unmount(&ready);
    rig.unmount(&other);
    rig.finish();
}

/// The file is held open with dirty pages while another Workspace renames
/// its directory and the merge installs here: the drain finds it where it is
/// now (`lib/a.rs`), and the bytes written after the merge land there.
#[test]
fn a_file_whose_directory_a_merge_renamed_is_drained_by_its_live_name() {
    let rig = Rig::built("wb-merge-renamed", |source| {
        fs::create_dir(source.join("src")).unwrap();
        fs::write(source.join("src/a.rs"), b"fn a() {}\n").unwrap();
    });
    let ready = rig.mount_writeback(1);
    let other = rig.mount(2);
    let open = OpenOptions::new()
        .write(true)
        .open(root(&ready).join("src/a.rs"))
        .unwrap();
    open.write_all_at(b"// one\n", 10).unwrap();
    passed(
        &bash_in(crate::mounted::COMMAND, root(&other), "mv src lib"),
        "another Workspace renames src to lib",
    );
    rig.committed(other.token, "the other Workspace publishes the rename");
    let done = rig.commit(ready.token).expect("merged with the rename");
    let tree = published_any(&rig, &done, "merged rename");
    same_bytes(file(&tree, "lib/a.rs"), b"fn a() {}\n// one\n", "first");
    assert!(!tree.contains_key(b"src/a.rs".as_slice()));
    open.write_all_at(b"// two\n", 17).unwrap();
    let tree = published(&rig, ready.token, "written after the merge, still open");
    same_bytes(
        file(&tree, "lib/a.rs"),
        b"fn a() {}\n// one\n// two\n",
        "bytes after the merge",
    );
    drop(open);
    rig.unmount(&ready);
    rig.unmount(&other);
    rig.finish();
}
