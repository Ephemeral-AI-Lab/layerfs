//! Lifecycle around writeback mounts: a default mount beside a writeback
//! mount in one daemon keeps today's contract, a normal unmount with an
//! open writable descriptor refuses instead of losing data, and a discard
//! unmount with dirty pages ends in bounded time.
use crate::{bytes_seeded, commit_ok, file, put, rig, rig::root, rw, same_bytes};
use layerfs_daemon::workspace::{Failure, Success};
use layerfs_protocol::daemon::{Reply, Request, UnmountControl, WorkspaceToken};
use std::{fs, sync::mpsc, time::Duration};

fn revision(rig: &rig::Rig, token: WorkspaceToken) -> i64 {
    rig.harness.status(token).local.expect("local row").revision
}
fn bounded_unmount(
    rig: &rig::Rig,
    token: WorkspaceToken,
    discard: bool,
    what: &str,
) -> Result<Success, Failure> {
    let service = rig.harness.service.clone();
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = send
            .send(service.execute_control(&Request::Unmount(UnmountControl { token, discard })));
    });
    receive
        .recv_timeout(Duration::from_secs(30))
        .unwrap_or_else(|_| panic!("{what}: unmount did not return within 30 s (hang)"))
}

/// One daemon serves a writeback mount and a default mount. On the default
/// mount every `write` reaches the daemon before it returns (the local
/// revision moves at once); the writeback mount's behaviour is printed.
/// A merge that changes a file the writeback Workspace never looked up
/// installs, and its kernel then shows the merged bytes and size.
#[test]
fn default_mount_beside_writeback() {
    let rig = rig::Rig::new("wbf-side-by-side");
    let a = rig.mount_writeback(1);
    let b = rig.mount(2);
    let (a_file, b_file) = (rw(&root(&a).join("a.bin")), rw(&root(&b).join("b.bin")));
    let before_b = revision(&rig, b.token);
    put(&b_file, 0, &bytes_seeded(1, 5000));
    let after_b = revision(&rig, b.token);
    assert!(
        after_b > before_b,
        "default mount: write returned before reaching the daemon ({before_b} -> {after_b})"
    );
    let before_a = revision(&rig, a.token);
    put(&a_file, 0, &bytes_seeded(2, 5000));
    let after_a = revision(&rig, a.token);
    println!("WB_FAULT side_by_side: writeback revision {before_a} -> {after_a} (cached write)");
    // Default mount: an unaligned write past EOF through an open descriptor
    // is visible to the daemon at once (status revision moved above) and in
    // its Commit while still open.
    let tree = commit_ok(&rig, b.token, "default mount commit");
    same_bytes(file(&tree, "b.bin"), &bytes_seeded(1, 5000), "b.bin");
    let tree = commit_ok(&rig, a.token, "writeback merge commit");
    same_bytes(file(&tree, "a.bin"), &bytes_seeded(2, 5000), "a.bin");
    same_bytes(file(&tree, "b.bin"), &bytes_seeded(1, 5000), "b.bin merged");
    let seen = fs::read(root(&a).join("b.bin")).unwrap();
    same_bytes(
        &seen,
        &bytes_seeded(1, 5000),
        "merged file in A's kernel view",
    );
    drop((a_file, b_file));
    rig.harness.unmount(&a);
    rig.harness.unmount(&b);
    rig.finish();
}

/// Normal unmount with a writable descriptor open: refuses (Dirty while the
/// bytes are uncommitted, a refusal while the descriptor is held), never
/// detaches losing the bytes; after close and Commit it unmounts.
#[test]
fn normal_unmount_with_open_descriptor() {
    let rig = rig::Rig::new("wbf-unmount-open");
    let a = rig.mount_writeback(1);
    let path = root(&a).join("held.bin");
    let held = rw(&path);
    put(&held, 0, &bytes_seeded(3, 3 * 4096 + 1));
    let first = bounded_unmount(&rig, a.token, false, "normal unmount, dirty");
    match &first {
        Ok(done) => match &done.reply {
            Reply::Dirty(report) => {
                let text = format!("{report:?}");
                assert!(text.contains("held.bin"), "dirty report: {text}");
            }
            other => panic!("normal unmount with unsynced bytes answered {other:?}"),
        },
        Err(failure) => panic!("expected a Dirty report, got {failure:?}"),
    }
    let tree = commit_ok(&rig, a.token, "commit with descriptor open");
    same_bytes(
        file(&tree, "held.bin"),
        &bytes_seeded(3, 3 * 4096 + 1),
        "held",
    );
    let second = bounded_unmount(&rig, a.token, false, "normal unmount, clean, fd open");
    let detached = matches!(&second, Ok(done) if matches!(done.reply, Reply::Unmounted(_)));
    println!("WB_FAULT unmount_open: clean unmount with fd open -> {second:?}");
    assert!(!detached, "unmounted while a writable descriptor was open");
    // The mount still serves the descriptor.
    put(&held, 0, b"still");
    drop(held);
    let tree = commit_ok(&rig, a.token, "commit after close");
    assert_eq!(&file(&tree, "held.bin")[..5], b"still");
    let third = bounded_unmount(&rig, a.token, false, "normal unmount after close");
    assert!(
        matches!(&third, Ok(done) if matches!(done.reply, Reply::Unmounted(_))),
        "{third:?}"
    );
    rig.finish();
}

/// Discard unmount while a descriptor holds dirty pages: bounded; either it
/// unmounts or it refuses cleanly, and a discard after close unmounts.
#[test]
fn discard_unmount_with_dirty_pages() {
    let rig = rig::Rig::new("wbf-discard-dirty");
    let a = rig.mount_writeback(1);
    let held = rw(&root(&a).join("dirty.bin"));
    put(&held, 0, &bytes_seeded(4, 2 << 20));
    let first = bounded_unmount(&rig, a.token, true, "discard with dirty fd open");
    println!(
        "WB_FAULT discard_dirty: with fd open -> {:?}",
        first.as_ref().map(|d| &d.reply)
    );
    let gone = matches!(&first, Ok(done) if matches!(done.reply, Reply::Unmounted(_)));
    let closed = held.sync_all();
    drop(held);
    println!("WB_FAULT discard_dirty: fsync after discard -> {closed:?}");
    if !gone {
        let text = format!("{first:?}");
        assert!(text.contains("Busy"), "unclean refusal: {text}");
        let again = bounded_unmount(&rig, a.token, true, "discard after close");
        assert!(
            matches!(&again, Ok(done) if matches!(done.reply, Reply::Unmounted(_))),
            "{again:?}"
        );
    }
    rig.finish();
}
