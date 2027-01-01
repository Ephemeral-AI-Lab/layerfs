use crate::common;
use crate::harness;
use common::name;
use harness::*;
use layerfs_content::filesystem::SymlinkTarget;
use layerfs_overlay::{InodeKind, KernelDecision, KernelMountState, MaintenanceCursor};
use layerfs_vfs::Operation;
fn drain(b: &Bench) {
    let mut cursor = MaintenanceCursor::default();
    for _ in 0..2000 {
        let Some(step) = b.overlay.maintain(cursor).unwrap() else {
            return;
        };
        assert!(step.work.rows <= 64 && step.work.data_bytes <= 65536);
        cursor = step.cursor;
    }
    panic!("maintenance stalled");
}
#[test]
fn linked_symlink_targets_follow_effective_layers_through_repeated_failed_captures() {
    let b = Bench::new("symlink-fold");
    let target = SymlinkTarget::new(b"../.git/index\nbyte-target".to_vec()).unwrap();
    let sym = b
        .applied(
            Operation::Symlink {
                parent: 1,
                name: name("local-link"),
                target: target.clone(),
            },
            T1,
        )
        .unwrap();
    for round in 0..20 {
        let capture = b.overlay.capture().unwrap();
        let reader = b
            .overlay
            .acquire_captured_reader(capture, round + 1)
            .unwrap();
        b.window(|view| assert_eq!(view.readlink(&b.overlay, sym.serial).unwrap(), target));
        b.overlay.resolve_failed_capture(capture).unwrap();
        drain(&b);
        b.overlay.release_captured_reader(reader).unwrap();
        drain(&b);
        b.window(|view| assert_eq!(view.readlink(&b.overlay, sym.serial).unwrap(), target));
    }
}

/// A symlink and a directory that only the kernel still references keep their
/// target and metadata after their names go, through repeated failed captures.
#[test]
fn looked_up_symlink_and_directory_outlive_their_names_and_failed_captures() {
    let b = Bench::new("nonfile-lookups");
    let mount = b.overlay.create_kernel_mount_named(1, false).unwrap();
    let target = SymlinkTarget::new(b"target\nbytes".to_vec()).unwrap();
    let sym = b
        .applied(
            Operation::Symlink {
                parent: 1,
                name: name("retained-link"),
                target: target.clone(),
            },
            T1,
        )
        .unwrap()
        .serial;
    let directory = b.applied(mkdir(1, "retained-dir"), T1).unwrap().serial;
    for (serial, child) in [(sym, "retained-link"), (directory, "retained-dir")] {
        let inode = b.overlay.inode(serial).unwrap().unwrap();
        let seen =
            b.overlay
                .observe_kernel_visit(mount, 1, None, Some(child.as_bytes()), |_, _| {
                    Ok(KernelDecision::Finished {
                        inode: Some(inode.clone()),
                        value: (),
                    })
                });
        seen.result.unwrap();
    }
    b.applied(unlink(1, "retained-link"), T2);
    b.applied(rmdir(1, "retained-dir"), T2);
    drain(&b);
    let root = b.overlay.inode(1).unwrap().unwrap();
    assert_eq!((root.kind, root.nlink), (InodeKind::Directory, 0));
    let kept = |round: usize| {
        b.window(|view| {
            let read = view.readlink(&b.overlay, sym).unwrap();
            assert_eq!(read, target, "round {round}");
            let stat = view.stat(&b.overlay, directory).unwrap();
            assert_eq!(stat.namespace_refs, 0, "round {round}");
            // The root's zero count never detaches it into an orphan.
            let root = b.overlay.source_read(view.source(), 1, 0, 0).unwrap();
            assert_eq!(root.unwrap().base_root, None, "round {round}");
        });
    };
    kept(0);
    for round in 1..=12 {
        let capture = b.overlay.capture().unwrap();
        b.overlay.resolve_failed_capture(capture).unwrap();
        drain(&b);
        kept(round);
    }
    assert_eq!(b.overlay.resources().unwrap().open.orphan_files, 2);
    b.overlay.kernel_forget_owner(mount, sym, 1, None).unwrap();
    drain(&b);
    assert_eq!(b.overlay.resources().unwrap().open.orphan_files, 1);
    b.overlay.close().unwrap();
    b.overlay
        .kernel_forget_owner(mount, directory, 1, None)
        .unwrap();
    assert!(b.overlay.state().unwrap().closed);
    assert_eq!(
        b.overlay.kernel_mount_state(mount).unwrap(),
        KernelMountState::Live
    );
    b.overlay.revoke_kernel_mount(mount).unwrap();
    drain(&b);
    let state = b.overlay.state().unwrap();
    let resources = b.overlay.resources().unwrap();
    assert!(state.closed);
    assert!(state.captured.is_none());
    assert_eq!(state.base_readers, 0);
    assert_eq!(
        (resources.counts.owner_rows, resources.counts.reply_tickets),
        (0, 0)
    );
    assert_eq!(
        b.overlay.kernel_mount_state(mount).unwrap(),
        KernelMountState::Revoked
    );
}

#[test]
fn failed_name_composition_drops_only_whiteouts_over_proven_absent_base_names() {
    let b = Bench::new("whiteout-fold");
    b.applied(create(1, "temporary"), T1);
    let capture = b.overlay.capture().unwrap();
    b.applied(unlink(1, "temporary"), T2);
    let row = b.overlay.directory_entry(1, b"temporary").unwrap().unwrap();
    assert_eq!((row.serial, row.inherited), (None, true));
    b.overlay.resolve_failed_capture(capture).unwrap();
    drain(&b);
    assert_eq!(b.overlay.directory_entry(1, b"temporary").unwrap(), None);
    assert_eq!(b.overlay.state().unwrap().dirty_directory_entries, 0);
    assert_eq!(b.lookup(1, "temporary"), None);
    // A base alias still needs its whiteout after a locally recreated name is
    // removed from the upper domain and the captured domain is composed.
    b.applied(unlink(1, "alias"), T1);
    let capture = b.overlay.capture().unwrap();
    b.applied(create(1, "alias"), T2);
    b.applied(unlink(1, "alias"), T2);
    b.overlay.resolve_failed_capture(capture).unwrap();
    drain(&b);
    let row = b.overlay.directory_entry(1, b"alias").unwrap().unwrap();
    assert_eq!((row.serial, row.inherited), (None, true));
    assert_eq!(b.lookup(1, "alias"), None);
    assert_eq!(b.lookup(1, "file").unwrap().namespace_refs, 1);
}
