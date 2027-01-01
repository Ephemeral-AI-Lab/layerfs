//! A Commit while the kernel has not read a change's reply yet. The daemon
//! knows the new name, and the kernel still has the old answer for it: no
//! such file, which it caches, or the file a rename replaces. The drain waits
//! for that change instead of refusing the Commit `Busy`.
//!
//! The order is fixed by holding the reply (`support/gate/reply.rs`). The
//! rename over another file and the rename of a directory to a missing name were
//! never refused: the first waits for the lock of the replaced file, and in the
//! second the live view's name, the directory's old one, still opens. They are
//! kept so that they stay so.
#![cfg(target_os = "linux")]
use crate::{
    file, published_any,
    reply_gate::{hold_next, CREATE, RENAME},
    rig::{root, Rig},
    same_bytes,
};
use layerfs_daemon::workspace::{Failure, Success};
use layerfs_protocol::daemon::{CommitControl, ReadyMount, Request};
use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::FileExt,
    path::Path,
    sync::mpsc,
    thread,
    time::Duration,
};

/// How long the reply stays held once the Commit was sent, unless the Commit
/// answers first. A drain that does not wait answers in milliseconds; one that
/// does has no answer to give before the release, however long this is.
const COMMIT_RUNS: Duration = Duration::from_millis(300);
/// Both the change and the Commit end in milliseconds after the release. This
/// only bounds ones that do not.
const END: Duration = Duration::from_secs(20);

/// Runs `change` until the reply to its `operation` is held, commits, then lets
/// the reply go. The Commit's answer and what `change` returned.
fn commit_during<T: Send + 'static>(
    rig: &Rig,
    ready: &ReadyMount,
    operation: u32,
    change: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> (Result<Success, Failure>, T) {
    let hold = hold_next(operation);
    let (tell, changed) = mpsc::channel();
    thread::spawn(move || tell.send(change()));
    assert!(hold.held(), "the change's reply is held");
    let (service, token) = (rig.harness.service.clone(), ready.token);
    let (send, answer) = mpsc::channel();
    thread::spawn(move || {
        let _ = send.send(service.execute_control(&Request::Commit(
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
    let early = answer.recv_timeout(COMMIT_RUNS).ok();
    drop(hold);
    let changed = changed.recv_timeout(END).expect("the change ends");
    let done = early.unwrap_or_else(|| answer.recv_timeout(END).expect("the Commit answers"));
    (done, changed.expect("the change"))
}
fn dirty(path: &Path, bytes: &[u8]) -> File {
    let open = OpenOptions::new().write(true).open(path).unwrap();
    open.write_all_at(bytes, 0).unwrap();
    open
}

#[test]
fn a_commit_waits_for_a_create_the_kernel_has_not_bound() {
    let rig = Rig::built("wb-create", |source| {
        fs::write(source.join("a"), b"a").unwrap();
    });
    let ready = rig.mount_writeback(1);
    let path = root(&ready).join("new");
    let (done, open) = commit_during(&rig, &ready, CREATE, move || File::create(path));
    drop(open);
    let done = done.expect("a file being created refuses no Commit");
    let tree = published_any(&rig, &done, "create in flight");
    same_bytes(file(&tree, "new"), b"", "the new file");
    rig.unmount(&ready);
    rig.finish();
}

/// The kernel caches that the new name is missing, as after `mv` looked at it.
#[test]
fn a_commit_waits_for_a_rename_to_a_name_the_kernel_knows_is_missing() {
    let rig = Rig::built("wb-rename", |source| {
        fs::write(source.join("old"), b"base").unwrap();
    });
    let ready = rig.mount_writeback(1);
    let (old, new) = (root(&ready).join("old"), root(&ready).join("new"));
    let open = dirty(&old, b"BASE");
    assert!(fs::metadata(&new).is_err(), "no such file yet");
    let (done, ()) = commit_during(&rig, &ready, RENAME, move || fs::rename(old, new));
    drop(open);
    let done = done.expect("a file being renamed refuses no Commit");
    let tree = published_any(&rig, &done, "rename in flight");
    same_bytes(file(&tree, "new"), b"BASE", "the renamed file");
    assert!(!tree.contains_key(b"old".as_slice()));
    rig.unmount(&ready);
    rig.finish();
}

#[test]
fn a_commit_waits_for_a_rename_over_another_file() {
    let rig = Rig::built("wb-replace", |source| {
        fs::write(source.join("old"), b"base").unwrap();
        fs::write(source.join("new"), b"replaced").unwrap();
    });
    let ready = rig.mount_writeback(1);
    let (old, new) = (root(&ready).join("old"), root(&ready).join("new"));
    let open = dirty(&old, b"BASE");
    let (done, ()) = commit_during(&rig, &ready, RENAME, move || fs::rename(old, new));
    drop(open);
    let done = done.expect("a file being renamed refuses no Commit");
    let tree = published_any(&rig, &done, "replacing rename in flight");
    same_bytes(file(&tree, "new"), b"BASE", "the renamed file");
    assert!(!tree.contains_key(b"old".as_slice()));
    rig.unmount(&ready);
    rig.finish();
}

/// The kernel still has the empty directory for the new name. It opens, and
/// only the file under it is missing.
#[test]
fn a_commit_waits_for_a_rename_of_the_directory_over_an_empty_one() {
    let rig = Rig::built("wb-over-empty", |source| {
        fs::create_dir(source.join("old")).unwrap();
        fs::write(source.join("old/file"), b"base").unwrap();
        fs::create_dir(source.join("new")).unwrap();
    });
    let ready = rig.mount_writeback(1);
    let (old, new) = (root(&ready).join("old"), root(&ready).join("new"));
    let open = dirty(&old.join("file"), b"BASE");
    assert!(fs::metadata(&new).unwrap().is_dir(), "the empty directory");
    let (done, ()) = commit_during(&rig, &ready, RENAME, move || fs::rename(old, new));
    drop(open);
    let done = done.expect("a directory being renamed refuses no Commit");
    let tree = published_any(&rig, &done, "rename over an empty directory in flight");
    same_bytes(file(&tree, "new/file"), b"BASE", "the file under it");
    assert!(!tree.contains_key(b"old/file".as_slice()));
    rig.unmount(&ready);
    rig.finish();
}

/// The parent's new name is the one the kernel does not have yet.
#[test]
fn a_commit_waits_for_a_rename_of_the_directory() {
    let rig = Rig::built("wb-directory", |source| {
        fs::create_dir(source.join("old")).unwrap();
        fs::write(source.join("old/file"), b"base").unwrap();
    });
    let ready = rig.mount_writeback(1);
    let (old, new) = (root(&ready).join("old"), root(&ready).join("new"));
    let open = dirty(&old.join("file"), b"BASE");
    assert!(fs::metadata(&new).is_err(), "no such directory yet");
    let (done, ()) = commit_during(&rig, &ready, RENAME, move || fs::rename(old, new));
    drop(open);
    let done = done.expect("a directory being renamed refuses no Commit");
    let tree = published_any(&rig, &done, "directory rename in flight");
    same_bytes(file(&tree, "new/file"), b"BASE", "the file under it");
    rig.unmount(&ready);
    rig.finish();
}
