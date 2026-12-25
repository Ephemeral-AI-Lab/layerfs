//! The drain skips an open file that has no name left (it is not
//! committed). A file whose directory was renamed in the Workspace is found
//! by the kernel's own name chain at its current name, while it stays open.
//! One whose directory a merge renamed, which no kernel name reaches any
//! more, is found by its live-view name.
//! Hard links, renames of the file, deep paths and hostile names are in the
//! `writeback_faults` area.
#![cfg(target_os = "linux")]
use crate::hold_dirty::hold_dirty_pages;
use crate::reply_gate::{hold_next, WRITE};
use crate::rig::{bash_in, passed, root, Rig};
use crate::{file, published, published_any, revision, same_bytes};
use layerfs_protocol::daemon::{CommitControl, Request};
use nix::mount::{mount, umount2, MntFlags, MsFlags};
use std::{
    fs::{self, OpenOptions},
    io::{BufRead, BufReader, Write},
    os::unix::fs::FileExt,
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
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

/// A merge renamed the directories of two open files, and something is mounted
/// over the first. The drain names both from the live view, is refused at the
/// first and must not touch the second: an `fsync` whose answer nobody records
/// could consume a write-out error for good. The reply to the next write-out is
/// held, so a drain that went on would not answer.
///
/// Each file has a directory of its own. To mount over the first the kernel
/// looks its new directory up, and a file beside it would have a kernel name
/// again: the drain would rightly write it out before it asks the live view.
///
/// Another process holds the files open. The drain's thread leaves the
/// descriptors of this one, and closing even a copy of a file's descriptor
/// writes its dirty pages out.
#[test]
fn a_refused_drain_leaves_the_files_after_it_alone() {
    let rig = Rig::built("wb-refused", |source| {
        for (directory, file) in [("one", "a"), ("two", "b")] {
            fs::create_dir(source.join(directory)).unwrap();
            fs::write(source.join(directory).join(file), file).unwrap();
        }
        fs::write(source.join("other"), b"other").unwrap();
    });
    let ready = rig.mount_writeback(1);
    let other = rig.mount(2);
    let mut writer = Writer::spawn(root(&ready));
    writer.writes();
    passed(
        &bash_in(
            crate::mounted::COMMAND,
            root(&other),
            "mv one first && mv two second",
        ),
        "another Workspace renames both directories",
    );
    rig.committed(other.token, "the other Workspace publishes the renames");
    rig.commit(ready.token).expect("merged with the renames");
    // The kernel may write a dirty page out whenever it weighs the mount.
    let held = hold_dirty_pages(root(&ready));
    let before = revision(&rig, ready.token);
    writer.writes();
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
        let _ = tell.send(service.execute_control(&Request::Commit(CommitControl {
            caller: None,
            token,
            force: false,
            message: None,
            expected: None,
        })));
    });
    let refused = answer.recv_timeout(Duration::from_secs(5));
    let after = revision(&rig, ready.token);
    drop(hold);
    umount2(&covered, MntFlags::MNT_DETACH).unwrap();
    let refused = refused.expect("the refused drain touched the file after it");
    let reason = format!("{:?}", refused.expect_err("first/a is not reached"));
    assert!(reason.contains("by its live name /first/a"), "{reason}");
    let dirty = held.as_ref().err();
    assert_eq!(after, before, "nothing written out; not kept: {dirty:?}");

    let tree = published(&rig, ready.token, "nothing mounted over it any more");
    same_bytes(file(&tree, "first/a"), b"a12", "the first file");
    same_bytes(file(&tree, "second/b"), b"b12", "the second file");
    drop(writer);
    drop(held);
    rig.unmount(&ready);
    rig.unmount(&other);
    rig.finish();
}
/// A process that holds `one/a` and `two/b` open and appends one byte to each
/// when asked, "1" and then "2". Dropping it ends it.
struct Writer {
    child: Child,
    ask: ChildStdin,
    lines: mpsc::Receiver<String>,
}
impl Writer {
    const SCRIPT: &'static str = r"
import os, sys
files = [os.open(name, os.O_WRONLY) for name in ('one/a', 'two/b')]
for at in (1, 2):
    sys.stdin.readline()
    for file in files:
        os.pwrite(file, b'%d' % at, at)
    print('written', flush=True)
sys.stdin.read()
";
    fn spawn(directory: &Path) -> Self {
        let mut child = Command::new("python3")
            .args(["-c", Self::SCRIPT])
            .current_dir(directory)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let said = BufReader::new(child.stdout.take().unwrap()).lines();
        let (tell, lines) = mpsc::channel();
        thread::spawn(move || {
            said.map_while(Result::ok)
                .try_for_each(|line| tell.send(line))
        });
        let ask = child.stdin.take().unwrap();
        Self { child, ask, lines }
    }
    fn writes(&mut self) {
        self.ask.write_all(b"\n").unwrap();
        let line = self.lines.recv_timeout(Duration::from_secs(20));
        assert_eq!(line.as_deref(), Ok("written"), "the writer wrote");
    }
}
impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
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
