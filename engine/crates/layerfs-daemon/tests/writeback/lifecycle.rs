//! Drain writes dirty pages out. Only a Commit preserves them across teardown.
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
fn drains_write_unsynced_pages_out() {
    let rig = rig("wb-drain-status");
    let ready = rig.mount_writeback(1);
    // The kernel may write a dirty page of a mount whenever it weighs it
    // (`support/hold_dirty.rs`).
    let hold = hold_dirty_pages(root(&ready)).expect("dirty-page setup");
    let mut writer = Writer::open(root(&ready), &["data", "other"]);
    let before = revision(&rig, ready.token);
    writer.write(0, 10, "unsynced");
    if hold.is_some() {
        assert_eq!(revision(&rig, ready.token), before, "held in the kernel");
    }
    let drained = rig.harness.try_drain(ready.token).unwrap();
    assert_eq!(drained.reply, Reply::Drained(ready.token));
    assert!(
        revision(&rig, ready.token) > before,
        "the Drain wrote it out"
    );
    let local = rig.harness.status(ready.token).local.unwrap();
    assert!(local.dirty_inodes >= 1, "{local:?}");

    // Drain a second file while the first remains dirty.
    let held = revision(&rig, ready.token);
    writer.write(1, 1, "also-unsynced");
    if hold.is_some() {
        assert_eq!(revision(&rig, ready.token), held, "held in the kernel");
    }
    rig.harness.try_drain(ready.token).unwrap();
    assert!(revision(&rig, ready.token) > held);
    let local = rig.harness.status(ready.token).local.unwrap();
    assert!(local.dirty_inodes >= 2, "{local:?}");
    // A kernel without dirty-page reservations may write early. Either way
    // Commit must capture both edits before either writer closes.
    let tree = published(&rig, ready.token, "both drains");
    assert_eq!(&file(&tree, "data")[10..18], b"unsynced");
    assert_eq!(&file(&tree, "other")[1..14], b"also-unsynced");
    drop(writer);
    drop(hold);
    rig.unmount(&ready);
    rig.finish();
}

#[test]
fn the_commit_before_unmount_holds_the_unsynced_bytes() {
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
    rig.harness.unmount(&ready);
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
    drop(data);
    quiet(&rig, &ready);
    rig.harness.unmount(&ready);
    assert_eq!(rig.history().records.len(), records, "nothing published");
    rig.finish();
}
