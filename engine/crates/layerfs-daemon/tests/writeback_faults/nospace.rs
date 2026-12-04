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

/// A refused write-out whose file and accepted prefix are retained.
/// Once the failed writes are settled, one Commit reports the write-out
/// and the next publishes the retained prefix.
#[test]
fn nospace_kept_file_after_report() {
    let rig = rig::Rig::profiled("wbf-nospace-kept", quota(48), rig::base_tree);
    let ready = rig.mount_writeback(1);
    let mount = root(&ready);
    let path = mount.join("kept.bin");
    let big = rw(&path);
    let prefix = bytes_seeded(78, 1000);
    put(&big, 0, &prefix);
    big.sync_all().expect("the retained prefix fits");
    // Start the faulting tail on a different kernel page from the prefix.
    let page_size = nix::unistd::sysconf(nix::unistd::SysconfVar::PAGE_SIZE)
        .expect("read the kernel page size")
        .expect("kernel page size is available");
    put(&big, page_size as u64, &bytes_seeded(79, 4 << 20));
    let synced = big.sync_all();
    assert!(synced.is_err(), "fsync must report the refused write-out");

    // A failed fsync can return before outstanding FUSE WRITEs finish.
    // Truncate outside the saved prefix before the first Commit: Linux
    // waits for in-flight writes and discards the dirty tail past EOF.
    big.set_len(prefix.len() as u64).unwrap();
    drop(big);
    let first = refusal(
        bounded_commit(&rig, ready.token, "kept: first"),
        "kept: first",
    );
    assert!(
        first.contains("Failed")
            && first.contains("commit:writeback")
            && first.contains("kept.bin"),
        "{first}"
    );
    let second = bounded_commit(&rig, ready.token, "kept: second");
    let done = second.unwrap_or_else(|f| panic!("second Commit must proceed: {f:?}"));
    let tree = crate::tree_of(&rig, &done, "kept");
    crate::same_bytes(file(&tree, "kept.bin"), &prefix, "kept prefix");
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
