//! The drain skips an open file that has no name left (it is not
//! committed). A file whose directory was renamed in the Workspace is found
//! by the kernel's own name chain at its current name, while it stays open.
//! One whose directory a merge renamed, which no kernel name reaches any
//! more, is found by its live-view name.
//! Hard links, renames of the file, deep paths and hostile names are in the
//! `writeback_faults` area.
#![cfg(target_os = "linux")]
use crate::rig::{bash_in, passed, root, Rig};
use crate::{file, published, published_any, same_bytes};
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::FileExt,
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

/// The file is held open with dirty pages while another Workspace renames
/// its directory and the merge installs here: the kernel's name for it
/// (`src/a.rs`) no longer walks, so the drain names it from the live view
/// (`lib/a.rs`), and the bytes written after the merge land there.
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
