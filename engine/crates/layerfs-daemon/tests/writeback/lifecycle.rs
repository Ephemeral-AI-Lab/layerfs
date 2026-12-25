//! Status and unmount: a Drain (sent before a status) writes the kernel's dirty
//! pages out, so the Workspace lists the file; a normal unmount drains
//! before its dirty check, and the Commit before it holds the bytes; a
//! discarding unmount drops the Workspace's changes without error.
#![cfg(target_os = "linux")]
use crate::hold_dirty::hold_dirty_pages;
use crate::mounted::until;
use crate::rig::{pattern, root, Rig};
use crate::writer::Writer;
use crate::{file, published, revision, same_bytes, PAGE};
use layerfs_protocol::daemon::{ReadyMount, Reply};
use std::{
    fs::{self, OpenOptions},
    os::unix::fs::FileExt,
};

fn rig(label: &str) -> Rig {
    Rig::built(label, |source| {
        fs::write(source.join("data"), pattern(5, 2 * PAGE)).unwrap();
        fs::write(source.join("other"), pattern(6, PAGE)).unwrap();
    })
}
fn quiet(rig: &Rig, ready: &ReadyMount) {
    until("connection quiescent", || {
        let status = rig.harness.status(ready.token);
        status.kernel.unwrap().work.unwrap().active == 0
    });
}

#[test]
fn a_drain_and_a_normal_unmount_write_unsynced_pages_out() {
    let rig = rig("wb-drain-status");
    let ready = rig.mount_writeback(1);
    // The kernel may write a dirty page of a mount whenever it weighs it
    // (`support/hold_dirty.rs`).
    let hold = hold_dirty_pages(root(&ready));
    if let Err(why) = &hold {
        println!("dirty pages not held: {why}");
    }
    let mut writer = Writer::open(root(&ready), &["data", "other"]);
    let before = revision(&rig, ready.token);
    writer.write(0, 10, "unsynced");
    assert_eq!(revision(&rig, ready.token), before, "held in the kernel");
    let drained = rig.harness.try_drain(ready.token).unwrap();
    assert_eq!(drained.reply, Reply::Drained(ready.token));
    assert!(
        revision(&rig, ready.token) > before,
        "the Drain wrote it out"
    );
    let local = rig.harness.status(ready.token).local.unwrap();
    assert!(local.dirty_inodes >= 1, "{local:?}");

    // A normal unmount drains before its dirty check: `other` is listed.
    let held = revision(&rig, ready.token);
    writer.write(1, 1, "also-unsynced");
    assert_eq!(revision(&rig, ready.token), held, "held in the kernel");
    match rig.harness.try_unmount_kept(ready.token).unwrap().reply {
        Reply::Dirty(report) => {
            assert!(
                report.paths.iter().any(|path| path == "/other")
                    && report.paths.iter().any(|path| path == "/data"),
                "{report:?}"
            );
        }
        other => panic!("{other:?}"),
    }
    drop(writer);
    drop(hold);
    rig.unmount(&ready);
    rig.finish();
}

#[test]
fn the_commit_before_a_normal_unmount_holds_the_unsynced_bytes() {
    let rig = rig("wb-commit-unmount");
    let ready = rig.mount_writeback(1);
    let data = OpenOptions::new()
        .write(true)
        .open(root(&ready).join("data"))
        .unwrap();
    data.write_all_at(b"kept", PAGE as u64).unwrap();
    let mut expected = pattern(5, 2 * PAGE);
    expected[PAGE..PAGE + 4].copy_from_slice(b"kept");
    let tree = published(&rig, ready.token, "before unmount");
    same_bytes(file(&tree, "data"), &expected, "published");
    drop(data);
    quiet(&rig, &ready);
    let done = rig.harness.try_unmount_kept(ready.token).unwrap();
    assert_eq!(done.reply, Reply::Unmounted(ready.token), "nothing left");
    rig.finish();
}

#[test]
fn a_discarding_unmount_drops_the_changes_without_error() {
    let rig = rig("wb-discard");
    let ready = rig.mount_writeback(1);
    let records = rig.history().records.len();
    let data = OpenOptions::new()
        .write(true)
        .open(root(&ready).join("data"))
        .unwrap();
    data.write_all_at(b"dropped", 0).unwrap();
    // Dirty pages live only while a file is open: its release writes them
    // out, and a normal unmount needs a quiet mount.
    drop(data);
    quiet(&rig, &ready);
    let done = rig.harness.try_unmount(ready.token).unwrap();
    assert_eq!(done.reply, Reply::Unmounted(ready.token));
    assert_eq!(rig.history().records.len(), records, "nothing published");
    rig.finish();
}
