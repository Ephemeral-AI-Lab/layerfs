//! A write-out error the kernel still holds when a later drain `fsync`s the
//! file: that `fsync` fails without waiting for the running write-outs, so
//! the drain fails closed. The error is made stale on purpose: the writer
//! overflows the overlay and closes without an `fsync`, every write-out
//! ends (RELEASE), and the first Commit refuses for the record alone, which
//! consumes nothing the kernel holds.
use crate::{
    absent, bounded_commit, bytes_seeded, file, fusectl, mounted::until, put, refusal, rig,
    rig::root, rw, tree_of,
};
use layerfs_daemon::workspace::Failure;
use layerfs_overlay::ProfileConfig;
use layerfs_protocol::daemon::{Activity, CommitControl, ControlCode, ReadyMount, Reply, Request};
use std::{
    fs::{self, File, OpenOptions},
    path::Path,
    sync::mpsc,
    time::Duration,
};

/// The overlay quota: the empty schema plus a little room, far less than
/// the bytes the tests write.
pub(crate) fn quota() -> ProfileConfig {
    let path = std::env::temp_dir().join(format!("wbf-stale-{}.sqlite", std::process::id()));
    let _ = fs::remove_file(&path);
    let probe = layerfs_overlay::Overlay::create(&path, ProfileConfig::default()).unwrap();
    let pages = probe.pages().unwrap().0;
    probe.close_database().unwrap();
    fs::remove_file(&path).unwrap();
    ProfileConfig {
        pager_kib: 2048,
        max_pages: Some(u32::try_from(pages).unwrap() + 48),
    }
}
pub(crate) fn writeback(label: &str) -> (rig::Rig, ReadyMount) {
    let rig = rig::Rig::profiled(label, quota(), rig::base_tree);
    let ready = rig.mount_writeback(1);
    (rig, ready)
}
/// Waits for the RELEASE of every handle: the kernel sends it once every
/// write-out of the file has been answered.
pub(crate) fn released(rig: &rig::Rig, ready: &ReadyMount) {
    until("every handle released", || {
        rig.harness.engine_resources(ready.token).open.file_handles == 0
    });
}
/// Refused `Failed` at `phase`, naming `name`.
pub(crate) fn failed<T: std::fmt::Debug>(result: Result<T, Failure>, phase: &str, name: &str) {
    match result {
        Err(Failure::Kernel(kernel)) => {
            println!("WB_STALE refused: {kernel:?}");
            assert_eq!(
                (kernel.code, kernel.phase),
                (ControlCode::Failed, phase),
                "{kernel:?}"
            );
            assert!(kernel.detail.contains(name), "{kernel:?}");
        }
        other => panic!("expected Failed at {phase}: {other:?}"),
    }
}
/// Leaves `path` with a write-out error the kernel has not reported to any
/// `fsync`, its record already taken by a refused Commit, and returns a new
/// writer holding a few bytes that fit, not yet written out.
fn stale_error(rig: &rig::Rig, ready: &ReadyMount, path: &Path) -> File {
    let big = rw(path);
    put(&big, 0, &bytes_seeded(80, 4 << 20));
    drop(big);
    released(rig, ready);
    let first = refusal(
        bounded_commit(rig, ready.token, "stale: record"),
        "stale: record",
    );
    assert!(first.contains("commit:writeback"), "{first}");
    OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(0)
        .unwrap();
    released(rig, ready);
    let held = rw(path);
    put(&held, 0, b"fits");
    held
}

/// The stale error fails the drain's `fsync`: that Commit publishes nothing.
/// The next one proceeds with the bytes that were written out.
#[test]
fn a_stale_error_refuses_the_commit_that_meets_it() {
    let (rig, ready) = writeback("wbf-stale-commit");
    let path = root(&ready).join("again.bin");
    let held = stale_error(&rig, &ready, &path);
    let met = bounded_commit(&rig, ready.token, "stale: met by the drain");
    failed(met, "commit:writeback", "/again.bin");
    assert_eq!(rig.harness.status(ready.token).activity, Activity::Idle);
    let done = bounded_commit(&rig, ready.token, "stale: after").unwrap();
    let tree = tree_of(&rig, &done, "stale: after");
    crate::same_bytes(file(&tree, "again.bin"), b"fits", "again");
    drop(held);
    rig.harness.unmount(&ready);
    rig.finish();
}

/// A status's drain consumes the kernel's error: it refuses `Failed` at
/// `drain`, and the next Commit still refuses for it.
#[test]
fn an_error_a_status_drain_consumed_still_refuses_the_commit() {
    let (rig, ready) = writeback("wbf-stale-status");
    let path = root(&ready).join("again.bin");
    let held = stale_error(&rig, &ready, &path);
    failed(rig.harness.try_drain(ready.token), "drain", "/again.bin");
    let next = bounded_commit(&rig, ready.token, "stale: after the status");
    failed(next, "commit:writeback", "/again.bin");
    let done = bounded_commit(&rig, ready.token, "stale: then").unwrap();
    let tree = tree_of(&rig, &done, "stale: then");
    crate::same_bytes(file(&tree, "again.bin"), b"fits", "again");
    drop(held);
    rig.harness.unmount(&ready);
    rig.finish();
}

/// A normal unmount refuses at `unmount:drain` and leaves the Workspace
/// serving; a discarding unmount ends it.
#[test]
fn a_failed_drain_refuses_a_normal_unmount_and_discard_succeeds() {
    let (rig, ready) = writeback("wbf-stale-unmount");
    let path = root(&ready).join("again.bin");
    let held = stale_error(&rig, &ready, &path);
    failed(
        rig.harness.try_unmount_kept(ready.token),
        "unmount:drain",
        "/again.bin",
    );
    assert_eq!(rig.harness.status(ready.token).activity, Activity::Idle);
    assert_eq!(fs::read(&path).unwrap(), b"fits", "still serving");
    drop(held);
    rig.harness.unmount(&ready);
    rig.finish();
}

/// A forced unmount ends a Workspace whose Commit met a failed `fsync`.
#[test]
fn a_forced_unmount_succeeds_after_a_failed_drain() {
    // the abort control a forced unmount needs is bound at Attach
    fusectl::mount();
    let (rig, ready) = writeback("wbf-stale-force");
    let path = root(&ready).join("again.bin");
    let held = stale_error(&rig, &ready, &path);
    let met = bounded_commit(&rig, ready.token, "stale: before force");
    failed(met, "commit:writeback", "/again.bin");
    drop(held);
    released(&rig, &ready);
    let forced = rig.harness.try_force(ready.token, false).unwrap();
    assert!(
        matches!(forced.reply, Reply::ForceUnmounted(_)),
        "{:?}",
        forced.reply
    );
    rig.finish();
}

/// A write-out that fails after a refusal made over a failed `fsync` is
/// reported again while its file has a name, and dropped once it has none:
/// no Commit could publish that file.
#[test]
fn a_late_failure_is_dropped_only_for_a_removed_file() {
    let (rig, ready) = writeback("wbf-stale-late");
    let mount = root(&ready);
    for (name, remove) in [("kept.bin", false), ("gone.bin", true)] {
        let path = mount.join(name);
        let held = stale_error(&rig, &ready, &path);
        let met = bounded_commit(&rig, ready.token, "late: met");
        failed(met, "commit:writeback", name);
        if remove {
            fs::remove_file(&path).unwrap();
        }
        put(&held, 0, &bytes_seeded(81, 4 << 20));
        assert!(held.sync_all().is_err(), "the write-out must be refused");
        drop(held);
        released(&rig, &ready);
        let next = bounded_commit(&rig, ready.token, "late: next");
        if remove {
            let done = next.unwrap_or_else(|f| panic!("{name}: {f:?}"));
            absent(&tree_of(&rig, &done, "late: gone"), name);
        } else {
            failed(next, "commit:writeback", name);
            // make room again for the next round
            fs::remove_file(&path).unwrap();
            bounded_commit(&rig, ready.token, "late: clear").unwrap();
        }
    }
    rig.harness.unmount(&ready);
    rig.finish();
}

/// A mark ends once a drain's `fsync` of the file succeeds, the Commit's own
/// drain or a status's: a write refused after it is reported once even for a
/// removed file, although the earlier refusal named that file.
#[test]
fn a_flushed_file_s_later_failure_is_reported_after_removal() {
    let (rig, ready) = writeback("wbf-stale-flushed");
    let mount = root(&ready);
    // A removed file the base holds is named by its committed path, one it
    // never held by none.
    for (name, through_status, named) in [
        ("commit.bin", false, "/commit.bin"),
        ("status.bin", true, "1 file(s) with no name left"),
    ] {
        let path = mount.join(name);
        let held = stale_error(&rig, &ready, &path);
        let met = bounded_commit(&rig, ready.token, "flushed: met");
        failed(met, "commit:writeback", name);
        // this drain's fsync of the held file succeeds
        if through_status {
            rig.harness.try_drain(ready.token).unwrap();
        } else {
            let done = bounded_commit(&rig, ready.token, "flushed: captured").unwrap();
            let tree = tree_of(&rig, &done, "flushed: captured");
            crate::same_bytes(file(&tree, name), b"fits", name);
        }
        put(&held, 0, &bytes_seeded(83, 4 << 20));
        assert!(held.sync_all().is_err(), "the write-out must be refused");
        fs::remove_file(&path).unwrap();
        drop(held);
        released(&rig, &ready);
        let next = bounded_commit(&rig, ready.token, "flushed: later failure");
        failed(
            next,
            "commit:writeback",
            &format!("1 file(s) was refused since the last Commit: {named}"),
        );
        let done = bounded_commit(&rig, ready.token, "flushed: clear").unwrap();
        absent(&tree_of(&rig, &done, "flushed: clear"), name);
    }
    rig.harness.unmount(&ready);
    rig.finish();
}

/// A mark ends too once a Commit reads the record with no writable handle of
/// the file left: a later open's refused write is reported after removal.
#[test]
fn a_closed_file_s_later_failure_is_reported_after_removal() {
    let (rig, ready) = writeback("wbf-stale-closed");
    let path = root(&ready).join("again.bin");
    let held = stale_error(&rig, &ready, &path);
    let met = bounded_commit(&rig, ready.token, "closed: met");
    failed(met, "commit:writeback", "again.bin");
    drop(held);
    released(&rig, &ready);
    bounded_commit(&rig, ready.token, "closed: captured").unwrap();
    let again = rw(&path);
    put(&again, 0, &bytes_seeded(84, 4 << 20));
    assert!(again.sync_all().is_err(), "the write-out must be refused");
    fs::remove_file(&path).unwrap();
    drop(again);
    released(&rig, &ready);
    let next = bounded_commit(&rig, ready.token, "closed: later failure");
    // the base holds the removed file: it is named by its committed path
    failed(
        next,
        "commit:writeback",
        "1 file(s) was refused since the last Commit: /again.bin",
    );
    let done = bounded_commit(&rig, ready.token, "closed: clear").unwrap();
    absent(&tree_of(&rig, &done, "closed: clear"), "again.bin");
    rig.harness.unmount(&ready);
    rig.finish();
}

/// A marked file with one of its two names removed still has a name: its
/// late failure is reported.
#[test]
fn a_late_failure_of_a_hard_linked_file_is_reported_by_its_other_name() {
    let (rig, ready) = writeback("wbf-stale-linked");
    let mount = root(&ready);
    let path = mount.join("first.bin");
    let held = stale_error(&rig, &ready, &path);
    let met = bounded_commit(&rig, ready.token, "linked: met");
    failed(met, "commit:writeback", "first.bin");
    fs::hard_link(&path, mount.join("second.bin")).unwrap();
    fs::remove_file(&path).unwrap();
    put(&held, 0, &bytes_seeded(85, 4 << 20));
    assert!(held.sync_all().is_err(), "the write-out must be refused");
    drop(held);
    released(&rig, &ready);
    let next = bounded_commit(&rig, ready.token, "linked: later failure");
    failed(next, "commit:writeback", "second.bin");
    rig.harness.unmount(&ready);
    rig.finish();
}

/// Write-outs held in the daemon while the drain's `fsync` meets the stale
/// error: the Commit still refuses, and what those write-outs then fail to
/// store is reported by this Commit or the next while the file has a name.
#[test]
fn write_outs_held_while_the_drain_s_fsync_fails() {
    let (rig, ready) = writeback("wbf-stale-held");
    let path = root(&ready).join("again.bin");
    let held = stale_error(&rig, &ready, &path);
    let operation = rig.harness.service.operation(ready.token).unwrap();
    let route = operation.workspace().route();
    let hold = operation.overlay().hold_mutations(route).unwrap();
    // into the page cache only: nothing waits on the held daemon
    let (written, wrote) = mpsc::channel();
    std::thread::spawn(move || {
        put(&held, 0, &bytes_seeded(86, 1 << 20));
        let _ = written.send(held);
    });
    let held = wrote
        .recv_timeout(Duration::from_secs(5))
        .expect("a cached write does not wait for a mutation");
    let service = rig.harness.service.clone();
    let (send, receive) = mpsc::channel();
    let token = ready.token;
    std::thread::spawn(move || {
        let _ = send.send(service.execute_control(&Request::Commit(CommitControl {
            caller: None,
            token,
            force: false,
            message: None,
            expected: None,
        })));
    });
    let early = receive.recv_timeout(Duration::from_millis(300)).ok();
    println!(
        "WB_STALE held: Commit returned while held: {}",
        early.is_some()
    );
    drop(hold);
    let met = early.unwrap_or_else(|| {
        receive
            .recv_timeout(Duration::from_secs(30))
            .expect("the Commit returns once the write-outs are released")
    });
    failed(met, "commit:writeback", "again.bin");
    let synced = held.sync_all();
    println!("WB_STALE held: writer fsync -> {synced:?}");
    drop(held);
    released(&rig, &ready);
    if let Err(late) = bounded_commit(&rig, ready.token, "held: next") {
        failed::<()>(Err(late), "commit:writeback", "again.bin");
        bounded_commit(&rig, ready.token, "held: clear").unwrap();
    }
    rig.harness.unmount(&ready);
    rig.finish();
}

/// A removed file no refusal named early is still reported once.
#[test]
fn a_removed_file_s_first_failure_is_reported() {
    let (rig, ready) = writeback("wbf-stale-removed");
    let path = root(&ready).join("unnamed.bin");
    let held = rw(&path);
    fs::remove_file(&path).unwrap();
    put(&held, 0, &bytes_seeded(82, 4 << 20));
    assert!(held.sync_all().is_err(), "the write-out must be refused");
    drop(held);
    released(&rig, &ready);
    let first = refusal(
        bounded_commit(&rig, ready.token, "removed: first"),
        "removed: first",
    );
    assert!(
        first.contains("commit:writeback") && first.contains("no name left"),
        "{first}"
    );
    bounded_commit(&rig, ready.token, "removed: after").unwrap();
    rig.harness.unmount(&ready);
    rig.finish();
}
