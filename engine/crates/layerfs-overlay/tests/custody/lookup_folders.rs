//! What a merged install asks of the lookup rows: which changed files the
//! kernel may know, and in which folders an answer with one of them may still
//! be on its way.
use super::support::fixture::Temp;
use layerfs_overlay::{
    Inode, InodeKind, KernelDecision, KernelLookups, KernelMount, Overlay, OverlayError,
};

const ROOT: u64 = 1;

/// One LOOKUP in `folder` answered with `serial`.
fn lookup(db: &Overlay, mount: KernelMount, folder: u64, serial: u64, kind: InodeKind) {
    let inode = Inode {
        serial,
        kind,
        mode: 0o755,
        mtime_seconds: 0,
        mtime_nanoseconds: 0,
        nlink: 2,
        size: 0,
        inherited_cutoff: 0,
        born: 0,
        entries: 0,
    };
    let finished = |_: layerfs_overlay::SourceRows<'_>, _| {
        Ok(KernelDecision::Finished {
            inode: Some(inode.clone()),
            value: (),
        })
    };
    let observed = db.observe_kernel_visit(mount, folder, None, Some(b"name"), finished);
    observed.result.unwrap();
}
fn known(serials: &[u64], folders: &[u64]) -> KernelLookups {
    KernelLookups {
        serials: serials.to_vec(),
        folders: folders.to_vec(),
        all_through: None,
    }
}

#[test]
fn changed_files_name_the_folders_that_gave_them_out() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([7; 32]).unwrap();
    assert_eq!(db.kernel_lookups(&[9, 10]).unwrap(), known(&[], &[]));
    let mount = db.create_kernel_mount_named(ROOT, false).unwrap();
    for folder in [2, 3, 4] {
        lookup(&db, mount, ROOT, folder, InodeKind::Directory);
    }
    lookup(&db, mount, 2, 10, InodeKind::File);
    lookup(&db, mount, 2, 11, InodeKind::File);
    lookup(&db, mount, 3, 12, InodeKind::File);
    // Only what was asked for, in its order; a folder once; no file the
    // kernel never looked up.
    assert_eq!(
        db.kernel_lookups(&[12, 11, 99, 10]).unwrap(),
        known(&[12, 11, 10], &[2, 3])
    );
    assert_eq!(db.kernel_lookups(&[4]).unwrap(), known(&[4], &[ROOT]));
    // The kernel had the folders it asked in, and it always has the root.
    assert_eq!(
        db.kernel_lookups(&[2, 3, ROOT]).unwrap(),
        known(&[2, 3, ROOT], &[])
    );
    // Again in its folder: the same one. A forgotten file is not known.
    lookup(&db, mount, 2, 10, InodeKind::File);
    db.kernel_forget_owner(mount, 10, 1, None).unwrap();
    assert_eq!(db.kernel_lookups(&[10]).unwrap(), known(&[10], &[2]));
    db.kernel_forget_owner(mount, 10, 1, None).unwrap();
    assert_eq!(db.kernel_lookups(&[10]).unwrap(), known(&[], &[]));
    db.revoke_kernel_mount(mount).unwrap();
    assert_eq!(db.kernel_lookups(&[11]).unwrap(), known(&[], &[]));
    db.close().unwrap();
}

/// A request that names a file shows that the kernel has it, so its one
/// answer is no longer on its way. Of two answers the other one may be.
#[test]
fn a_file_the_kernel_uses_names_no_folder() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([6; 32]).unwrap();
    let mount = db.create_kernel_mount_named(ROOT, false).unwrap();
    for folder in [2, 3] {
        lookup(&db, mount, ROOT, folder, InodeKind::Directory);
    }
    let used = |serial| {
        db.read_kernel_visit(mount, serial, None, 0, 1).unwrap();
    };
    lookup(&db, mount, 2, 10, InodeKind::File);
    lookup(&db, mount, 2, 11, InodeKind::File);
    used(10);
    assert_eq!(db.kernel_lookups(&[10]).unwrap(), known(&[10], &[]));
    assert_eq!(
        db.kernel_lookups(&[10, 11]).unwrap(),
        known(&[10, 11], &[2])
    );
    // A second answer may be late, in its own folder alone, and the next
    // request may come from the program that had the first.
    lookup(&db, mount, 3, 10, InodeKind::File);
    assert_eq!(db.kernel_lookups(&[10]).unwrap(), known(&[10], &[3]));
    used(10);
    assert_eq!(db.kernel_lookups(&[10]).unwrap(), known(&[10], &[3]));
    // The kernel gave back the first life: the other answer is the only one.
    db.kernel_forget_owner(mount, 10, 1, None).unwrap();
    assert_eq!(db.kernel_lookups(&[10]).unwrap(), known(&[10], &[3]));
    used(10);
    assert_eq!(db.kernel_lookups(&[10]).unwrap(), known(&[10], &[]));
    db.revoke_kernel_mount(mount).unwrap();
    db.close().unwrap();
}

/// A hard link the kernel found in two folders may be on its way through
/// either: every folder the kernel knows is named. Its next life starts with
/// one folder again.
#[test]
fn a_file_found_in_two_folders_names_every_folder_the_kernel_knows() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([8; 32]).unwrap();
    let mount = db.create_kernel_mount_named(ROOT, false).unwrap();
    for folder in [2, 3, 4] {
        lookup(&db, mount, ROOT, folder, InodeKind::Directory);
    }
    lookup(&db, mount, 2, 10, InodeKind::File);
    lookup(&db, mount, 3, 10, InodeKind::File);
    let everywhere = KernelLookups {
        all_through: Some(4),
        ..known(&[10], &[])
    };
    assert_eq!(db.kernel_parent_page(0, 4).unwrap(), [ROOT, 2, 3, 4]);
    assert_eq!(db.kernel_lookups(&[10]).unwrap(), everywhere);
    lookup(&db, mount, 3, 10, InodeKind::File);
    db.kernel_forget_owner(mount, 10, 2, None).unwrap();
    assert_eq!(db.kernel_lookups(&[10]).unwrap(), everywhere);
    db.kernel_forget_owner(mount, 10, 1, None).unwrap();
    lookup(&db, mount, 3, 10, InodeKind::File);
    assert_eq!(db.kernel_lookups(&[10]).unwrap(), known(&[10], &[3]));
    db.revoke_kernel_mount(mount).unwrap();
    db.close().unwrap();
}

/// A LOOKUP whose job fails leaves the record as it was.
#[test]
fn a_failed_lookup_records_no_folder() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([9; 32]).unwrap();
    let mount = db.create_kernel_mount_named(ROOT, false).unwrap();
    lookup(&db, mount, ROOT, 2, InodeKind::Directory);
    lookup(&db, mount, ROOT, 10, InodeKind::File);
    let long = vec![b'n'; 300];
    let refused = db.observe_kernel_visit::<()>(mount, 2, None, Some(&long), |_, _| {
        Err(OverlayError::Invalid("refused"))
    });
    assert!(refused.result.is_err());
    assert_eq!(db.kernel_lookups(&[10]).unwrap(), known(&[10], &[ROOT]));
    db.revoke_kernel_mount(mount).unwrap();
    db.close().unwrap();
}

/// One removed alias among many unrelated directories. The publication
/// probe needs only membership. Even after the lane is released no owner
/// job may return the entire parent map, or scan it again for another alias.
#[test]
fn a_hundred_thousand_cached_folders_are_paged_once_outside_the_probe() {
    const END: u64 = 100_001;
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([11; 32]).unwrap();
    let mount = db.create_kernel_mount_named(ROOT, false).unwrap();
    for folder in 2..=END {
        lookup(&db, mount, ROOT, folder, InodeKind::Directory);
    }
    let file = END + 1;
    lookup(&db, mount, 2, file, InodeKind::File);
    lookup(&db, mount, 3, file, InodeKind::File);
    let probe = db.kernel_lookup_serials(vec![file, file + 1]).unwrap();
    assert_eq!(probe, [file]);
    let known = db.kernel_lookups(&probe).unwrap();
    assert_eq!(known.all_through, Some(END));
    assert!(known.folders.is_empty());
    let mut answers = layerfs_overlay::KernelAnswers::default();
    let mut pages = 0;
    let mut last = 0;
    let sent = answers
        .wait(
            known,
            |after, through| {
                let page = db.kernel_parent_page(after, through)?;
                assert!(page.len() <= 512);
                if pages == 0 {
                    // Neither losing a previous key nor adding a later one
                    // can shift the next page or extend this pass.
                    db.kernel_forget_owner(mount, 4, 1, None)?;
                    lookup(&db, mount, ROOT, END + 2, InodeKind::Directory);
                }
                pages += 1;
                Ok::<_, OverlayError>(page)
            },
            |parent| {
                assert_eq!(parent, last + 1);
                last = parent;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(sent, probe);
    assert_eq!(last, END);
    assert_eq!(pages, END.div_ceil(512));
    answers
        .wait(
            db.kernel_lookups(&probe).unwrap(),
            |_, _| panic!("repeated parent scan"),
            |_| panic!("repeated barrier"),
        )
        .unwrap_or_else(|_: OverlayError| panic!("second window failed"));
    db.revoke_kernel_mount(mount).unwrap();
    db.close().unwrap();
}
