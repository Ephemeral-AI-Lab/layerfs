//! A refused write-out no Commit has reported, at a normal unmount and at a
//! Commit of a file with no local row. A view with no change left must not
//! take the record with it. Two ways to such a view: the file was removed,
//! or the overlay was so full that it took neither the WRITEs nor the times.
use crate::{
    bounded_commit, bytes_seeded,
    mounted::until,
    put, refusal, rig,
    rig::root,
    rw,
    stale::{failed, quota, released, writeback},
};
use layerfs_protocol::daemon::{Activity, ReadyMount, Reply};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

const MIB: usize = 1 << 20;

/// A removed file whose write-out was refused, in a view with nothing else to
/// commit: the record is all that is left of it.
fn removed_and_refused(rig: &rig::Rig, ready: &ReadyMount) {
    let path = root(ready).join("unnamed.bin");
    let held = rw(&path);
    fs::remove_file(&path).unwrap();
    // nothing of the create and the removal stays in the view
    bounded_commit(rig, ready.token, "unreported: settle").unwrap();
    put(&held, 0, &bytes_seeded(87, 4 * MIB));
    assert!(held.sync_all().is_err(), "the write-out must be refused");
    drop(held);
    released(rig, ready);
}
/// Unmounted by a normal unmount.
fn unmounted(rig: &rig::Rig, ready: &ReadyMount) {
    let done = rig.harness.try_unmount_kept(ready.token).unwrap();
    assert_eq!(done.reply, Reply::Unmounted(ready.token));
}

/// A normal unmount refuses while the record is unreported, again when asked
/// again, and succeeds once a Commit has reported it.
#[test]
fn a_normal_unmount_refuses_until_a_commit_reports_the_record() {
    let (rig, ready) = writeback("wbf-unreported");
    removed_and_refused(&rig, &ready);
    for _ in 0..2 {
        failed(
            rig.harness.try_unmount_kept(ready.token),
            "unmount:writeback",
            "no name left",
        );
        assert_eq!(rig.harness.status(ready.token).activity, Activity::Idle);
    }
    let text = refusal(
        bounded_commit(&rig, ready.token, "unreported: report"),
        "unreported: report",
    );
    assert!(
        text.contains("commit:writeback") && text.contains("no name left"),
        "{text}"
    );
    unmounted(&rig, &ready);
    rig.finish();
}

/// Discard and forced unmounts drop an unreported record and end the
/// Workspace.
#[test]
fn discard_and_force_end_a_workspace_with_an_unreported_record() {
    // the abort control a forced unmount needs is bound at Attach
    crate::fusectl::mount();
    let (rig, ready) = writeback("wbf-unreported-ends");
    removed_and_refused(&rig, &ready);
    rig.harness.unmount(&ready);
    let forced = rig.mount_writeback(2);
    removed_and_refused(&rig, &forced);
    let done = rig.harness.try_force(forced.token, false).unwrap();
    assert!(
        matches!(done.reply, Reply::ForceUnmounted(_)),
        "{:?}",
        done.reply
    );
    rig.finish();
}

/// A writeback Workspace whose overlay has a page quota, over a Branch with
/// the committed file `committed.bin`.
fn committed_file(label: &str) -> (rig::Rig, ReadyMount, PathBuf) {
    let rig = rig::Rig::profiled(label, quota(), |source| {
        rig::base_tree(source);
        fs::write(source.join("committed.bin"), bytes_seeded(88, MIB)).unwrap();
    });
    let ready = rig.mount_writeback(1);
    let path = root(&ready).join("committed.bin");
    (rig, ready, path)
}
/// Leaves the overlay unable to take another row for a file: symlinks with
/// long targets until no free page holds one, then empty files until the inode
/// leaf cannot split. Neither is a write-out, so nothing enters the record.
fn fill(mount: &Path) -> Vec<PathBuf> {
    let mut made = Vec::new();
    let target = "x".repeat(4000);
    until_full(&mut made, mount, "link", |path| symlink(&target, path));
    until_full(&mut made, mount, "file", |path| {
        File::create(path).map(drop)
    });
    made
}
fn until_full(
    made: &mut Vec<PathBuf>,
    mount: &Path,
    kind: &str,
    make: impl Fn(&Path) -> io::Result<()>,
) {
    for n in 0..20_000 {
        let path = mount.join(format!("fill-{kind}-{n:05}"));
        match make(&path) {
            Ok(()) => made.push(path),
            Err(error) => {
                assert_eq!(error.kind(), io::ErrorKind::StorageFull, "{error}");
                println!("WB_FILL {n} {kind}(s)");
                return;
            }
        }
    }
    panic!("the page quota never refused a {kind}");
}
/// Pages held by a removed file that is still open: closing it gives them back
/// without asking the full overlay for one, so the filler can be removed.
fn reserve(mount: &Path) -> File {
    let path = mount.join("reserve.bin");
    let held = rw(&path);
    put(&held, 0, &bytes_seeded(92, 64 << 10));
    held.sync_all().unwrap();
    fs::remove_file(&path).unwrap();
    held
}
/// Removes the filler, newest first, leaving no trace of it in the view.
fn empty(rig: &rig::Rig, ready: &ReadyMount, made: Vec<PathBuf>) {
    for path in made.iter().rev() {
        fs::remove_file(path).unwrap_or_else(|e| panic!("remove {path:?}: {e}"));
    }
    released(rig, ready);
}
/// Inode rows of the Workspace's overlay.
fn rows(rig: &rig::Rig, ready: &ReadyMount) -> u64 {
    rig.harness.engine_resources(ready.token).counts.inode_rows
}

/// A committed file overwritten on a full overlay and closed without looking
/// at the error: neither the WRITEs nor the times are stored, so the view has
/// no change, and a normal unmount still refuses.
#[test]
fn a_normal_unmount_refuses_for_a_committed_file_a_full_overlay_did_not_take() {
    let (rig, ready, path) = committed_file("wbf-unreported-full");
    let reserved = reserve(&root(&ready));
    let made = fill(&root(&ready));
    let full = rows(&rig, &ready);
    let held = rw(&path);
    put(&held, 0, &bytes_seeded(89, MIB));
    drop(held);
    until("only the reserve is open", || {
        rig.harness.engine_resources(ready.token).open.file_handles == 1
    });
    assert_eq!(rows(&rig, &ready), full, "the file got no local row");
    drop(reserved);
    released(&rig, &ready);
    until("the reserve is reclaimed", || rows(&rig, &ready) < full);
    empty(&rig, &ready, made);
    until("the filler's removal settles", || {
        rig.harness
            .status(ready.token)
            .local
            .is_some_and(|local| local.dirty_directory_entries == 0)
    });
    failed(
        rig.harness.try_unmount_kept(ready.token),
        "unmount:writeback",
        "/committed.bin",
    );
    let text = refusal(
        bounded_commit(&rig, ready.token, "full: report"),
        "full: report",
    );
    assert!(
        text.contains("commit:writeback") && text.contains("committed.bin"),
        "{text}"
    );
    unmounted(&rig, &ready);
    rig.finish();
}

/// A committed file with no local row is not a removed one: the late failure
/// of a marked file that only the base names is reported.
#[test]
fn a_marked_committed_file_with_no_local_row_is_reported() {
    let (rig, ready, path) = committed_file("wbf-unreported-base");
    fill(&root(&ready));
    let full = rows(&rig, &ready);
    let held = rw(&path);
    put(&held, 0, &bytes_seeded(90, MIB));
    // the drain's own fsync meets the refusals: the Commit marks the file
    failed(
        bounded_commit(&rig, ready.token, "base: met"),
        "commit:writeback",
        "/committed.bin",
    );
    put(&held, 0, &bytes_seeded(91, MIB));
    assert!(held.sync_all().is_err(), "the write-out must be refused");
    drop(held);
    released(&rig, &ready);
    assert_eq!(rows(&rig, &ready), full, "the file got no local row");
    failed(
        bounded_commit(&rig, ready.token, "base: late failure"),
        "commit:writeback",
        "/committed.bin",
    );
    rig.harness.unmount(&ready);
    rig.finish();
}
