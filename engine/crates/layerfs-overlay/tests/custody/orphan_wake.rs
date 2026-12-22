//! An orphan parked behind a captured generation is woken when nothing awaits
//! that generation any more: not by a capture that settles while a captured
//! reader still holds it, and then by the reader's last release.
use crate::support::fixture as payload_support;

use layerfs_overlay::*;
use payload_support::{File, Temp};

/// Maintenance turns that are enough for every drain here (each takes a few).
const TURNS: usize = 256;

/// Runs maintenance turns until none is ready. False when `TURNS` turns left
/// work ready: a drain that does not end.
fn idle(db: &Overlay) -> bool {
    let mut cursor = MaintenanceCursor::default();
    for _ in 0..TURNS {
        let Some(step) = db.maintain(cursor).unwrap() else {
            return true;
        };
        cursor = step.cursor;
    }
    false
}
/// The generation waits and ready items now.
fn waiting(db: &Overlay) -> (u64, u64) {
    let resources = db.resources().unwrap();
    (
        resources.open.generation_waits,
        resources.counts.ready_targets,
    )
}
/// A file written in the generation a capture seals, and that capture. A
/// reader holds the generation when `hold`.
fn sealed(db: &Overlay, hold: bool) -> (File<'_>, Capture, Option<CapturedReader>) {
    let source = db.acquire_base_source(1).unwrap();
    let mut file = File::new(db, source, 7, Vec::new());
    file.write(0, b"sealed bytes");
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    let reader = hold.then(|| db.acquire_captured_reader(capture, 1).unwrap());
    (file, capture, reader)
}
/// The file unlinked after the capture, with a descriptor open on it when
/// `open`: its orphan reads the sealed generation, so it waits for it.
fn unlink(db: &Overlay, file: &File, open: bool) -> Option<OpenFile> {
    let source = db.acquire_base_source(2).unwrap();
    let held = open.then(|| db.open_file(source, 1, &file.inode(12), true).unwrap());
    let mut removed = file.inode(12);
    removed.nlink = 0;
    let publication = db
        .apply(
            source,
            &Changes {
                inodes: vec![removed],
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(publication).unwrap();
    db.release_base_source(source).unwrap();
    held
}

/// Settles the capture while its reader is held, then releases the reader and
/// the descriptor. Everything is observed first and asserted last, so the
/// custody is released also when the old code fails an assertion.
fn settle_while_held(label: &str, settle: impl FnOnce(&Overlay, Capture), seed: u8) {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([seed; 32]).unwrap();
    let (file, capture, reader) = sealed(&db, true);
    let (reader, open) = (reader.unwrap(), unlink(&db, &file, true).unwrap());
    assert!(idle(&db), "the orphan parks behind the captured generation");
    assert_eq!(waiting(&db), (1, 0));

    settle(&db, capture);
    let ends = idle(&db);
    let held = waiting(&db);
    let bytes = db.read_captured(reader, 7, 0, 32).unwrap().unwrap().data;

    db.release_captured_reader(reader).unwrap();
    let released = idle(&db);
    let after_release = waiting(&db);
    db.close_file(open).unwrap();
    let closed = idle(&db);
    let end = db.resources().unwrap();

    assert!(
        ends,
        "{label} while the reader holds the generation: the drain does not end"
    );
    assert_eq!(
        held,
        (1, 0),
        "{label}: the orphan stays parked, nothing is ready"
    );
    assert_eq!(
        bytes, b"sealed bytes",
        "{label}: the reader keeps its sealed input"
    );
    assert!(
        released,
        "{label}: the reader's release ends in an idle engine"
    );
    assert_eq!(
        after_release,
        (0, 0),
        "{label}: the release woke the orphan and it migrated"
    );
    assert!(closed, "{label}: the last close ends in an idle engine");
    assert_eq!(
        (
            end.open.orphan_files,
            end.counts.payload_cells,
            end.counts.maintenance_targets
        ),
        (0, 0, 0),
        "{label}: everything is reclaimed"
    );
}

#[test]
fn install_does_not_wake_an_orphan_while_a_captured_reader_holds_its_generation() {
    settle_while_held(
        "install",
        |db, capture| db.install(capture, [153; 32]).unwrap(),
        161,
    );
}

#[test]
fn a_failed_capture_does_not_wake_an_orphan_while_a_captured_reader_holds_its_generation() {
    settle_while_held(
        "failed capture",
        |db, capture| db.resolve_failed_capture(capture).unwrap(),
        162,
    );
}

#[test]
fn a_released_reader_does_not_wake_an_orphan_while_the_capture_still_awaits_its_generation() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([163; 32]).unwrap();
    let (file, capture, reader) = sealed(&db, true);
    let open = unlink(&db, &file, true).unwrap();
    assert!(idle(&db));

    db.release_captured_reader(reader.unwrap()).unwrap();
    let ends = idle(&db);
    let before = waiting(&db);
    db.install(capture, [164; 32]).unwrap();
    let installed = idle(&db);
    let after = waiting(&db);
    db.close_file(open).unwrap();
    let closed = idle(&db);

    assert!(ends, "a release before the install: the drain does not end");
    assert_eq!(before, (1, 0), "the orphan stays parked until the install");
    assert!(installed && closed);
    assert_eq!(
        after,
        (0, 0),
        "the install woke it, nothing else held the generation"
    );
}

#[test]
fn install_wakes_an_orphan_that_only_the_capture_held_back() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([165; 32]).unwrap();
    let (file, capture, _) = sealed(&db, false);
    let open = unlink(&db, &file, true).unwrap();
    let parked = idle(&db) && waiting(&db) == (1, 0);

    db.install(capture, [166; 32]).unwrap();
    let installed = idle(&db);
    let after = waiting(&db);
    db.close_file(open).unwrap();
    let closed = idle(&db);

    assert!(parked, "the orphan parks behind the capture");
    assert!(installed && closed);
    assert_eq!(
        after,
        (0, 0),
        "no reader holds the generation: the install woke it"
    );
}

#[test]
fn a_file_nothing_holds_waits_for_no_generation() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([167; 32]).unwrap();
    let (file, capture, reader) = sealed(&db, true);
    assert!(unlink(&db, &file, false).is_none());

    db.install(capture, [168; 32]).unwrap();
    let installed = idle(&db);
    let held = waiting(&db);
    db.release_captured_reader(reader.unwrap()).unwrap();
    let released = idle(&db);
    let end = db.resources().unwrap();

    assert!(installed && released);
    assert_eq!(held, (0, 0), "no descriptor, so no orphan waits");
    assert_eq!(
        (end.counts.payload_cells, end.counts.maintenance_targets),
        (0, 0),
        "the sealed payload is reclaimed once its reader is gone"
    );
}

fn lookup_and_unlink(db: &Overlay, mount: KernelMount, source: BaseSource, serial: u64, size: u64) {
    let obs = db.observe_kernel_visit(mount, 1, None, Some(b"u"), |_, _| {
        Ok(KernelDecision::Finished {
            inode: Some(Inode {
                serial,
                kind: InodeKind::File,
                mode: 0o644,
                mtime_seconds: 1,
                mtime_nanoseconds: 2,
                nlink: 1,
                size,
                inherited_cutoff: 0,
                born: 0,
                entries: 0,
                subdirs: 0,
            }),
            value: (),
        })
    });
    assert!(obs.result.is_ok());
    let p = db
        .apply(
            source,
            &Changes {
                inodes: vec![Inode {
                    serial,
                    kind: InodeKind::File,
                    mode: 0o644,
                    mtime_seconds: 1,
                    mtime_nanoseconds: 2,
                    nlink: 0,
                    size,
                    inherited_cutoff: 0,
                    born: 0,
                    entries: 0,
                    subdirs: 0,
                }],
                ..Changes::default()
            },
        )
        .unwrap();
    db.reply_attempted(p).unwrap();
}

/// FORGET can release the last lookup after capture but before construction
/// acquires its reader. The first release job and later maintenance turns
/// must both leave the sealed inode and all its payload intact.
#[test]
fn forget_before_the_first_reader_preserves_the_sealed_file() {
    let temp = Temp::new();
    let db = temp.db();
    db.open_workspace([174; 32]).unwrap();
    let mount = db.create_kernel_mount(1).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    let mut file = File::new(&db, source, 7, Vec::new());
    // More cells than a single retirement page can drop.
    let bytes = vec![0x5a; READ_WINDOW];
    file.write(0, &bytes);
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();

    let source = db.acquire_base_source(2).unwrap();
    lookup_and_unlink(&db, mount, source, 7, bytes.len() as u64);
    db.release_base_source(source).unwrap();
    db.kernel_forget(mount, 7, 1).unwrap();
    assert!(idle(&db));
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    let inode = db.reader_inode(reader, 7).unwrap().expect("sealed inode");
    assert_eq!((inode.nlink, inode.size), (1, bytes.len() as u64));
    let read = db.read_captured(reader, 7, 0, READ_WINDOW as u32).unwrap();
    assert!(read.unwrap().data == bytes, "lost sealed bytes");
    assert_eq!(db.inode(7).unwrap().unwrap().nlink, 0);

    db.release_captured_reader(reader).unwrap();
    assert!(idle(&db));
    assert!(db.captured_read(capture, 7, 0, 1).unwrap().is_some());
    db.install(capture, [175; 32]).unwrap();
    assert!(idle(&db));
    let end = db.resources().unwrap().counts;
    assert_eq!((end.payload_cells, end.maintenance_targets), (0, 0));
}

#[test]
fn retirement_wakes_when_a_capture_ends_without_a_reader() {
    for closed in [false, true] {
        let temp = Temp::new();
        let db = temp.db();
        db.open_workspace([176; 32]).unwrap();
        let (file, capture, _) = sealed(&db, false);
        let open = unlink(&db, &file, true).unwrap();
        db.close_file(open).unwrap();
        assert!(idle(&db));
        let held = db.resources().unwrap().counts;
        assert_eq!((held.payload_cells, held.maintenance_targets), (1, 1));

        if closed {
            db.close().unwrap();
            db.release_closed_capture(capture).unwrap();
        } else {
            db.resolve_failed_capture(capture).unwrap();
        }
        assert!(idle(&db));
        let end = db.resources().unwrap().counts;
        assert_eq!((end.payload_cells, end.maintenance_targets), (0, 0));
    }
}

#[test]
fn deferred_orphan_across_commit_generation_move_and_generation_held() {
    // 1) Commit (capture + install) while a deferred orphan exists, then FORGET.
    {
        let temp = Temp::new();
        let db = temp.db();
        db.open_workspace([169; 32]).unwrap();
        let mount = db.create_kernel_mount(1).unwrap();
        let source = db.acquire_base_source(1).unwrap();
        lookup_and_unlink(&db, mount, source, 70, 64);
        assert_eq!(db.deferred_orphan_counts(), (1, 1));
        db.release_base_source(source).unwrap();

        let capture = db.capture().unwrap();
        db.install(capture, [170; 32]).unwrap();
        assert!(idle(&db));
        assert_eq!(db.deferred_orphan_counts().0, 1);

        db.kernel_forget(mount, 70, 1).unwrap();
        assert!(idle(&db));
        let end = db.resources().unwrap();
        assert_eq!(end.open.orphan_files, 0);
        assert_eq!(end.counts.inode_rows, 0);
        assert_eq!(end.counts.maintenance_targets, 0);
        db.close().unwrap();
    }

    // 2) Failed capture / generation move while a deferred orphan exists, then FORGET.
    {
        let temp = Temp::new();
        let db = temp.db();
        db.open_workspace([171; 32]).unwrap();
        let mount = db.create_kernel_mount(1).unwrap();
        let source = db.acquire_base_source(1).unwrap();
        lookup_and_unlink(&db, mount, source, 71, 64);
        assert_eq!(db.deferred_orphan_counts(), (1, 1));
        db.release_base_source(source).unwrap();

        let capture = db.capture().unwrap();
        db.resolve_failed_capture(capture).unwrap();
        assert!(idle(&db));
        // Folding the failed capture touches the held orphan through put_inode_domain,
        // materializing its generation=-1 row cleanly.
        assert_eq!(db.deferred_orphan_counts().0, 0);
        assert_eq!(db.resources().unwrap().open.orphan_files, 1);

        db.kernel_forget(mount, 71, 1).unwrap();
        assert!(idle(&db));
        let end = db.resources().unwrap();
        assert_eq!(end.open.orphan_files, 0);
        assert_eq!(end.counts.maintenance_targets, 0);
        db.close().unwrap();
    }

    // 3) `generation_held` path: FORGET while a captured reader holds the orphan's
    // generation must fall back to the normal release path and park until release.
    {
        let temp = Temp::new();
        let db = temp.db();
        db.open_workspace([172; 32]).unwrap();
        let mount = db.create_kernel_mount(1).unwrap();
        let source = db.acquire_base_source(1).unwrap();
        lookup_and_unlink(&db, mount, source, 72, 64);
        assert_eq!(db.deferred_orphan_counts(), (1, 1));
        db.release_base_source(source).unwrap();

        let capture = db.capture().unwrap();
        let reader = db.acquire_captured_reader(capture, 1).unwrap();

        // FORGET while generation 1 is held by both capture and captured reader.
        db.kernel_forget(mount, 72, 1).unwrap();
        assert!(idle(&db));
        assert_eq!(db.resources().unwrap().open.orphan_files, 0);
        // The tombstone in gen 1 is held until capture settles and reader leaves.
        assert_eq!(db.resources().unwrap().counts.inode_rows, 1);

        db.install(capture, [173; 32]).unwrap();
        assert!(idle(&db));
        db.release_captured_reader(reader).unwrap();
        assert!(idle(&db));

        let end = db.resources().unwrap();
        assert_eq!(end.open.orphan_files, 0);
        assert_eq!(end.counts.inode_rows, 0);
        assert_eq!(end.counts.maintenance_targets, 0);
        db.close().unwrap();
    }
}
