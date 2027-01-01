//! Small files the kernel forgot are released together. Less than one page of
//! them waits; the FORGET that would fill the page, or the next maintenance
//! step, releases them all in one job.
use crate::orphans::{full, kernel_lookup_file, maintain, plain, put, unlink_with_lookup};
use crate::support::fixture::Temp;
use layerfs_overlay::*;

fn workspace(temp: &Temp, seed: u8) -> (Overlay, KernelMount, BaseSource) {
    let db = temp.db();
    db.open_workspace([seed; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    (db, mount, source)
}
/// A file of `size` written bytes, looked up by the kernel and unlinked.
fn unlinked(db: &Overlay, mount: KernelMount, source: BaseSource, serial: u64, size: usize) {
    let inode = plain(serial, size as u64, 1);
    put(db, source, inode, Some((0, vec![7; size]))).unwrap();
    kernel_lookup_file(db, mount, serial, size as u64);
    unlink_with_lookup(db, source, serial, size as u64);
}
/// The transactions one FORGET of `serial` begins.
fn forget(db: &Overlay, mount: KernelMount, serial: u64) -> u64 {
    let before = db.diagnostics();
    db.kernel_forget_owner(mount, serial, 1, None).unwrap();
    db.diagnostics().since(&before).statements[StatementKind::Begin as usize].executions
}
/// The orphans, the payload rows and the queue items there are.
fn left(db: &Overlay) -> (u64, u64, u64) {
    let now = db.resources().unwrap();
    (
        now.open.orphan_files,
        now.counts.payload_cells,
        now.counts.maintenance_targets,
    )
}

#[test]
fn small_forgotten_files_are_released_a_page_at_a_time() {
    let temp = Temp::new();
    let (db, mount, source) = workspace(&temp, 187);
    for serial in 100..130 {
        unlinked(&db, mount, source, serial, 5);
    }
    assert_eq!(left(&db), (30, 30, 0));
    // Thirteen files wait, and the FORGET after them releases those thirteen.
    for (at, serial) in (100..130).enumerate() {
        let page = at > 0 && at % 13 == 0;
        assert_eq!(forget(&db, mount, serial), u64::from(page), "FORGET {at}");
        let waiting = (at % 13 + 1) as u64;
        let held = 29 - at as u64;
        assert_eq!(
            left(&db),
            (held + waiting, held + waiting, 0),
            "FORGET {at}"
        );
        assert!(db.releases_waiting() && !db.maintenance_pending());
    }
    // One step releases the four that are left, though no queue item is ready.
    let step = db.maintain(MaintenanceCursor::default()).unwrap().unwrap();
    assert_eq!((step.work.rows, step.work.done), (4, true));
    assert_eq!(left(&db), (0, 0, 0));
    assert!(!db.releases_waiting());
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

#[test]
fn a_file_larger_than_a_page_leaves_only_its_rows_to_the_queue() {
    let temp = Temp::new();
    let (db, mount, source) = workspace(&temp, 195);
    unlinked(&db, mount, source, 100, 4 * RUN_BYTES);
    assert_eq!(left(&db), (1, 4, 0));
    // The FORGET drops a page and ends the orphan, a record in memory. The
    // one item left is the retirement of the layer.
    assert_eq!(forget(&db, mount, 100), 1);
    assert_eq!(left(&db), (0, 2, 1));
    let step = db.maintain(MaintenanceCursor::default()).unwrap().unwrap();
    assert_eq!(
        (step.work.data_bytes, step.work.done),
        (2 * RUN_BYTES as u64, true)
    );
    assert_eq!(left(&db), (0, 0, 0));
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

/// The unlinking job told what each file has: a release reads nothing, takes
/// one statement for the cells of files with consecutive serials and none for
/// a file that never held a byte.
#[test]
fn a_release_reads_nothing_and_drops_neighbours_together() {
    let temp = Temp::new();
    let (db, mount, source) = workspace(&temp, 194);
    let statements = |work: &mut dyn FnMut()| {
        let before = db.diagnostics();
        work();
        let work = db.diagnostics().since(&before).total();
        (work.executions, work.rows_changed)
    };
    put(&db, source, plain(99, 0, 1), None).unwrap();
    kernel_lookup_file(&db, mount, 99, 0);
    unlink_with_lookup(&db, source, 99, 0);
    assert_eq!(
        statements(&mut || assert_eq!(forget(&db, mount, 99), 0)),
        (0, 0)
    );
    // Two runs of neighbours; one file has a hole.
    for serial in (100..105).chain(107..110) {
        unlinked(&db, mount, source, serial, 5);
    }
    put(
        &db,
        source,
        plain(105, 8192, 1),
        Some((4096, vec![7; 4096])),
    )
    .unwrap();
    kernel_lookup_file(&db, mount, 105, 8192);
    unlink_with_lookup(&db, source, 105, 8192);
    let forgotten = statements(&mut || {
        for serial in (100..106).chain(107..110) {
            assert_eq!(forget(&db, mount, serial), 0);
        }
    });
    assert_eq!((forgotten, left(&db)), ((0, 0), (9, 9, 0)));
    // BEGIN, two deletes, COMMIT.
    let released = statements(&mut || {
        let step = db.maintain(MaintenanceCursor::default()).unwrap().unwrap();
        assert_eq!((step.work.rows, step.work.done), (9, true));
    });
    assert_eq!((released, left(&db)), ((4, 9), (0, 0, 0)));
    put(&db, source, plain(120, 9000, 1), Some((0, vec![7; 9000]))).unwrap();
    put(&db, source, plain(120, 0, 1), None).unwrap();
    kernel_lookup_file(&db, mount, 120, 0);
    unlink_with_lookup(&db, source, 120, 0);
    forget(&db, mount, 120);
    maintain(&db);
    assert_eq!(left(&db), (0, 0, 0));
    // Cut by more than a page, cleaned up, then cut to nothing: no shrink is
    // live any more, so this release reads nothing either.
    let size = 4 * RUN_BYTES;
    let bytes = vec![7; size];
    put(&db, source, plain(121, size as u64, 1), Some((0, bytes))).unwrap();
    put(&db, source, plain(121, 4096, 1), None).unwrap();
    assert_eq!(left(&db).2, 1);
    maintain(&db);
    put(&db, source, plain(121, 0, 1), None).unwrap();
    kernel_lookup_file(&db, mount, 121, 0);
    unlink_with_lookup(&db, source, 121, 0);
    assert_eq!(forget(&db, mount, 121), 0);
    // BEGIN, one delete, COMMIT.
    let released = statements(&mut || {
        maintain(&db);
    });
    assert_eq!((released, left(&db)), ((3, 0), (0, 0, 0)));
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

#[test]
fn a_page_counts_the_cells_of_the_files_that_wait() {
    let temp = Temp::new();
    let (db, mount, source) = workspace(&temp, 188);
    for serial in 100..103 {
        unlinked(&db, mount, source, serial, 5 * CELL_BYTES);
    }
    unlinked(&db, mount, source, 103, 14 * CELL_BYTES);
    let cells = || {
        let now = db.resources().unwrap();
        let bytes = now.counts.payload_bytes;
        (now.open.orphan_files, bytes / CELL_BYTES as u64)
    };
    assert_eq!(cells(), (4, 29));
    assert_eq!(forget(&db, mount, 100), 0);
    assert_eq!(forget(&db, mount, 101), 0);
    // A file of a whole page is released by its own FORGET; the others wait.
    assert_eq!(forget(&db, mount, 103), 1);
    assert_eq!(cells(), (3, 15));
    assert_eq!(forget(&db, mount, 102), 1);
    assert_eq!(cells(), (1, 5));
    maintain(&db);
    assert_eq!(left(&db), (0, 0, 0));
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

/// A file cut by more than a page may be forgotten before the rows the shrink
/// hid are cleaned up. Its release fills the job's page: the files that wait
/// behind it are queued, and no job drops more than a page.
#[test]
fn a_release_that_fills_the_page_queues_the_files_behind_it() {
    let temp = Temp::new();
    let (db, mount, source) = workspace(&temp, 196);
    let size = 4 * RUN_BYTES;
    let bytes = vec![7; size];
    put(&db, source, plain(100, size as u64, 1), Some((0, bytes))).unwrap();
    put(&db, source, plain(100, 5, 1), None).unwrap();
    kernel_lookup_file(&db, mount, 100, 5);
    unlink_with_lookup(&db, source, 100, 5);
    for serial in 101..113 {
        unlinked(&db, mount, source, serial, CELL_BYTES);
    }
    for serial in 100..113 {
        assert_eq!(forget(&db, mount, serial), 0);
    }
    let stored = || db.resources().unwrap().counts.payload_bytes;
    let (mut before, mut cursor) = (stored(), MaintenanceCursor::default());
    while let Some(step) = db.maintain(cursor).unwrap() {
        let now = stored();
        assert!(before - now <= 65_536, "{} bytes in one job", before - now);
        (before, cursor) = (now, step.cursor);
    }
    assert_eq!(left(&db), (0, 0, 0));
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

#[test]
fn a_file_that_waits_cannot_be_looked_up_again() {
    let temp = Temp::new();
    let (db, mount, source) = workspace(&temp, 189);
    unlinked(&db, mount, source, 100, 5);
    unlinked(&db, mount, source, 101, 5);
    assert_eq!(forget(&db, mount, 100) + forget(&db, mount, 101), 0);
    let again = db.observe_kernel_visit(mount, 1, None, Some(b"f"), |rows, _| {
        Ok(KernelDecision::Finished {
            inode: rows.inode(100)?,
            value: (),
        })
    });
    // No name leads to an unlinked file: the visit is refused and holds
    // nothing, so the next step releases both.
    assert!(matches!(again.result, Err(OverlayError::Missing)));
    maintain(&db);
    assert_eq!(left(&db), (0, 0, 0));
    db.release_base_source(source).unwrap();
    db.close().unwrap();
}

/// The files wait while a Commit seals the generation that holds their rows,
/// and are released before it settles or, with `after`, once it has.
#[test]
fn files_that_wait_when_a_capture_begins_are_reclaimed_with_its_generation() {
    for (seed, failed, after) in [
        (190, false, false),
        (191, false, true),
        (192, true, false),
        (193, true, true),
    ] {
        let temp = Temp::new();
        let (db, mount, source) = workspace(&temp, seed);
        for serial in 100..103 {
            unlinked(&db, mount, source, serial, 5);
            assert_eq!(forget(&db, mount, serial), 0);
        }
        db.release_base_source(source).unwrap();
        let capture = db.capture().unwrap();
        if !after {
            maintain(&db);
            assert_eq!(left(&db).0, 0, "failed {failed}: every orphan is gone");
        }
        if failed {
            db.resolve_failed_capture(capture).unwrap();
        } else {
            db.install(capture, [seed; 32]).unwrap();
        }
        maintain(&db);
        assert_eq!(left(&db), (0, 0, 0), "failed {failed}, after {after}");
        db.close().unwrap();
    }
}

#[test]
fn an_unmount_disposes_of_files_that_wait() {
    let temp = Temp::new();
    let (db, mount, source) = workspace(&temp, 194);
    for serial in 100..110 {
        unlinked(&db, mount, source, serial, 5);
        assert_eq!(forget(&db, mount, serial), 0);
    }
    db.close().unwrap();
    db.release_base_source(source).unwrap();
    db.close_database().unwrap();
}

/// The only growth of a release is the queue row of a layer a capture still
/// holds, so the failure is staged with the file's page quota: payload, inode
/// rows and removals fill it until one more queue row needs a page.
#[test]
fn a_batch_that_fails_leaves_every_file_waiting() {
    const FIRST: u64 = 1 << 20;
    let temp = Temp::new();
    let db = Overlay::create(
        &temp.0.join("overlay.sqlite"),
        ProfileConfig {
            max_pages: Some(1024),
            ..ProfileConfig::default()
        },
    )
    .unwrap();
    db.open_workspace([195; 32]).unwrap();
    let mount = db.create_kernel_mount_named(1, false).unwrap();
    let source = db.acquire_base_source(1).unwrap();
    for serial in [FIRST, FIRST + 1] {
        let inode = plain(serial, 5, 1);
        put(&db, source, inode, Some((0, vec![7; 5]))).unwrap();
    }
    for serial in 1000..2000 {
        put(&db, source, plain(serial, 0, 1), None).unwrap();
        put(&db, source, plain(serial, 0, 0), None).unwrap();
    }
    db.release_base_source(source).unwrap();
    let capture = db.capture().unwrap();
    let reader = db.acquire_captured_reader(capture, 1).unwrap();
    let source = db.acquire_base_source(2).unwrap();
    for serial in [FIRST, FIRST + 1] {
        kernel_lookup_file(&db, mount, serial, 5);
        unlink_with_lookup(&db, source, serial, 5);
    }
    for serial in 2000..4000 {
        put(&db, source, plain(serial, 0, 1), None).unwrap();
    }
    for serial in 2000..2800 {
        put(&db, source, plain(serial, 0, 0), None).unwrap();
    }
    let filled = |put: &mut dyn FnMut(u64) -> OverlayResult<()>, most: u64| {
        assert!((0..most).any(|at| full(put(at))), "the quota is reached");
    };
    filled(
        &mut |at| {
            let inode = plain(5, (at + 1) * 32768, 1);
            put(&db, source, inode, Some((at * 32768, vec![7; 32768])))
        },
        4096,
    );
    filled(
        &mut |at| put(&db, source, plain(10_000 + at, 0, 1), None),
        65536,
    );
    filled(
        &mut |at| put(&db, source, plain(2800 + at, 0, 0), None),
        1200,
    );

    assert_eq!(forget(&db, mount, FIRST), 0);
    assert_eq!(forget(&db, mount, FIRST + 1), 0);
    let before = (left(&db), db.state().unwrap(), db.maintenance_pending());
    let step = db.maintain(MaintenanceCursor::default());
    assert!(full(step.map(|_| ())));
    assert_eq!(
        (left(&db), db.state().unwrap(), db.maintenance_pending()),
        before
    );
    assert!(db.releases_waiting());
    assert_eq!(db.deferred_orphan_count(), 2);
    for serial in [FIRST, FIRST + 1] {
        let sealed = db.read_captured(reader, serial, 0, 64).unwrap().unwrap();
        assert_eq!(sealed.data, [7; 5]);
    }
    db.close().unwrap();
    db.close_database().unwrap();
}
