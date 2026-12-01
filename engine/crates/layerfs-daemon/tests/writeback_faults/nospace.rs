//! An overlay `NoSpace` refusing the kernel's write-out. The writer
//! sees the error at `fsync`, the next Commit refuses `Failed` (phase
//! `commit:writeback`) naming the path, and the Commit after it proceeds.
use crate::{bounded_commit, bytes_seeded, file, put, refusal, rig, rig::root, rw};
use layerfs_overlay::ProfileConfig;
use std::fs;

/// The overlay quota: the empty schema plus a little room, far less than
/// the bytes the test writes.
fn quota(room: u32) -> ProfileConfig {
    let path = std::env::temp_dir().join(format!("wbf-quota-{}.sqlite", std::process::id()));
    let _ = fs::remove_file(&path);
    let probe = layerfs_overlay::Overlay::create(&path, ProfileConfig::default()).unwrap();
    let pages = probe.pages().unwrap().0;
    probe.close_database().unwrap();
    fs::remove_file(&path).unwrap();
    ProfileConfig {
        pager_kib: 2048,
        max_pages: Some(u32::try_from(pages).unwrap() + room),
    }
}

#[test]
fn nospace_writeout_reported_then_cleared() {
    let rig = rig::Rig::profiled("wbf-nospace", quota(48), rig::base_tree);
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    // A small change that fits, so the Commit after the failure has work.
    {
        let small = rw(&mount.join("small.txt"));
        put(&small, 0, b"fits");
    }
    let path = mount.join("big.bin");
    let big = rw(&path);
    let payload = bytes_seeded(77, 4 << 20);
    put(&big, 0, &payload);
    let synced = big.sync_all();
    println!("WB_FAULT nospace: fsync -> {synced:?}");
    assert!(synced.is_err(), "fsync must report the refused write-out");
    drop(big);
    let first = refusal(
        bounded_commit(&rig, ready.token, "commit after refused write-out"),
        "commit after refused write-out",
    );
    println!("WB_FAULT nospace: first commit refused: {first}");
    assert!(
        first.contains("Failed") && first.contains("commit:writeback"),
        "{first}"
    );
    assert!(
        first.contains("big.bin"),
        "the refusal names the path: {first}"
    );
    // The record is cleared: the next Commit proceeds. The failed file is
    // removed first so the quota does not refuse the capture itself.
    fs::remove_file(&path).unwrap();
    let second = bounded_commit(&rig, ready.token, "commit after the report");
    match second {
        Ok(done) => {
            let tree = crate::tree_of(&rig, &done, "after report");
            crate::same_bytes(file(&tree, "small.txt"), b"fits", "small");
            crate::absent(&tree, "big.bin");
        }
        Err(failure) => panic!("the Commit after the report must proceed: {failure:?}"),
    }
    rig.harness.unmount(&ready);
    rig.finish();
}

/// A refused write-out whose file is kept (not removed) after the report:
/// the Commit after the report proceeds; the committed bytes are what the
/// daemon accepted. The kernel's view of the same file is printed beside
/// them (divergence after a reported failure is expected, not asserted).
#[test]
fn nospace_kept_file_after_report() {
    let rig = rig::Rig::profiled("wbf-nospace-kept", quota(48), rig::base_tree);
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let path = mount.join("kept.bin");
    let big = rw(&path);
    put(&big, 0, &bytes_seeded(78, 4 << 20));
    let closed = big.sync_all();
    assert!(closed.is_err(), "fsync must report the refused write-out");
    drop(big);
    let first = refusal(
        bounded_commit(&rig, ready.token, "kept: first"),
        "kept: first",
    );
    assert!(first.contains("kept.bin"), "{first}");
    // Shrink it so the capture fits.
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(1000)
        .unwrap();
    let second = bounded_commit(&rig, ready.token, "kept: second");
    let done = second.unwrap_or_else(|f| panic!("second Commit must proceed: {f:?}"));
    let tree = crate::tree_of(&rig, &done, "kept");
    let committed = file(&tree, "kept.bin");
    let view = fs::read(&path).unwrap();
    println!(
        "WB_FAULT nospace kept: committed {} bytes, kernel view {} bytes, equal={}",
        committed.len(),
        view.len(),
        committed == view.as_slice()
    );
    assert_eq!(committed.len(), 1000);
    rig.harness.unmount(&ready);
    rig.finish();
}

/// The writer never syncs: the refused write-out happens during the
/// Commit's own drain. That Commit must refuse `Failed` naming the path,
/// and the writer's own `fsync` afterwards must still report the error
/// (another descriptor's `fsync` does not consume it).
#[test]
fn nospace_during_commit_drain() {
    let rig = rig::Rig::profiled("wbf-nospace-drain", quota(48), rig::base_tree);
    let ready = rig.mount_writeback(1);
    let path = root(&ready).join("drained.bin");
    let held = rw(&path);
    put(&held, 0, &bytes_seeded(79, 4 << 20));
    let first = bounded_commit(&rig, ready.token, "drain meets NoSpace");
    let text = match first {
        Ok(done) => {
            let tree = crate::tree_of(&rig, &done, "drain nospace");
            panic!(
                "a Commit published after its own drain lost acknowledged bytes: drained.bin has {} of {} bytes",
                file(&tree, "drained.bin").len(),
                4 << 20
            );
        }
        Err(failure) => format!("{failure:?}"),
    };
    println!("WB_FAULT nospace drain: {text}");
    assert!(
        text.contains("commit:writeback") && text.contains("drained.bin"),
        "{text}"
    );
    let synced = held.sync_all();
    println!("WB_FAULT nospace drain: writer fsync after Commit -> {synced:?}");
    assert!(synced.is_err(), "the writer must still see the error");
    drop(held);
    fs::remove_file(&path).unwrap();
    let after = bounded_commit(&rig, ready.token, "after drain report");
    assert!(after.is_ok(), "{after:?}");
    rig.harness.unmount(&ready);
    rig.finish();
}
